use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use simul::protocol::{Ack, Identity, Request, Toggled};
use simul::{cli, client, config, daemon, paths, tmux::Tmux};

#[derive(Parser)]
#[command(name = "simul", version, about = "Track coding agents running in tmux")]
struct Cli {
    /// tmux server socket; defaults to the one in $TMUX, then to tmux's default server.
    #[arg(long, global = true, value_name = "PATH")]
    tmux_socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List tracked agents.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Print tracked agents, then one line per state change, until interrupted.
    Watch {
        /// Newline-delimited JSON, one event per line (see docs/agent-api.md).
        #[arg(long)]
        json: bool,
    },
    /// Block until an agent reaches one of the given states, then print it.
    /// Exits 124 on timeout and 3 if the pane closes or its agent exits.
    Wait {
        /// Pane id (%12) or session:window (work:2, work:api).
        target: String,
        /// Comma-separated: working, blocked, asking, done, failed, idle.
        #[arg(long, value_name = "STATES")]
        state: String,
        /// Give up after this long: 500ms, 90s, 30m, 2h. Default: wait forever.
        #[arg(long, value_name = "DURATION")]
        timeout: Option<String>,
    },
    /// Type a prompt into an agent's pane as one paste, press Enter, and wait until the
    /// agent takes it. Exits 124 if it doesn't within --confirm-timeout.
    Send {
        /// Pane id (%12) or session:window (work:2, work:api).
        target: String,
        /// The prompt; or use --file.
        #[arg(required_unless_present = "file", conflicts_with = "file")]
        text: Option<String>,
        /// Read the prompt from this file; - reads stdin.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Also send to panes that aren't tracked agents, or are waiting on a prompt.
        #[arg(long)]
        force: bool,
        /// Return once Enter is pressed, without waiting for the agent to start.
        #[arg(long)]
        no_confirm: bool,
        /// How long to wait for the agent to start: 500ms, 15s, 1m.
        #[arg(long, value_name = "DURATION", default_value = "15s")]
        confirm_timeout: String,
    },
    /// Print a pane's recent output, scrollback included.
    Read {
        /// Pane id (%12) or session:window (work:2, work:api).
        target: String,
        /// How many lines, counted up from the last non-blank one.
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
    /// Install simul's hooks into an agent's settings.
    InstallHooks {
        #[arg(value_parser = ["claude", "kiro"])]
        agent: String,
        /// Install for this directory only: ./.claude/settings.local.json for Claude,
        /// ./.kiro/hooks/simul.json (excluded from git) for Kiro.
        #[arg(long)]
        project: bool,
        /// Install into this file (Claude settings, or the Kiro hook file).
        #[arg(long, conflicts_with = "project")]
        settings: Option<PathBuf>,
    },
    /// Remove simul's hooks from an agent's settings, leaving every other hook.
    UninstallHooks {
        #[arg(value_parser = ["claude", "kiro"])]
        agent: String,
        /// Remove from this directory's files: ./.claude/settings.local.json for Claude,
        /// ./.kiro/hooks/simul.json and its git exclude line for Kiro.
        #[arg(long)]
        project: bool,
        /// Remove from this file (Claude settings, or the Kiro hook file).
        #[arg(long, conflicts_with = "project")]
        settings: Option<PathBuf>,
    },
    /// Install the skill that teaches agents to use wait, send, and read. Without an agent,
    /// installs for each of Claude and Kiro whose config directory exists.
    InstallSkill {
        #[arg(value_parser = ["claude", "kiro"])]
        agent: Option<String>,
    },
    /// Remove the skill that install-skill wrote.
    UninstallSkill {
        #[arg(value_parser = ["claude", "kiro"])]
        agent: Option<String>,
    },
    /// Check the tmux setup, daemon, and installed hooks.
    Doctor,
    /// Show or hide the sidebar in every window.
    Toggle,
    /// Run the sidebar UI in the current pane (opened by `toggle`).
    Sidebar,
    /// Run the daemon for one tmux server (normally started automatically).
    #[command(hide = true)]
    Daemon {
        /// Take over from a running daemon of another version or binary (the plugin passes
        /// this; hooks don't, so an old hook path never displaces the plugin's build).
        #[arg(long)]
        replace: bool,
        /// Set by a self-update's restart: the version the binary was installed as.
        #[arg(long, hide = true)]
        restarted_for: Option<String>,
    },
    /// Called by the tmux hooks of daemons before 1.0, which may still be set while a new
    /// daemon takes over; current hooks message the daemon through tmux instead.
    #[command(hide = true)]
    Internal {
        #[command(subcommand)]
        what: Internal,
    },
}

#[derive(Subcommand)]
enum Internal {
    Refresh,
    Resized,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // Hooks bypass clap: a usage error must still exit 0 without printing to stdout.
    if args.get(1).map(String::as_str) == Some("hook") {
        simul::hook::shim::run(&args[2..]);
    }
    if let Err(e) = run(Cli::parse()) {
        eprintln!("simul: {e:#}");
        let code = e.downcast_ref::<cli::Exit>().map_or(1, |x| x.code);
        std::process::exit(code);
    }
}

fn run(cli: Cli) -> Result<()> {
    let tmux_socket = cli.tmux_socket.as_deref();
    match cli.command {
        Command::Ls { json } => cli::ls::run(json, tmux_socket),
        Command::Send {
            target,
            text,
            file,
            force,
            no_confirm,
            confirm_timeout,
        } => {
            let opts = cli::send::Options {
                force,
                no_confirm,
                confirm_timeout: simul::text::parse_duration(&confirm_timeout)?,
            };
            cli::send::run(&target, text, file, &opts, tmux_socket)
        }
        Command::Read { target, lines } => cli::read::run(&target, lines, tmux_socket),
        Command::Watch { json } => cli::watch::run(json, tmux_socket),
        Command::Wait {
            target,
            state,
            timeout,
        } => cli::wait::run(&target, &state, timeout.as_deref(), tmux_socket),
        Command::InstallHooks {
            agent,
            project,
            settings,
        } => cli::install_hooks::run(&agent, project, settings),
        Command::UninstallHooks {
            agent,
            project,
            settings,
        } => cli::install_hooks::run_uninstall(&agent, project, settings),
        Command::InstallSkill { agent } => cli::install_skill::run(agent.as_deref()),
        Command::UninstallSkill { agent } => cli::install_skill::run_uninstall(agent.as_deref()),
        Command::Doctor => cli::doctor::run(tmux_socket),
        Command::Toggle => {
            let _: Toggled =
                client::request(&paths::client_socket(tmux_socket)?, &Request::Toggle)?;
            Ok(())
        }
        Command::Sidebar => simul::sidebar::run(),
        Command::Daemon {
            replace,
            restarted_for,
        } => run_daemon(cli.tmux_socket, replace, restarted_for),
        Command::Internal { what } => {
            let req = match what {
                Internal::Refresh => Request::Refresh,
                Internal::Resized => Request::Resized,
            };
            let _: Ack = client::request(&paths::client_socket(tmux_socket)?, &req)?;
            Ok(())
        }
    }
}

fn run_daemon(
    tmux_socket: Option<PathBuf>,
    replace: bool,
    restarted_for: Option<String>,
) -> Result<()> {
    let tmux_socket = tmux_socket
        .or_else(paths::current_tmux_socket)
        .context("daemon needs a tmux server: pass --tmux-socket or run inside tmux")?;
    let socket = paths::socket_path(paths::env_var, paths::uid(), Some(&tmux_socket))?;
    let log_path = socket.with_extension("log");
    if let Some(dir) = log_path.parent() {
        paths::ensure_private_dir(dir)?;
    }
    simul::log::init(&log_path)?;
    // simul.tmux and the hook shim discard stderr, so the log is the only place this shows.
    start_daemon(socket, tmux_socket, replace, restarted_for)
        .inspect_err(|e| simul::log!("daemon exiting on error: {e:#}"))
}

fn start_daemon(
    socket: PathBuf,
    tmux_socket: PathBuf,
    replace: bool,
    restarted_for: Option<String>,
) -> Result<()> {
    let exe = std::env::current_exe().context("failed to locate the simul binary")?;
    // Hooks often run simul through a symlink; resolve it so the plugin's binary is found.
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let identity = Identity::of(&exe);
    // Before `replace`: a config this build can't read must not cost the running daemon.
    let (config, unknown) = config::load_checked()?;
    if replace {
        daemon::update::replace(&socket, &identity)?;
    }
    if !unknown.is_empty()
        && let Some(path) = config::default_path()
    {
        simul::log!(
            "ignoring unknown config keys in {}: {}",
            path.display(),
            unknown.join(", ")
        );
    }
    let opts = daemon::Options {
        socket,
        tmux: Tmux::new(tmux_socket),
        exe,
        identity,
        config,
        restarted_for,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the async runtime")?
        .block_on(daemon::run(opts))
}
