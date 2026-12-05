pub mod control_mode;
mod git_cache;
mod live;
pub mod notify;
pub mod runs;
pub mod saved;
pub mod scan;
pub mod server;
mod sidebar;
pub mod state;
mod tmux_hooks;
pub mod update;
pub mod width;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::claude_metrics::{Turn, last_turn};
use crate::claude_sessions;
use crate::config::Config;
use crate::hook::AgentEvent;
use crate::kiro_sessions;
use crate::line_format::Formats;
use crate::log;
use crate::protocol::{Agent, Envelope, GitStatus, Identity, Status, WindowInfo, now_ms};
use crate::tmux::{self, Snapshot, Tmux};
use git_cache::GitCache;
use live::LiveFiles;
use runs::Runs;
use saved::{Saved, ServerId};
use sidebar::Sidebars;
use state::{Store, Transition};
use update::Updater;

const RECONCILE_DEBOUNCE: Duration = Duration::from_millis(50);
const TICK: Duration = Duration::from_secs(1);
/// How long a signalled daemon waits for tmux to drop its hooks.
const SIGNAL_CLEANUP: Duration = Duration::from_secs(2);
/// How long after SIGTERM or SIGINT a daemon that has not stopped cleanly is ended.
const SIGNAL_DEADLINE: Duration = Duration::from_secs(5);
/// Index in tmux hook arrays, so simul's entries never replace the user's.
const HOOK_INDEX: u32 = 7463;
const LAYOUT_HOOK: &str = "window-layout-changed";
/// Session option marking a session folded in the sidebar. It lives in tmux so it survives
/// daemon restarts, goes with its session, and follows renames.
const COLLAPSED: &str = "@simul-collapsed";

pub enum Cmd {
    Hook(Envelope),
    List(oneshot::Sender<Status>),
    /// Replies with the status as an encoded line, and the encoded lines to come.
    Subscribe(oneshot::Sender<(Arc<str>, broadcast::Receiver<Arc<str>>)>),
    Refresh,
    /// The control client attached under this name; hooks reach the daemon through it.
    ControlClient(String),
    /// A shell marked a command's start or end with OSC 133.
    ShellCommand,
    /// tmux reported a change to a pane's command or directory, a zoom, or a client.
    PanesChanged,
    /// tmux refused the subscription behind `PanesChanged`, so panes are polled instead.
    SubscriptionFailed,
    Toggle(oneshot::Sender<bool>),
    Resized,
    Collapse {
        session: String,
        collapsed: bool,
        reply: oneshot::Sender<bool>,
    },
    TmuxNotification {
        name: String,
    },
    Reconcile,
    /// A debounced `Resized`: reasserts sidebar widths alone.
    CheckWidths,
    Tick,
    Git {
        cwd: String,
        status: Option<GitStatus>,
    },
    Turn {
        pane: String,
        turn: Option<Turn>,
    },
    Identify(oneshot::Sender<Identity>),
    /// The plugin checkout's VERSION file changed.
    PluginChanged,
    /// A retry armed after a failed install or restart (see `Updater::take_retry`).
    RetryInstall(u64),
    /// The installer for `version` finished.
    Installed {
        version: String,
        result: Result<(), String>,
    },
    Shutdown(Exit),
}

/// Why the daemon stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    TmuxGone,
    /// Another build asked for the socket (see `update::replace`).
    Replaced,
    /// SIGTERM or SIGINT, as from `pkill -f 'simul daemon'`.
    Terminated,
}

pub struct Options {
    pub socket: PathBuf,
    pub tmux: Tmux,
    /// This binary, with symlinks resolved, so builds compare by where they really live.
    pub exe: PathBuf,
    /// This build, as read at startup (see `Identity::of`).
    pub identity: Identity,
    pub config: Config,
    /// The version this daemon was installed as before an update restarted it.
    pub restarted_for: Option<String>,
}

