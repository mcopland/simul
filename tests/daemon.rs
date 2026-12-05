mod common;

use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{Harness, eventually, poll};

#[test]
fn hook_events_drive_ls() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.first_pane();

    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    h.wait_state(&pane, Some("idle"));
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    h.wait_state(&pane, Some("working"));
    h.hook_fixture(&pane, "Notification", "Notification-permission_prompt");
    h.wait_state(&pane, Some("blocked"));
    h.hook_fixture(&pane, "PostToolUse", "PostToolUse");
    h.wait_state(&pane, Some("working"));
    h.hook_fixture(&pane, "Stop", "Stop");
    h.wait_state(&pane, Some("done"));

    let rec = h
        .ls()
        .into_iter()
        .find(|r| r["pane"] == pane.as_str())
        .unwrap();
    assert_eq!(rec["session"], "t");
    assert_eq!(rec["window"], 0);
    assert_eq!(rec["agent"], "claude");
    assert_eq!(rec["cwd"], "/home/user/src/scratch");

    h.hook_fixture(&pane, "SessionEnd", "SessionEnd");
    h.wait_state(&pane, None);
}

#[test]
fn kiro_hook_events_drive_ls() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.first_pane();
    let kiro = |event: &str| h.agent_hook_fixture("kiro", &pane, event, event);

    kiro("SessionStart");
    h.wait_state(&pane, Some("idle"));
    kiro("UserPromptSubmit");
    h.wait_state(&pane, Some("working"));
    kiro("PreToolUse");
    kiro("PostToolUse");
    kiro("Stop");
    h.wait_state(&pane, Some("done"));

    let rec = h
        .ls()
        .into_iter()
        .find(|r| r["pane"] == pane.as_str())
        .unwrap();
    assert_eq!(rec["agent"], "kiro");
    assert_eq!(rec["session_id"], "sess_01jf3k9q7w2m5n8p4r6t0v2x4z");
    assert_eq!(rec["cwd"], "/home/user/src/scratch");

    kiro("SessionEnd");
    h.wait_state(&pane, None);
}

#[test]
fn hook_is_silent_and_exits_zero_without_daemon() {
    let h = Harness::new();
    let run = |args: &[&str]| {
        let out = h
            .simul()
            .args(args)
            .env("TMUX", "/nonexistent/tmux.sock,0,0")
            .env("SIMUL_SOCKET", h.dir.path().join("none.sock"))
            .env("TMUX_PANE", "%0")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", out.status);
        assert!(out.stdout.is_empty(), "{args:?} wrote stdout");
    };
    run(&["hook", "claude", "Stop"]);
    run(&["hook"]);
    run(&["hook", "claude", "Stop", "--bogus"]);
    run(&["hook", "kiro", "Stop"]);
}

#[test]
fn hook_gives_up_within_budget_when_stdin_stays_open() {
    let mut h = Harness::new();
    h.start_daemon();
    let start = Instant::now();
    let mut child = h
        .simul()
        .args(["hook", "claude", "Stop"])
        .env("TMUX_PANE", h.first_pane())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success());
    assert!(
        start.elapsed() < Duration::from_millis(1000),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn hook_starts_daemon_on_demand() {
    let h = Harness::new();
    let pane = h.first_pane();
    h.hook_fixture(&pane, "SessionStart", "SessionStart");
    eventually("daemon autostart", || {
        std::os::unix::net::UnixStream::connect(&h.simul_sock).is_ok()
    });
    // The first event may be lost while the daemon starts; the next one registers the pane.
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    h.wait_state(&pane, Some("working"));
    h.tmux(&["kill-server"]);
    eventually("daemon exits with tmux", || {
        std::os::unix::net::UnixStream::connect(&h.simul_sock).is_err()
    });
    let server_back = || {
        std::process::Command::new("tmux")
            .arg("-S")
            .arg(&h.tmux_sock)
            .arg("list-sessions")
            .output()
            .is_ok_and(|o| o.status.success())
    };
    assert!(
        !poll(Duration::from_secs(2), server_back),
        "a tmux server came back after kill-server"
    );
}

#[test]
fn killed_pane_is_dropped() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.new_pane("sleep 600");
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    h.wait_state(&pane, Some("working"));
    h.tmux(&["kill-pane", "-t", &pane]);
    h.wait_state(&pane, None);
}

