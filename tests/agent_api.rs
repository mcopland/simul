mod common;

use common::Harness;
use serde_json::Value;

#[test]
fn tmux_socket_flag_reaches_the_daemon_outside_tmux() {
    let mut h = Harness::new();
    let runtime = h.dir.path().join("run");
    h.start_derived_daemon(&runtime);
    let pane = h.first_pane();
    // The hook finds this daemon the way a real hook does: from $TMUX, not $SIMUL_SOCKET.
    let mut hook = h
        .simul_outside(&runtime)
        .args(["hook", "claude", "SessionStart"])
        .env("TMUX", h.tmux_env())
        .env("TMUX_PANE", &pane)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let payload = std::fs::read(common::fixture("claude/hooks/SessionStart.json")).unwrap();
    std::io::Write::write_all(hook.stdin.as_mut().unwrap(), &payload).unwrap();
    drop(hook.stdin.take());
    assert!(hook.wait().unwrap().success());

    let ls = |args: &[&str]| -> Vec<Value> {
        let out = h.simul_outside(&runtime).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "simul {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    };
    let sock = h.tmux_sock.to_str().unwrap().to_owned();
    common::eventually("pane listed via --tmux-socket", || {
        ls(&["--tmux-socket", &sock, "ls", "--json"])
            .iter()
            .any(|r| r["pane"] == pane.as_str())
    });
    // The flag is global, so it also works after the subcommand.
    assert!(
        ls(&["ls", "--json", "--tmux-socket", &sock])
            .iter()
            .any(|r| r["pane"] == pane.as_str())
    );
}

/// Reads `child`'s stdout lines on a thread, so a test can wait for each with a timeout.
fn lines_of(child: &mut std::process::Child) -> std::sync::mpsc::Receiver<String> {
    use std::io::BufRead;
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

fn next_json(rx: &std::sync::mpsc::Receiver<String>) -> Value {
    let line = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("no event within 5s");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad event {line:?}: {e}"))
}

#[test]
fn watch_json_prints_a_snapshot_then_changes() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.first_pane();
    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    h.wait_state(&pane, Some("idle"));

    let mut child = h
        .simul()
        .args(["watch", "--json"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let rx = lines_of(&mut child);
    let snap = next_json(&rx);
    assert_eq!(snap["schema_version"], 1);
    assert_eq!(snap["event"], "snapshot");
    assert_eq!(snap["pane"], pane.as_str());
    assert_eq!(snap["agent"], "claude");
    assert_eq!(snap["state"], "idle");
    assert_eq!(snap["session"], "t");
    assert_eq!(snap["workspace"], Value::Null);

    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    let change = next_json(&rx);
    assert_eq!(change["event"], "change");
    assert_eq!(change["prev_state"], "idle");
    assert_eq!(change["state"], "working");

    h.hook_fixture(&pane, "SessionEnd", "SessionEnd");
    let removed = next_json(&rx);
    assert_eq!(removed["event"], "removed");
    assert_eq!(removed["prev_state"], "working");
    assert_eq!(removed["state"], Value::Null);

    child.kill().unwrap();
    child.wait().unwrap();
}

fn wait_cmd(h: &Harness, args: &[&str]) -> std::process::Output {
    h.simul().arg("wait").args(args).output().unwrap()
}

#[test]
fn wait_returns_at_once_when_the_state_already_matches() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.first_pane();
    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    h.wait_state(&pane, Some("idle"));
    let out = wait_cmd(&h, &[&pane, "--state", "done,idle", "--timeout", "5s"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "idle");
    // session:window resolves to the window's agent.
    let out = wait_cmd(&h, &["t:0", "--state", "idle", "--timeout", "5s"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn wait_blocks_until_the_agent_reaches_the_state() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.first_pane();
    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    h.wait_state(&pane, Some("working"));
    let child = h
        .simul()
        .args(["wait", &pane, "--state", "done", "--timeout", "10s"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    h.hook_fixture(&pane, "Stop", "Stop");
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
}

#[test]
fn wait_times_out_with_exit_124_naming_the_last_state() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.first_pane();
    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    h.wait_state(&pane, Some("working"));
    let out = wait_cmd(&h, &[&pane, "--state", "done", "--timeout", "300ms"]);
    assert_eq!(out.status.code(), Some(124));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&pane) && err.contains("last state: working") && err.contains("300ms"),
        "{err}"
    );
}

#[test]
fn wait_exits_3_when_the_agent_exits_or_the_pane_closes() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.new_pane("sh");
    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    h.wait_state(&pane, Some("working"));
    let child = h
        .simul()
        .args(["wait", &pane, "--state", "done", "--timeout", "10s"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    h.hook_fixture(&pane, "SessionEnd", "SessionEnd");
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("agent in") && err.contains("exited"), "{err}");

    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    h.wait_state(&pane, Some("working"));
    let child = h
        .simul()
        .args(["wait", &pane, "--state", "done", "--timeout", "10s"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    h.tmux(&["kill-pane", "-t", &pane]);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("closed"), "{err}");
}

#[test]
fn wait_rejects_unknown_targets_and_states() {
    let mut h = Harness::new();
    h.start_daemon();
    let out = wait_cmd(&h, &["%999", "--state", "idle", "--timeout", "5s"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no pane %999"));
    let out = wait_cmd(&h, &["t:0", "--state", "sleeping"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown state"));
}

#[test]
fn read_prints_the_last_lines_of_any_pane() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.new_pane("seq 1 200; exec sleep 60");
    common::eventually("pane listed", || {
        h.simul()
            .args(["read", &pane])
            .output()
            .unwrap()
            .status
            .success()
    });
    common::eventually("seq output", || {
        let out = h
            .simul()
            .args(["read", &pane, "--lines", "3"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout) == "198\n199\n200\n"
    });
    // Scrollback counts: 120 lines reach past the 50-row screen.
    let out = h
        .simul()
        .args(["read", &pane, "--lines", "120"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.lines().count(), 120, "{text}");
    assert_eq!(text.lines().next(), Some("81"));
}

fn screen(h: &Harness, pane: &str) -> String {
    h.tmux(&["capture-pane", "-p", "-J", "-t", pane])
}

fn idle_claude(h: &Harness) -> String {
    let pane = h.fake_claude_pane("idle");
    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    h.wait_state(&pane, Some("idle"));
    pane
}

#[test]
fn send_pastes_the_prompt_into_an_agent_pane() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = idle_claude(&h);
    let out = h
        .simul()
        .args(["send", &pane, "fix the flaky test", "--no-confirm"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    common::eventually("prompt on screen", || {
        screen(&h, &pane).contains("fix the flaky test")
    });
}

#[test]
fn send_reads_a_multi_line_prompt_from_stdin() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = idle_claude(&h);
    let mut child = h
        .simul()
        .args(["send", &pane, "--file", "-", "--no-confirm"])
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"first line\nsecond line\n").unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    common::eventually("both lines on screen", || {
        let s = screen(&h, &pane);
        s.contains("first line") && s.contains("second line")
    });
}

#[test]
fn send_waits_until_the_agent_takes_the_prompt() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = idle_claude(&h);
    let child = h
        .simul()
        .args(["send", &pane, "go", "--confirm-timeout", "10s"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    common::eventually("prompt on screen", || screen(&h, &pane).contains("go"));
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn send_exits_124_when_the_agent_never_starts() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = idle_claude(&h);
    let out = h
        .simul()
        .args(["send", &pane, "go", "--confirm-timeout", "300ms"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("did not start working") && err.contains("state idle"),
        "{err}"
    );
}

#[test]
fn send_refuses_shells_unless_forced() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.new_pane("exec sleep 60");
    common::eventually("pane listed", || {
        h.simul()
            .args(["read", &pane])
            .output()
            .unwrap()
            .status
            .success()
    });
    let out = h
        .simul()
        .args(["send", &pane, "rm -rf /"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("not a tracked agent") && err.contains("--force"),
        "{err}"
    );
    assert!(!screen(&h, &pane).contains("rm -rf"));

    let out = h
        .simul()
        .args(["send", &pane, "echo forced", "--force"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    common::eventually("forced text on screen", || {
        screen(&h, &pane).contains("echo forced")
    });
}

#[test]
fn send_refuses_a_blocked_agent_and_its_own_pane() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.fake_claude_pane("approval");
    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    h.hook_fixture(&pane, "PreToolUse", "PreToolUse");
    h.hook_fixture(&pane, "Notification", "Notification-permission_prompt");
    h.wait_state(&pane, Some("blocked"));
    let out = h.simul().args(["send", &pane, "1"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("waiting on a prompt"));

    let out = h
        .simul()
        .args(["send", &pane, "hi", "--force"])
        .env("TMUX_PANE", &pane)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("the pane this command runs in"));
}