struct Daemon {
    opts: Options,
    store: Store,
    /// Foreground processes of panes without an agent.
    runs: Runs,
    snapshot: Snapshot,
    /// The snapshot's windows as published, rebuilt at each reconcile.
    windows: Vec<WindowInfo>,
    recovered: bool,
    /// This tmux server's lifetime, which saved states must match; `None` if tmux would not
    /// say, and then states are neither saved nor restored.
    server: Option<ServerId>,
    /// Every name the control client attached under, the current one last; hooks message
    /// the current one. Empty until it first attaches.
    control_clients: Vec<String>,
    /// The current control client's process, reaped before an in-place restart.
    control_child: control_mode::ControlChild,
    /// The control client has no pane subscription, so each tick looks at panes itself.
    poll_panes: bool,
    tx: mpsc::Sender<Cmd>,
    /// Statuses as encoded lines, so each is encoded once however many sidebars read it.
    updates: broadcast::Sender<Arc<str>>,
    /// The status last sent to subscribers; one a sidebar would draw the same isn't sent.
    published: Option<Status>,
    reconcile_pending: bool,
    sidebar: Sidebars,
    notify_gate: notify::Gate,
    git: GitCache,
    /// Panes whose transcript is being read.
    turn_inflight: HashSet<String>,
    live: LiveFiles,
    updater: Updater,
    /// What the rows show, which decides whether git and transcripts are read at all.
    formats: Formats,
}

pub async fn run(opts: Options) -> Result<()> {
    // `_lock` (not `_`) keeps the socket lock held until the daemon exits.
    let Some((listener, _lock)) = server::bind(&opts.socket).await? else {
        log!("daemon already running at {}", opts.socket.display());
        return Ok(());
    };
    log!(
        "daemon started: socket {} tmux {}",
        opts.socket.display(),
        opts.tmux.socket().display()
    );
    let (tx, mut rx) = mpsc::channel(256);
    let accept = tokio::spawn(server::accept(listener, tx.clone()));
    let control_child = control_mode::ControlChild::default();
    tokio::spawn(control_mode::run(
        opts.tmux.clone(),
        tx.clone(),
        control_child.clone(),
    ));
    tokio::spawn(ticker(tx.clone()));
    handle_signals(&tx);
    let plugin = update::plugin_dir(&opts.exe);
    // Lives until the daemon exits.
    let _watcher = plugin
        .as_deref()
        .and_then(|p| match update::watch(p, tx.clone()) {
            Ok(w) => {
                log!("watching {} for updates", p.join("VERSION").display());
                Some(w)
            }
            Err(e) => {
                log!("{e:#}");
                None
            }
        });

    // The config was checked when loaded; this only guards against a caller that skipped it.
    let formats = opts.config.sidebar.rows.formats().unwrap_or_else(|e| {
        log!("{e:#}; reading as for the default rows");
        Formats::default()
    });
    if !formats.shows_git() {
        log!("no row shows place, branch, or git: not reading git status");
    }
    if !formats.shows_model() {
        log!("no row shows model or effort: not reading transcripts");
    }
    let server = match server_id(&opts.tmux).await {
        Ok(id) => Some(id),
        Err(e) => {
            log!("{e:#}; agent states will not carry over a restart");
            None
        }
    };
    let (updates, _) = broadcast::channel(64);
    let mut d = Daemon {
        opts,
        store: Store::default(),
        runs: Runs::default(),
        snapshot: Snapshot::default(),
        windows: Vec::new(),
        recovered: false,
        server,
        control_clients: Vec::new(),
        control_child,
        poll_panes: false,
        tx,
        updates,
        published: None,
        reconcile_pending: false,
        sidebar: Sidebars::default(),
        notify_gate: notify::Gate::default(),
        git: GitCache::default(),
        turn_inflight: HashSet::new(),
        live: LiveFiles::new(
            claude_sessions::sessions_dir(crate::paths::env_var),
            kiro_sessions::sessions_dir(crate::paths::env_var),
        ),
        updater: Updater::new(plugin, env!("CARGO_PKG_VERSION")),
        formats,
    };
    d.reconcile().await;
    if let Some(version) = d.opts.restarted_for.clone()
        && d.updater.restarted_for(&version)
    {
        log!(
            "installed {version}, but the new build reports {}; leaving it until VERSION changes",
            env!("CARGO_PKG_VERSION")
        );
    }
    // The checkout may have moved on while no daemon was watching it.
    d.on_plugin_changed();
    let exit = loop {
        match rx.recv().await {
            Some(Cmd::Shutdown(why)) => break why,
            Some(cmd) => d.handle(cmd).await,
            None => break Exit::TmuxGone,
        }
    };
    // Stop answering while the lock is still held: a daemon starting now must wait for the
    // lock, not find this one answering and leave, only for this one to exit.
    accept.abort();
    if let Err(e) = accept.await
        && !e.is_cancelled()
    {
        log!("accept task failed: {e}");
    }
    // Hooks already queued would be lost from the states this daemon saves.
    while let Ok(cmd) = rx.try_recv() {
        if let Cmd::Hook(env) = cmd {
            d.on_hook(env);
        }
    }
    match exit {
        Exit::TmuxGone => {
            log!("daemon exiting: tmux server gone");
            d.drop_saved_state();
            server::remove_socket(&d.opts.socket);
        }
        // The socket is the new daemon's to take; removing it could race its bind.
        Exit::Replaced => {
            log!("daemon exiting: replaced by another build");
            d.save_state();
        }
        Exit::Terminated => {
            log!("daemon exiting: terminated by a signal");
            d.save_state();
            // The lock, held until `run` returns, keeps a new daemon from setting hooks
            // before this one removes them. A hung tmux must not keep the daemon alive
            // after SIGTERM.
            if tokio::time::timeout(SIGNAL_CLEANUP, d.remove_tmux_hooks())
                .await
                .is_err()
            {
                log!("tmux did not answer within {SIGNAL_CLEANUP:?}; leaving its hooks in place");
            }
            server::remove_socket(&d.opts.socket);
        }
    }
    match cpu_used() {
        Ok((own, children)) => log!("{}", cpu_line(own, children)),
        Err(e) => log!("failed to read the daemon's CPU time: {e}"),
    }
    Ok(())
}