#[test]
fn plain_pane_processes_are_running_then_finished_until_viewed() {
    // The sidebar is hidden here, so check every second rather than every 10.
    let mut h =
        Harness::with_config("blocked_threshold_ms = 100\n[panes]\nhidden_check_secs = 1\n");
    h.start_daemon();
    // zsh, not sh: macOS's sh shows as bash, so an sh pane can't tell a bash script from
    // its own prompt.
    let zsh = std::process::Command::new("zsh")
        .args(["-fc", "true"])
        .status();
    assert!(
        zsh.as_ref().is_ok_and(|s| s.success()),
        "this test needs zsh on PATH: {zsh:?}"
    );
    // tmux runs the command through its default shell, which then execs zsh. A bash default,
    // as on CI, can show for an instant before zsh; that must not read as a finished command.
    h.tmux(&["set-option", "-g", "default-shell", "/bin/bash"]);
    // The daemon answers a list only after its first look, which judges every pane already
    // there at once; the zsh pane must come after it to be new.
    h.wait_run(&h.first_pane(), None);
    let pane = h.new_pane("zsh -f");
    h.wait_run(&pane, None);
    // A new pane goes unjudged while it settles; looks past that must still find nothing run.
    let ran = poll(Duration::from_millis(2500), || {
        h.run_of(&pane).is_some_and(|r| !r.is_null())
    });
    assert!(!ran, "a run before anything ran: {:?}", h.run_of(&pane));
    // Long enough for the once-a-second poll to catch on a loaded machine.
    h.tmux(&["send-keys", "-t", &pane, "sleep 4", "Enter"]);
    h.wait_run(&pane, Some("running"));
    // The harness has no client, so nothing is viewed and the finish stays.
    h.wait_run(&pane, Some("finished"));
    // A script reads as its interpreter, a shell name, yet not this pane's shell.
    let script = h.dir.path().join("build.sh");
    std::fs::write(&script, "sleep 4\n").unwrap();
    let run_script = format!("sh {}", script.display());
    h.tmux(&["send-keys", "-t", &pane, &run_script, "Enter"]);
    h.wait_run(&pane, Some("running"));
    h.wait_run(&pane, Some("finished"));
    h.tmux(&["send-keys", "-t", &pane, "less /etc/hosts", "Enter"]);
    h.wait_run(&pane, Some("interactive"));
}

#[test]
fn a_pane_started_with_a_long_command_shows_it_running() {
    let mut h = Harness::new();
    h.start_daemon();
    let out = h.simul().arg("toggle").output().unwrap();
    assert!(out.status.success(), "toggle: {out:?}");
    h.wait_run(&h.first_pane(), None);
    // Its command never changes, so nothing tmux reports after the pane settles says so.
    let pane = h.new_pane("sleep 600");
    h.wait_run(&pane, Some("running"));
}

#[test]
fn runs_off_tracks_no_plain_pane_and_sets_no_command_hooks() {
    let mut h = Harness::with_config("blocked_threshold_ms = 100\n[panes]\nruns = false\n");
    h.start_daemon();
    let out = h.simul().arg("toggle").output().unwrap();
    assert!(out.status.success(), "toggle: {out:?}");
    h.wait_run(&h.first_pane(), None);
    eventually("the daemon's focus hook", || {
        h.tmux(&["show-hooks", "-g", "pane-focus-in"])
            .contains("display-message -c ")
    });
    for hook in ["pane-command-started", "pane-command-finished"] {
        let set = h.tmux(&["show-hooks", "-g", hook]);
        assert!(!set.contains("display-message -c "), "{hook}: {set}");
    }
    let pane = h.new_pane("sleep 600");
    h.wait_run(&pane, None);
    // Past the second a new pane settles, when a tracked run would show.
    let ran = poll(Duration::from_millis(3000), || {
        h.run_of(&pane).is_some_and(|r| !r.is_null())
    });
    assert!(!ran, "a run with runs off: {:?}", h.run_of(&pane));
}

