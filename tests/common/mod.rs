#![allow(dead_code)] // Each integration test binary uses a different subset of these helpers.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::Value;

pub const BIN: &str = env!("CARGO_BIN_EXE_simul");

pub fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(rel)
}

/// An isolated tmux server plus a simul daemon, torn down on drop.
pub struct Harness {
    pub dir: tempfile::TempDir,
    pub tmux_sock: PathBuf,
    pub simul_sock: PathBuf,
    /// Every daemon the test started, in order; some may have exited or been replaced.
    daemons: Vec<Child>,
}

/// Unix socket paths are limited to ~104 bytes, and macOS's default temp dir is long.
fn short_tmp() -> PathBuf {
    match std::env::var("TMPDIR") {
        Ok(t) if t.len() < 40 => PathBuf::from(t),
        _ => PathBuf::from("/tmp"),
    }
}

impl Harness {
    pub fn new() -> Harness {
        Harness::with_config("blocked_threshold_ms = 100\n")
    }

    pub fn with_config(config: &str) -> Harness {
        let dir = tempfile::Builder::new()
            .prefix("st")
            .tempdir_in(short_tmp())
            .unwrap();
        // The daemon refuses socket directories other users can read.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(dir.path().join("config/simul")).unwrap();
        // Test daemons see no attached client, so every blocked or done pane would pop a
        // desktop notification on the developer's machine.
        let config = format!("{config}\n[notify]\nenabled = false\n");
        std::fs::write(dir.path().join("config/simul/config.toml"), config).unwrap();
        let h = Harness {
            tmux_sock: dir.path().join("t.sock"),
            simul_sock: dir.path().join("s.sock"),
            dir,
            daemons: Vec::new(),
        };
        // Outside any repo, so the sidebar's pane rows don't depend on this checkout's state.
        let cwd = h.dir.path().to_str().unwrap().to_owned();
        h.tmux(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-c",
            &cwd,
            "-s",
            "t",
            "-x",
            "200",
            "-y",
            "50",
            "sh",
        ]);
        h
    }

    pub fn tmux(&self, args: &[&str]) -> String {
        let out = Command::new("tmux")
            .arg("-S")
            .arg(&self.tmux_sock)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "tmux {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    pub fn tmux_env(&self) -> String {
        format!("{},0,0", self.tmux_sock.display())
    }

    pub fn simul(&self) -> Command {
        self.simul_at(Path::new(BIN))
    }

    /// Like `simul`, running the binary at `exe`.
    pub fn simul_at(&self, exe: &Path) -> Command {
        let mut c = Command::new(exe);
        c.env("SIMUL_SOCKET", &self.simul_sock)
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("CLAUDE_CONFIG_DIR", self.dir.path().join("claude-config"))
            .env("KIRO_HOME", self.dir.path().join("kiro-home"))
            .env("TMUX", self.tmux_env())
            .env_remove("TMUX_PANE");
        c
    }

    /// A `simul` command with neither `$SIMUL_SOCKET` nor `$TMUX`, as cron or a script outside
    /// tmux runs it. Daemon sockets live under `runtime` (`$XDG_RUNTIME_DIR`).
    pub fn simul_outside(&self, runtime: &Path) -> Command {
        let mut c = self.simul();
        c.env_remove("SIMUL_SOCKET")
            .env_remove("TMUX")
            .env("XDG_RUNTIME_DIR", runtime);
        c
    }

    /// Starts a daemon that derives its socket from the tmux socket, under `runtime`, and
    /// waits for that socket.
    pub fn start_derived_daemon(&mut self, runtime: &Path) {
        let mut cmd = self.simul_outside(runtime);
        cmd.arg("daemon")
            .arg("--tmux-socket")
            .arg(&self.tmux_sock)
            .stdin(Stdio::null());
        let child = spawn_retrying(&mut cmd);
        self.daemons.push(child);
        let dir = runtime.join("simul");
        eventually("derived daemon socket", || {
            std::fs::read_dir(&dir).is_ok_and(|entries| {
                entries.flatten().any(|e| {
                    e.path().extension().is_some_and(|x| x == "sock")
                        && UnixStream::connect(e.path()).is_ok()
                })
            })
        });
    }

    pub fn start_daemon(&mut self) {
        let cmd = self.simul();
        self.start_daemon_with(cmd, &[]);
    }

    /// Starts `cmd` (from `simul_at`) as the daemon with `args` after `daemon`, and waits for
    /// its socket. A daemon it replaces exits on its own.
    pub fn start_daemon_with(&mut self, mut cmd: Command, args: &[&str]) {
        cmd.arg("daemon")
            .args(args)
            .arg("--tmux-socket")
            .arg(&self.tmux_sock)
            .stdin(Stdio::null());
        let child = spawn_retrying(&mut cmd);
        self.daemons.push(child);
        eventually("daemon socket", || {
            UnixStream::connect(&self.simul_sock).is_ok()
        });
    }

    /// The daemon's one-line reply to `request`; `None` if it can't be had right now.
    pub fn request(&self, request: &str) -> Option<Value> {
        let mut stream = UnixStream::connect(&self.simul_sock).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        stream.write_all(format!("{request}\n").as_bytes()).ok()?;
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(stream), &mut line).ok()?;
        serde_json::from_str(&line).ok()
    }

    /// The running daemon's reply to `identify`: its `version` and `exe`.
    pub fn identify(&self) -> Option<Value> {
        self.request(r#"{"type":"identify"}"#)
    }

    /// The `run` the daemon publishes for `pane` (`Null` for none); `None` while the daemon
    /// doesn't list the pane.
    pub fn run_of(&self, pane: &str) -> Option<Value> {
        let status = self.request(r#"{"type":"list"}"#)?;
        status["windows"]
            .as_array()?
            .iter()
            .flat_map(|w| w["panes"].as_array().into_iter().flatten())
            .find(|p| p["id"] == pane)
            .map(|p| p["run"].clone())
    }

    /// Waits until the daemon lists `pane` with run state `want` (`None`: no run).
    pub fn wait_run(&self, pane: &str, want: Option<&str>) {
        let mut last = None;
        let ok = poll(Duration::from_secs(10), || {
            last = self.run_of(pane);
            last.as_ref().is_some_and(|r| r["state"].as_str() == want)
        });
        assert!(ok, "run of {pane}: want {want:?}, last {last:?}");
    }

    /// A `simul` command whose `program` (such as tmux or git) logs each call's arguments,
    /// one line each, to the returned file and then `exec`s the real one, so the process
    /// keeps its pid.
    pub fn simul_counting(&self, program: &str) -> (Command, PathBuf) {
        let real = Command::new("sh")
            .args(["-c", &format!("command -v {program}")])
            .output()
            .unwrap();
        let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
        assert!(!real.is_empty(), "no {program} on PATH");
        let bin = self.dir.path().join("counting-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = self.dir.path().join(format!("{program}-calls"));
        let script = bin.join(program);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >>'{}'\nexec '{real}' \"$@\"\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        let mut cmd = self.simul();
        cmd.env("PATH", format!("{}:{path}", bin.display()));
        (cmd, log)
    }

    /// The pid of the newest daemon this test started; an in-place restart keeps it.
    pub fn daemon_pid(&self) -> u32 {
        self.daemons.last().expect("no daemon started").id()
    }

    /// The daemon's log, beside its socket.
    pub fn daemon_log(&self) -> String {
        std::fs::read_to_string(self.simul_sock.with_extension("log")).unwrap_or_default()
    }

    /// Sends SIGTERM to the newest daemon, as `pkill` does, and waits for it to exit.
    pub fn term_daemon(&mut self) -> std::process::ExitStatus {
        let mut d = self.daemons.pop().expect("no daemon to stop");
        let status = Command::new("kill")
            .args(["-TERM", &d.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "kill -TERM {}: {status:?}", d.id());
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = d.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > end {
                // Not reaped otherwise; the test fails below either way.
                let _ = d.kill();
                panic!("daemon {} still running 5s after SIGTERM", d.id());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn stop_daemon(&mut self) {
        for mut d in self.daemons.drain(..) {
            // Already-exited daemons are fine; the test only needs them gone.
            let _ = d.kill();
            let _ = d.wait();
        }
        let _ = std::fs::remove_file(&self.simul_sock);
    }

    pub fn first_pane(&self) -> String {
        self.tmux(&["display-message", "-p", "-t", "t", "#{pane_id}"])
    }

    /// A new window in session `t` running `command`. It starts in the harness's own dir:
    /// without `-c` tmux would use this process's, the repo, whose git status would then
    /// stand in for the plain path tests expect.
    pub fn new_pane(&self, command: &str) -> String {
        let dir = self.dir.path().to_string_lossy().into_owned();
        self.tmux(&[
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "t:",
            "-c",
            &dir,
            command,
        ])
    }

    pub fn hook(&self, pane: &str, event: &str, payload: &str) -> Output {
        self.hook_as("claude", pane, event, payload)
    }

    pub fn hook_as(&self, agent: &str, pane: &str, event: &str, payload: &str) -> Output {
        let mut child = self
            .simul()
            .args(["hook", agent, event])
            .env("TMUX_PANE", pane)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "hook exit: {:?}", out.status);
        assert!(out.stdout.is_empty(), "hook wrote stdout: {:?}", out.stdout);
        out
    }

    pub fn hook_fixture(&self, pane: &str, event: &str, file: &str) {
        self.agent_hook_fixture("claude", pane, event, file);
    }

    /// Sends `fixtures/<agent>/hooks/<file>.json` as `agent`'s `event` hook.
    pub fn agent_hook_fixture(&self, agent: &str, pane: &str, event: &str, file: &str) {
        let payload =
            std::fs::read_to_string(fixture(&format!("{agent}/hooks/{file}.json"))).unwrap();
        self.hook_as(agent, pane, event, &payload);
    }

    pub fn ls(&self) -> Vec<Value> {
        let out = self.simul().args(["ls", "--json"]).output().unwrap();
        assert!(
            out.status.success(),
            "ls: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    }

    pub fn state_of(&self, pane: &str) -> Option<String> {
        self.ls()
            .into_iter()
            .find(|r| r["pane"] == pane)
            .map(|r| r["state"].as_str().unwrap().to_owned())
    }

    /// A pane's `state` and `since_ms` as `ls --json` reports them.
    pub fn record_of(&self, pane: &str) -> Option<(String, u64)> {
        self.ls().into_iter().find(|r| r["pane"] == pane).map(|r| {
            (
                r["state"].as_str().unwrap().to_owned(),
                r["since_ms"].as_u64().unwrap(),
            )
        })
    }

    /// A fake Claude pane whose turn finished while nobody looked: `done`. Returns the pane and
    /// its record.
    pub fn finished_agent(&self) -> (String, (String, u64)) {
        let pane = self.fake_claude_pane("done");
        self.hook_fixture(&pane, "Stop", "Stop");
        self.wait_state(&pane, Some("done"));
        let rec = self.record_of(&pane).unwrap();
        (pane, rec)
    }

    pub fn wait_state(&self, pane: &str, want: Option<&str>) {
        let mut last = None;
        let ok = poll(Duration::from_secs(5), || {
            last = self.state_of(pane);
            last.as_deref() == want
        });
        assert!(ok, "pane {pane}: wanted {want:?}, last saw {last:?}");
    }

    /// A pane whose foreground process is named `claude`, showing a recorded screen.
    pub fn fake_claude_pane(&self, screen: &str) -> String {
        self.fake_claude_pane_in(screen, self.dir.path())
    }

    /// Like `fake_claude_pane`, with the pane's working directory set to `cwd`.
    pub fn fake_claude_pane_in(&self, screen: &str, cwd: &Path) -> String {
        self.fake_agent_pane("claude", "claude", screen, cwd)
    }

    /// A pane whose foreground process is named `process`, showing
    /// `fixtures/<agent>/screens/<screen>.txt`.
    pub fn fake_agent_pane(&self, agent: &str, process: &str, screen: &str, cwd: &Path) -> String {
        let fake = self.dir.path().join(process);
        if !fake.exists() {
            std::fs::copy(fake_agent_bin(), &fake).unwrap();
        }
        let cmd = format!(
            "exec '{}' '{}'",
            fake.display(),
            fixture(&format!("{agent}/screens/{screen}.txt")).display()
        );
        let pane = self.tmux(&[
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "t:",
            "-c",
            &cwd.to_string_lossy(),
            &cmd,
        ]);
        eventually(&format!("fake {process} running"), || {
            self.tmux(&[
                "display-message",
                "-p",
                "-t",
                &pane,
                "#{pane_current_command}",
            ]) == process
        });
        pane
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop_daemon();
        // The server may already be gone if a test killed it.
        let _ = Command::new("tmux")
            .arg("-S")
            .arg(&self.tmux_sock)
            .arg("kill-server")
            .stderr(Stdio::null())
            .status();
    }
}

/// Copies of system binaries are killed on macOS, so the fake agent is built from
/// `examples/fake_agent.rs`.
fn fake_agent_bin() -> PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let status = Command::new(env!("CARGO"))
                .args(["build", "--quiet", "--example", "fake_agent"])
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .status()
                .unwrap();
            assert!(status.success(), "failed to build examples/fake_agent");
            Path::new(BIN).parent().unwrap().join("examples/fake_agent")
        })
        .clone()
}

/// A git repo with one commit on `branch`.
pub fn git_repo(dir: &Path, branch: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", branch]);
    git(&["commit", "-q", "--allow-empty", "-m", "chore: init"]);
}

/// Spawns `cmd`, retrying while Linux reports its binary busy. A binary a test just copied
/// stays open for writing in any child another test thread forked during the copy, until
/// that child execs, and Linux refuses to run a file open for writing (ETXTBSY).
pub fn spawn_retrying(cmd: &mut Command) -> Child {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match cmd.spawn() {
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => {
                return result.unwrap_or_else(|e| panic!("failed to spawn {cmd:?}: {e}"));
            }
        }
    }
}

pub fn poll(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    f()
}

pub fn eventually(what: &str, f: impl FnMut() -> bool) {
    assert!(
        poll(Duration::from_secs(5), f),
        "timed out waiting for {what}"
    );
}