/// The tmux server's pid and start time, which tell this server from a later one.
async fn server_id(tmux: &Tmux) -> Result<ServerId> {
    let out = tmux
        .run_async(&["display-message", "-p", ServerId::FORMAT])
        .await
        .context("failed to read the tmux server's pid and start time")?;
    ServerId::parse(&out)
}

/// CPU time, user and system, of this process and of the children it waited for: tmux
/// queries, git, and the agents' screens. `scripts/bench-sidebar.sh` reads it from the log.
fn cpu_used() -> std::io::Result<(Duration, Duration)> {
    Ok((rusage(libc::RUSAGE_SELF)?, rusage(libc::RUSAGE_CHILDREN)?))
}

fn rusage(who: libc::c_int) -> std::io::Result<Duration> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `who` is RUSAGE_SELF or RUSAGE_CHILDREN, and `usage` is a valid, writable
    // rusage that the call fills on success; it is read only after a zero return.
    let rc = unsafe { libc::getrusage(who, usage.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: getrusage returned 0, so it wrote the whole struct; it was zeroed before anyway.
    let usage = unsafe { usage.assume_init() };
    let time = |t: libc::timeval| {
        Duration::from_secs(u64::try_from(t.tv_sec).unwrap_or(0))
            + Duration::from_micros(u64::try_from(t.tv_usec).unwrap_or(0))
    };
    Ok(time(usage.ru_utime) + time(usage.ru_stime))
}

fn cpu_line(own: Duration, children: Duration) -> String {
    format!(
        "daemon cpu: own {:.3}s children {:.3}s",
        own.as_secs_f64(),
        children.as_secs_f64()
    )
}

/// Whether a hook event should read its directory's git status. `nudge` is the rate limit for
/// tool calls, which come fast; it is asked only for a tool that may have changed the repo.
fn wants_git(agent: Agent, event: &AgentEvent, known: bool, nudge: impl FnOnce() -> bool) -> bool {
    match event {
        AgentEvent::SessionStart | AgentEvent::Stop => true,
        _ if !known => true,
        AgentEvent::PostTool { tool } => {
            tool.as_deref().is_none_or(|t| agent.tool_may_write(t)) && nudge()
        }
        _ => false,
    }
}

async fn ticker(tx: mpsc::Sender<Cmd>) {
    let mut interval = tokio::time::interval(TICK);
    loop {
        interval.tick().await;
        if tx.send(Cmd::Tick).await.is_err() {
            return;
        }
    }
}

/// The daemon may be started from a hook inside a pane; closing that pane must not kill it.
/// SIGTERM and SIGINT stop it through `Cmd::Shutdown`, so it removes its tmux hooks. The
/// handlers are installed before the hooks are set, so no signal can skip that cleanup.
/// tokio keeps a handler installed for good, so a daemon whose loop is stuck would ignore
/// every later signal; a second signal, or no clean stop by `SIGNAL_DEADLINE`, exits at once.
fn handle_signals(tx: &mpsc::Sender<Cmd>) {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::hangup()) {
        Ok(mut hup) => {
            tokio::spawn(async move { while hup.recv().await.is_some() {} });
        }
        Err(e) => log!("failed to install SIGHUP handler: {e}"),
    }
    for (kind, name) in [
        (SignalKind::terminate(), "SIGTERM"),
        (SignalKind::interrupt(), "SIGINT"),
    ] {
        match signal(kind) {
            Ok(mut sig) => {
                let tx = tx.clone();
                tokio::spawn(async move {
                    if sig.recv().await.is_none() {
                        return;
                    }
                    let stop = async {
                        // Fails only once the daemon is already exiting.
                        let _ = tx.send(Cmd::Shutdown(Exit::Terminated)).await;
                        sig.recv().await
                    };
                    // A clean stop ends the process before either of these.
                    match tokio::time::timeout(SIGNAL_DEADLINE, stop).await {
                        Ok(_) => log!("daemon exiting at once on a second {name}"),
                        Err(_) => log!(
                            "daemon exiting at once: no clean stop within {SIGNAL_DEADLINE:?} of {name}"
                        ),
                    }
                    std::process::exit(1);
                });
            }
            Err(e) => log!("failed to install {name} handler: {e}"),
        }
    }
}