#[test]
fn a_shells_osc_133_marks_say_how_a_command_ended() {
    let mut h = Harness::new();
    h.start_daemon();
    // Runs show in sidebars, and while those are shown the pane-command hooks bring each
    // start and end in at once.
    let out = h.simul().arg("toggle").output().unwrap();
    assert!(out.status.success(), "toggle: {out:?}");
    h.wait_run(&h.first_pane(), None);
    let pane = h.new_pane("sh");
    h.wait_run(&pane, None);
    // What a shell with OSC 133 integration prints around a command, after the new pane
    // has settled.
    let command = |status: u8| {
        format!("sleep 1.5; printf '\\033]133;C\\007'; sleep 1; printf '\\033]133;D;{status}\\007'")
    };
    h.tmux(&["send-keys", "-t", &pane, &command(1), "Enter"]);
    h.wait_run(&pane, Some("running"));
    // The harness has no client, so nothing is viewed and the outcome stays.
    h.wait_run(&pane, Some("failed"));
    h.tmux(&["send-keys", "-t", &pane, &command(0), "Enter"]);
    h.wait_run(&pane, Some("running"));
    h.wait_run(&pane, Some("succeeded"));
}

#[test]
fn recovery_scan_classifies_running_agents() {
    let mut h = Harness::new();
    let blocked = h.fake_claude_pane("approval");
    let idle = h.fake_claude_pane("done");
    h.start_daemon();
    h.wait_state(&blocked, Some("blocked"));
    h.wait_state(&idle, Some("idle"));
    assert_eq!(h.ls().len(), 2, "plain shells must not be recovered");
}

#[test]
fn screen_scrape_clears_stuck_working() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.fake_claude_pane("done");
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    // Denied or interrupted turns send no further hook; the screen shows the prompt again.
    h.wait_state(&pane, Some("idle"));
}

#[test]
fn screen_scrape_detects_approval_before_notification() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.fake_claude_pane("approval");
    h.hook_fixture(&pane, "PreToolUse", "PreToolUse");
    h.wait_state(&pane, Some("blocked"));
}

#[test]
fn kiro_scrape_detects_approval() {
    let mut h = Harness::new();
    h.start_daemon();
    let cwd = h.dir.path().to_path_buf();
    let pane = h.fake_agent_pane("kiro", "kiro-cli", "approval", &cwd);
    h.agent_hook_fixture("kiro", &pane, "PreToolUse", "PreToolUse");
    // Kiro has no permission hook; only the screen shows the prompt.
    h.wait_state(&pane, Some("blocked"));
}

#[test]
fn kiro_approval_patterns_come_from_config() {
    let mut h = Harness::with_config(
        "blocked_threshold_ms = 100\n[kiro]\napproval_patterns = [\"Creating:\"]\n",
    );
    h.start_daemon();
    let cwd = h.dir.path().to_path_buf();
    let pane = h.fake_agent_pane("kiro", "kiro-cli", "answered", &cwd);
    h.agent_hook_fixture("kiro", &pane, "PreToolUse", "PreToolUse");
    h.wait_state(&pane, Some("blocked"));
}

#[test]
fn ls_table_lists_agents() {
    let mut h = Harness::new();
    h.start_daemon();
    let pane = h.first_pane();
    h.hook_fixture(&pane, "Stop", "Stop");
    h.wait_state(&pane, Some("done"));
    let out = h.simul().arg("ls").output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("PANE"), "{text}");
    assert!(
        text.contains(&pane) && text.contains("done") && text.contains("t:0"),
        "{text}"
    );
}

#[test]
fn ls_without_daemon_explains() {
    let h = Harness::new();
    let out = h.simul().arg("ls").output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("simul daemon") && err.contains("s.sock"),
        "{err}"
    );
}

#[test]
fn recovered_panes_get_their_branch() {
    let mut h = Harness::new();
    let repo = h.dir.path().join("repo");
    common::git_repo(&repo, "feat/scan");
    let pane = h.fake_claude_pane_in("done", &repo);
    h.start_daemon();
    let mut branch = None;
    let ok = common::poll(std::time::Duration::from_secs(5), || {
        branch = h
            .ls()
            .into_iter()
            .find(|r| r["pane"] == pane.as_str())
            .and_then(|r| r["branch"].as_str().map(str::to_owned));
        branch.is_some()
    });
    assert!(ok, "no branch for recovered pane");
    assert_eq!(branch.as_deref(), Some("feat/scan"));
}

#[test]
fn rows_without_git_fields_read_no_git_status() {
    let mut h = Harness::with_config(
        "blocked_threshold_ms = 100\n[sidebar]\nagent_line = \"{agent} {age}\"\npane_line = \"{path}\"\n",
    );
    let repo = h.dir.path().join("repo");
    common::git_repo(&repo, "feat/scan");
    let pane = h.fake_claude_pane_in("done", &repo);
    let (cmd, calls) = h.simul_counting("git");
    h.start_daemon_with(cmd, &[]);
    eventually("the recovered pane", || {
        h.ls().iter().any(|r| r["pane"] == pane.as_str())
    });
    h.hook_fixture(&pane, "Stop", "Stop");
    let read = || {
        std::fs::read_to_string(&calls)
            .unwrap_or_default()
            .contains("status")
    };
    assert!(
        !poll(Duration::from_secs(2), read),
        "git with no git field shown:\n{}",
        std::fs::read_to_string(&calls).unwrap_or_default()
    );
    let rec = h.ls().into_iter().find(|r| r["pane"] == pane.as_str());
    assert_eq!(
        rec.map(|r| r["branch"].clone()),
        Some(serde_json::Value::Null)
    );
}

#[test]
fn model_and_effort_come_from_the_transcript_after_each_turn() {
    // Transcripts are read only while a row shows the model or effort.
    let mut h = Harness::with_config(
        "blocked_threshold_ms = 100\n[sidebar]\nagent_line = \"{place} {model} {age}\"\n",
    );
    h.start_daemon();
    let pane = h.first_pane();
    let transcript = h.dir.path().join("t.jsonl");
    let reply = |model: &str, effort: &str| {
        format!(
            "{{\"type\":\"assistant\",\"isSidechain\":false,\"effort\":\"{effort}\",\"message\":{{\"model\":\"{model}\"}}}}\n"
        )
    };
    std::fs::write(&transcript, reply("claude-opus-5-5", "high")).unwrap();
    let payload = |event: &str| {
        serde_json::json!({
            "hook_event_name": event, "session_id": "s", "cwd": "/w",
            "transcript_path": transcript, "effort": {"level": "high"},
        })
        .to_string()
    };
    h.hook(&pane, "SessionStart", &payload("SessionStart"));
    h.hook(&pane, "Stop", &payload("Stop"));
    let model = || {
        h.ls()
            .into_iter()
            .find(|r| r["pane"] == pane.as_str())
            .map(|r| {
                (
                    r["model"].as_str().map(str::to_owned),
                    r["effort"].as_str().map(str::to_owned),
                )
            })
    };
    eventually("opus from transcript", || {
        model() == Some((Some("claude-opus-5-5".into()), Some("high".into())))
    });
    // A /model switch shows up in the transcript; the next Stop picks it up.
    let mut text = std::fs::read_to_string(&transcript).unwrap();
    text.push_str(&reply("claude-sonnet-5-5", "low"));
    std::fs::write(&transcript, text).unwrap();
    h.hook(&pane, "Stop", &payload("Stop"));
    eventually("sonnet after switch", || {
        model() == Some((Some("claude-sonnet-5-5".into()), Some("low".into())))
    });
    let out = h.simul().arg("ls").output().unwrap();
    let table = String::from_utf8(out.stdout).unwrap();
    assert!(
        table.contains("Sonnet 5.5") && table.contains(" low "),
        "{table}"
    );
}