impl Daemon {
    async fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Hook(env) => self.on_hook(env),
            Cmd::List(reply) => {
                // The requester may have hung up; there is no one to tell.
                let _ = reply.send(self.status());
            }
            Cmd::Subscribe(reply) => match server::encode_line(&self.status()) {
                Ok(line) => {
                    // As for List: a requester that hung up needs no reply.
                    let _ = reply.send((line, self.updates.subscribe()));
                }
                // Dropping `reply` tells the requester its subscribe failed.
                Err(e) => log!("{e:#}"),
            },
            Cmd::Refresh => self.schedule_reconcile(),
            // Runs show only in sidebars. While they are hidden, a change waits for the next
            // hidden check, and that check still finds a finish by its end mark.
            Cmd::ShellCommand if !self.opts.config.panes.runs => {}
            Cmd::ShellCommand | Cmd::PanesChanged => self.on_panes_changed(),
            Cmd::SubscriptionFailed => self.poll_panes = true,
            Cmd::ControlClient(name) => {
                self.control_clients.push(name);
                // A new client subscribes afresh; it says so if that fails too.
                self.poll_panes = false;
                self.install_tmux_hooks().await;
                if self.sidebar.on {
                    self.set_layout_hook(true).await;
                }
                // Hooks were missing until now, so focus may have moved unseen.
                self.schedule_reconcile();
            }
            Cmd::TmuxNotification { name } => {
                if control_mode::triggers_reconcile(&name) {
                    self.schedule_reconcile();
                }
            }
            Cmd::Reconcile => {
                self.reconcile_pending = false;
                self.reconcile().await;
            }
            Cmd::Tick => {
                self.read_live().await;
                self.scrape().await;
                let runs = self.opts.config.panes.runs;
                if self.poll_panes
                    || (runs && self.runs.settle_at().is_some_and(|at| now_ms() >= at))
                {
                    self.on_panes_changed();
                }
                // While the sidebar is shown, tmux's subscription reports the pane changes it
                // shows. While hidden, only processes are checked, after a change and at most
                // every `hidden_check_secs`, so one that ends meanwhile is still marked when
                // the sidebar opens, without a snapshot for every change.
                let every = Duration::from_secs(self.opts.config.panes.hidden_check_secs);
                if self.sidebar.on {
                    // Reconciles no longer come every second; shown folders still go stale.
                    self.refresh_git();
                } else if runs && self.runs.hidden_due(Instant::now(), every) {
                    self.poll_runs().await;
                }
            }
            Cmd::Turn { pane, turn } => {
                self.turn_inflight.remove(&pane);
                let turn = turn.unwrap_or_default();
                if self.store.set_model(&pane, turn.model, turn.effort) {
                    self.publish();
                }
            }
            Cmd::Git { cwd, status } => {
                let branch = status.as_ref().and_then(|s| s.branch.clone());
                let changed = self.git.finish(cwd.clone(), status, Instant::now());
                if self.git.take_again(&cwd) {
                    self.fetch_git(cwd.clone());
                }
                if self.store.set_branch(&cwd, branch) || changed {
                    self.publish();
                }
            }
            Cmd::Toggle(reply) => {
                let on = self.toggle().await;
                // The toggle is done either way; a requester that hung up needs no reply.
                let _ = reply.send(on);
            }
            Cmd::Resized => self.schedule_width_check(),
            Cmd::CheckWidths => {
                self.sidebar.widths_pending = false;
                // As in `schedule_width_check`: the reconcile will do it.
                if !self.reconcile_pending {
                    self.check_widths().await;
                }
            }
            Cmd::Collapse {
                session,
                collapsed,
                reply,
            } => {
                let ok = match self.set_collapsed(&session, collapsed).await {
                    Ok(()) => true,
                    Err(e) => {
                        log!("failed to set {COLLAPSED} on session {session}: {e:#}");
                        false
                    }
                };
                // The fold is set either way; a requester that hung up needs no reply.
                let _ = reply.send(ok);
            }
            Cmd::Identify(reply) => {
                // As for List: a requester that hung up needs no reply.
                let _ = reply.send(self.opts.identity.clone());
            }
            Cmd::PluginChanged => self.on_plugin_changed(),
            Cmd::RetryInstall(retry) => self.on_retry_install(retry),
            Cmd::Installed { version, result } => self.on_installed(&version, result),
            Cmd::Shutdown(_) => {}
        }
    }

    /// Writes every agent's record for the daemon that starts next on this tmux server.
    fn save_state(&self) {
        let Some(server) = self.server else {
            return;
        };
        let path = saved::path(&self.opts.socket);
        let saved = Saved {
            version: saved::VERSION,
            server,
            saved_ms: now_ms(),
            panes: self.store.records(),
        };
        match saved::save(&path, &saved) {
            Ok(()) => log!(
                "saved {} agent states to {}",
                saved.panes.len(),
                path.display()
            ),
            Err(e) => log!("failed to save agent states: {e:#}"),
        }
    }

    /// Removes saved states no daemon will take, so a later start cannot restore them.
    fn drop_saved_state(&self) {
        let path = saved::path(&self.opts.socket);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log!("failed to remove {}: {e}", path.display()),
        }
    }

    /// Takes the states the previous daemon saved, for the panes that still run their agent.
    fn restore_state(&mut self, snap: &Snapshot) {
        let Some(server) = self.server else {
            // Unchecked, the file could pass to a later daemon however old it gets.
            self.drop_saved_state();
            return;
        };
        match saved::take(&saved::path(&self.opts.socket), server) {
            Ok(Some(saved)) => {
                let count = saved.panes.len();
                let age = now_ms().saturating_sub(saved.saved_ms) / 1000;
                let restored = self.store.restore(saved.panes, snap);
                let panes = if restored.is_empty() {
                    "none of their panes still runs its agent".to_owned()
                } else {
                    restored.join(" ")
                };
                log!(
                    "restored {} of {count} agent states saved {age}s ago: {panes}",
                    restored.len()
                );
            }
            Ok(None) => {}
            Err(e) => log!("{e:#}; recovering agent states from tmux instead"),
        }
    }

    fn status(&self) -> Status {
        Status {
            now_ms: now_ms(),
            sidebar: self.sidebar.on,
            panes: self.store.records(),
            windows: self.published_windows(),
            collapsed: self.sidebar.collapsed.iter().cloned().collect(),
            rows: self.opts.config.sidebar.rows.clone(),
        }
    }

    /// Sends the status to subscribers if a sidebar would draw it differently. A reconcile
    /// runs every second while sidebars are shown, and agents send a hook per tool call;
    /// resending would wake every sidebar to redraw the same lines. Sidebars tick their ages
    /// on their own.
    fn publish(&mut self) {
        // No subscribers is the normal case when no sidebar is open. The first status after
        // one subscribes goes out even if unchanged, as `published` may predate its join.
        if self.updates.receiver_count() == 0 {
            self.published = None;
            return;
        }
        let status = self.status();
        if self
            .published
            .as_ref()
            .is_some_and(|last| last.draws_same(&status))
        {
            return;
        }
        let line = match server::encode_line(&status) {
            Ok(line) => line,
            Err(e) => {
                log!("{e:#}");
                return;
            }
        };
        self.published = Some(status);
        // Fails only when the last subscriber left since the count above; nobody to tell.
        let _ = self.updates.send(line);
    }

    fn on_hook(&mut self, env: Envelope) {
        let Some(agent) = Agent::from_name(&env.agent) else {
            log!("ignoring hook from unknown agent {:?}", env.agent);
            return;
        };
        let Some(pane) = env.pane else {
            return;
        };
        let parsed = agent.parse(&env.event, &env.payload);
        let viewed = self.snapshot.viewed.contains(&pane);
        let transition = self.store.apply(&pane, agent, &parsed, now_ms(), viewed);
        if let Some(cwd) = self.store.get(&pane).and_then(|r| r.cwd.clone()) {
            let known = self.git.knows(&cwd);
            if wants_git(agent, &parsed.event, known, || {
                self.git.nudge(&cwd, Instant::now())
            }) {
                self.fetch_git(cwd);
            }
        }
        if let Some(rec) = self.store.get(&pane)
            && rec.agent == Agent::Claude
            && let Some(transcript) = rec.transcript.clone()
            && (parsed.event == AgentEvent::Stop || rec.model.is_none())
        {
            self.read_turn(pane.clone(), transcript);
        }
        let located = match self.snapshot.panes.iter().find(|p| p.id == pane) {
            Some(info) => {
                self.store.locate(info);
                true
            }
            None => {
                self.schedule_reconcile();
                false
            }
        };
        self.on_transitions(transition.into_iter().collect(), &env.event);
        // Unplaced, the pane would show under a placeholder header; the reconcile publishes it.
        if located {
            self.publish();
        }
    }

    fn on_transitions(&mut self, transitions: Vec<Transition>, cause: &str) {
        for t in transitions {
            log!(
                "{} {}: {} -> {} ({cause})",
                t.pane,
                t.agent.name(),
                t.from.map_or("new", |s| s.name()),
                t.to.name()
            );
            let viewed = self.snapshot.viewed.contains(&t.pane);
            let cfg = &self.opts.config.notify;
            if cfg.enabled
                && self
                    .notify_gate
                    .admit(&t, viewed, now_ms(), cfg.dedupe_secs * 1000)
            {
                let msg = notify::message(&t, self.store.get(&t.pane));
                tokio::spawn(notify::deliver(self.opts.tmux.clone(), msg, cfg.clone()));
            }
        }
    }

    /// The published windows, each pane with the git status of its directory and what its
    /// process is doing.
    fn published_windows(&self) -> Vec<WindowInfo> {
        let mut windows = self.windows.clone();
        for p in windows.iter_mut().flat_map(|w| &mut w.panes) {
            p.git = self.git.get(&p.cwd).cloned();
            p.run = self.runs.get(&p.id).copied();
        }
        windows
    }

    /// Reads the model and effort of the pane's last reply, which tracks `/model` switches.
    fn read_turn(&mut self, pane: String, transcript: String) {
        if !self.formats.shows_model() || !self.turn_inflight.insert(pane.clone()) {
            return;
        }
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let path = PathBuf::from(&transcript);
            let turn = match tokio::task::spawn_blocking(move || last_turn(&path)).await {
                Ok(Ok(turn)) => turn,
                Ok(Err(e)) => {
                    log!("{e:#}");
                    None
                }
                Err(e) => {
                    log!("transcript reader for {pane} panicked: {e}");
                    None
                }
            };
            // A closed channel means shutdown.
            let _ = tx.send(Cmd::Turn { pane, turn }).await;
        });
    }

    /// Reads pane changes at once while the sidebar shows them; otherwise leaves them to the
    /// next hidden check.
    fn on_panes_changed(&mut self) {
        if self.sidebar.on {
            self.schedule_reconcile();
        } else if self.opts.config.panes.runs {
            self.runs.note_change();
        }
    }

    fn schedule_reconcile(&mut self) {
        if self.reconcile_pending {
            return;
        }
        self.reconcile_pending = true;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RECONCILE_DEBOUNCE).await;
            // The daemon loop only stops at shutdown, when this no longer matters.
            let _ = tx.send(Cmd::Reconcile).await;
        });
    }

    async fn reconcile(&mut self) {
        let mut snap = match self.opts.tmux.snapshot().await {
            Ok(s) => s,
            Err(e) => {
                log!("reconcile failed: {e:#}");
                return;
            }
        };
        let now = now_ms();
        if !self.recovered {
            self.recovered = true;
            // Sidebars outlive a daemon restart; adopt them so the next toggle hides them.
            self.sidebar.on = snap.panes.iter().any(|p| p.is_sidebar);
            self.restore_state(&snap);
            let added = self.store.recover(&snap, now);
            if !added.is_empty() {
                log!("recovered agent panes: {}", added.join(" "));
            }
            self.restart_stale_sidebars().await;
            self.set_layout_hook(self.sidebar.on).await;
            // An earlier daemon may have hidden the status line and died before its sidebars
            // were closed; with none left, no toggle-off would ever bring the line back.
            if !self.sidebar.on
                && let Err(e) = self.restore_status().await
            {
                log!("failed to restore the status line: {e:#}");
            }
        }
        // Before agent tracking and `maintain_sidebars`, so neither takes an adopted sidebar
        // for a plain pane, or a window that has one for a window that needs one.
        let turned_on = self.adopt_restored_sidebars(&mut snap).await && !self.sidebar.on;
        let transitions = self.store.reconcile(&snap, now);
        self.notify_gate
            .retain_panes(|pane| snap.panes.iter().any(|p| p.id == pane));
        self.windows = tmux::windows(&snap);
        self.sidebar.collapsed = snap
            .panes
            .iter()
            .filter(|p| p.session_collapsed)
            .map(|p| p.session.clone())
            .collect();
        self.snapshot = snap;
        self.apply_runs(now);
        self.refresh_git();
        if turned_on {
            self.show_sidebars().await;
        }
        self.maintain_sidebars().await;
        // Layout changes in the control client's session trigger a reconcile, so this also
        // snaps those sidebars back to their share; the layout hook covers other sessions.
        let panes = self.snapshot.panes.clone();
        self.reassert_widths(&panes).await;
        self.on_transitions(transitions, "viewed");
        self.publish();
    }

    /// Takes a snapshot for `apply_runs` alone, without the rest of a reconcile.
    async fn poll_runs(&mut self) {
        match self.opts.tmux.snapshot().await {
            Ok(snap) => {
                self.snapshot = snap;
                self.apply_runs(now_ms());
            }
            Err(e) => log!("failed to read panes to poll their processes: {e:#}"),
        }
    }

    /// Reads what each plain pane's foreground process is doing in the current snapshot.
    /// It skips panes with a tracked agent and panes whose process is an agent.
    fn apply_runs(&mut self, now: u64) {
        if !self.opts.config.panes.runs {
            return;
        }
        self.runs.mark_checked(Instant::now());
        let store = &self.store;
        let ended = self.runs.update(
            &self.snapshot,
            |p| store.get(&p.id).is_some() || Agent::for_process(&p.current_command).is_some(),
            &self.opts.config.panes.interactive,
            now,
        );
        // A command that ended, such as `git commit` or an editor, may have changed the repo.
        // Not rate-limited: commands end at the user's pace. Only shown panes show git status.
        if !self.sidebar.on {
            return;
        }
        let dirs: Vec<String> = self
            .snapshot
            .panes
            .iter()
            .filter(|p| ended.contains(&p.id))
            .map(|p| p.path.clone())
            .collect();
        for cwd in dirs {
            self.fetch_git(cwd);
        }
    }

    async fn scrape(&mut self) {
        let due = self
            .store
            .needs_scrape(now_ms(), self.opts.config.blocked_threshold_ms);
        let mut changed = Vec::new();
        for (pane, agent) in due {
            match scan::screen(&self.opts.tmux, &pane, agent, &self.opts.config).await {
                Ok(screen) => changed.extend(self.store.apply_screen(&pane, screen, now_ms())),
                Err(e) => log!("scrape of {pane} failed: {e:#}"),
            }
        }
        if !changed.is_empty() {
            self.on_transitions(changed, "screen");
            self.publish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(tool: Option<&str>) -> AgentEvent {
        AgentEvent::PostTool {
            tool: tool.map(str::to_owned),
        }
    }

    #[test]
    fn git_is_read_after_a_tool_that_may_write() {
        let due = || true;
        assert!(wants_git(Agent::Claude, &post(Some("Edit")), true, due));
        assert!(wants_git(Agent::Kiro, &post(Some("fs_write")), true, due));
        assert!(
            wants_git(Agent::Claude, &post(None), true, due),
            "an agent that names no tool may have written"
        );
    }

    #[test]
    fn git_is_not_read_after_a_read_only_tool() {
        assert!(!wants_git(Agent::Claude, &post(Some("Read")), true, || {
            panic!("a read-only tool must not use up the rate limit")
        }));
        assert!(!wants_git(
            Agent::Kiro,
            &post(Some("fs_read")),
            true,
            || true
        ));
    }

    #[test]
    fn writes_are_rate_limited() {
        assert!(!wants_git(Agent::Claude, &post(Some("Edit")), true, || {
            false
        }));
    }

    #[test]
    fn git_is_read_at_turn_edges_and_for_new_directories() {
        let never = || panic!("only tool events are rate-limited");
        assert!(wants_git(
            Agent::Claude,
            &AgentEvent::SessionStart,
            true,
            never
        ));
        assert!(wants_git(Agent::Claude, &AgentEvent::Stop, true, never));
        assert!(wants_git(Agent::Claude, &post(Some("Read")), false, never));
        assert!(!wants_git(
            Agent::Claude,
            &AgentEvent::PromptSubmit,
            true,
            never
        ));
        assert!(!wants_git(
            Agent::Claude,
            &AgentEvent::PreTool {
                tool: Some("Edit".into())
            },
            true,
            never
        ));
    }

    #[test]
    fn cpu_line_gives_seconds_to_the_millisecond() {
        assert_eq!(
            cpu_line(
                Duration::from_micros(1_234_567),
                Duration::from_millis(5_678)
            ),
            "daemon cpu: own 1.235s children 5.678s"
        );
        assert_eq!(
            cpu_line(Duration::ZERO, Duration::ZERO),
            "daemon cpu: own 0.000s children 0.000s"
        );
    }
}