/// Writes the live status file Claude Code keeps for a session, owned by this test process.
fn write_session(h: &Harness, pane: &str, status: &str) {
    let dir = h.dir.path().join("claude-config/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let window = h.tmux(&["display-message", "-p", "-t", pane, "#{window_id}"]);
    let pid = std::process::id();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let body = format!(
        r#"{{"pid":{pid},"tmux":"t:{window}.{pane}","status":"{status}","statusUpdatedAt":{now}}}"#
    );
    // Rename so the daemon never reads a half-written file.
    let tmp = dir.join(format!("{pid}.json.tmp"));
    std::fs::write(&tmp, body).unwrap();
    std::fs::rename(&tmp, dir.join(format!("{pid}.json"))).unwrap();
}

#[test]
fn live_session_file_drives_state_without_hooks() {
    let mut h = Harness::new();
    let pane = h.fake_claude_pane("done");
    write_session(&h, &pane, "busy");
    h.start_daemon();
    h.wait_state(&pane, Some("working"));
    write_session(&h, &pane, "waiting");
    h.wait_state(&pane, Some("blocked"));
    // Esc fires no hook; only the session file says the turn is over.
    h.hook_fixture(&pane, "UserPromptSubmit", "UserPromptSubmit");
    h.wait_state(&pane, Some("working"));
    write_session(&h, &pane, "idle");
    h.wait_state(&pane, Some("idle"));
}

#[test]
fn unknown_config_keys_are_logged() {
    let mut h = Harness::with_config("blocked_treshold_ms = 100\n");
    h.start_daemon();
    eventually("the warning in the log", || {
        h.daemon_log().contains("ignoring unknown config keys")
    });
    assert!(
        h.daemon_log().contains("blocked_treshold_ms"),
        "{}",
        h.daemon_log()
    );
}

#[test]
fn sigterm_removes_the_daemons_tmux_hooks_and_socket() {
    let mut h = Harness::new();
    h.start_daemon();
    let simul_hooks = |h: &Harness| -> Vec<String> {
        [
            "pane-focus-in",
            "pane-focus-out",
            "client-resized",
            "pane-command-started",
            "pane-command-finished",
        ]
        .iter()
        .flat_map(|hook| {
            h.tmux(&["show-hooks", "-g", hook])
                .lines()
                .filter(|l| l.contains("display-message -c "))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
    };
    eventually("the daemon's tmux hooks", || simul_hooks(&h).len() == 5);
    // Another daemon on this tmux server (a dev build with its own control client) wrote
    // last here.
    let theirs = "display-message -c client-1 'simul resized'";
    h.tmux(&["set-hook", "-g", "client-resized[7463]", theirs]);
    let status = h.term_daemon();
    assert!(status.success(), "daemon exit after SIGTERM: {status:?}");
    assert!(!h.simul_sock.exists(), "socket left behind");
    let left = simul_hooks(&h);
    assert_eq!(
        left.len(),
        1,
        "only the other daemon's hook stays: {left:?}"
    );
    assert!(left[0].contains("client-1 "), "{left:?}");
    assert!(
        h.daemon_log().contains("daemon exiting: terminated"),
        "log: {}",
        h.daemon_log()
    );
    // The benchmark reads this line for the CPU of the daemon and the processes it ran.
    assert!(
        h.daemon_log().contains("daemon cpu: own "),
        "log: {}",
        h.daemon_log()
    );
}

#[test]
fn a_restarted_daemon_keeps_each_agents_state_and_age() {
    let mut h = Harness::new();
    h.start_daemon();
    let (kept, before) = h.finished_agent();
    let (closed, _) = h.finished_agent();
    // Ages are in whole milliseconds; a restored one must not move.
    std::thread::sleep(Duration::from_millis(20));
    assert!(h.term_daemon().success());
    h.tmux(&["kill-pane", "-t", &closed]);
    h.start_daemon();
    assert_eq!(h.record_of(&kept), Some(before), "{}", h.daemon_log());
    assert_eq!(h.record_of(&closed), None);
}
