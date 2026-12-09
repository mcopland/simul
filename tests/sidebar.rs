mod common;

use std::collections::HashSet;
use std::time::Duration;

use common::{Harness, eventually, git_repo, poll};
use simul::sidebar::model;

/// (pane, window, width) of every tagged sidebar.
fn sidebars(h: &Harness) -> Vec<(String, String, u32)> {
    h.tmux(&[
        "list-panes",
        "-a",
        "-F",
        "#{pane_id} #{window_id} #{pane_width} #{@simul-sidebar}",
    ])
    .lines()
    .filter_map(|l| {
        let f: Vec<&str> = l.split(' ').collect();
        (f.get(3) == Some(&"1")).then(|| (f[0].into(), f[1].into(), f[2].parse().unwrap()))
    })
    .collect()
}

fn windows(h: &Harness) -> HashSet<String> {
    h.tmux(&["list-windows", "-a", "-F", "#{window_id}"])
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The pane's directory as its sidebar row shows it outside git.
fn place_of(h: &Harness, target: &str) -> String {
    let path = h.tmux(&[
        "display-message",
        "-p",
        "-t",
        target,
        "#{pane_current_path}",
    ]);
    model::short_path(&path, &std::env::var("HOME").unwrap_or_default())
}

/// The line under the first line that reads `above`, trimmed.
fn line_under(screen: &str, above: &str) -> Option<String> {
    let mut lines = screen.lines();
    lines.find(|l| l.trim_end() == above)?;
    lines.next().map(|l| l.trim().to_owned())
}

fn toggle(h: &Harness) {
    let out = h.simul().arg("toggle").output().unwrap();
    assert!(
        out.status.success(),
        "toggle: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn toggle_adds_and_removes_sidebars_in_every_window() {
    let mut h = Harness::new();
    h.new_pane("sleep 600");
    h.start_daemon();
    toggle(&h);
    let side = sidebars(&h);
    assert_eq!(side.len(), 2, "{side:?}");
    assert_eq!(
        side.iter().map(|s| s.1.clone()).collect::<HashSet<_>>(),
        windows(&h)
    );
    assert!(side.iter().all(|s| s.2 == quarter(&h, &s.1)), "{side:?}");
    eventually("sidebar process running", || {
        h.tmux(&[
            "display-message",
            "-p",
            "-t",
            &side[0].0,
            "#{pane_current_command}",
        ]) == "simul"
    });
    toggle(&h);
    eventually("sidebars removed", || sidebars(&h).is_empty());
}

#[test]
fn new_window_gets_a_sidebar_while_on() {
    let mut h = Harness::new();
    h.start_daemon();
    toggle(&h);
    h.new_pane("sleep 600");
    eventually("sidebar in new window", || sidebars(&h).len() == 2);
}

#[test]
fn closing_the_last_other_pane_closes_the_window() {
    let mut h = Harness::new();
    let pane = h.new_pane("sleep 600");
    h.start_daemon();
    toggle(&h);
    let window = h.tmux(&["display-message", "-p", "-t", &pane, "#{window_id}"]);
    h.tmux(&["kill-pane", "-t", &pane]);
    eventually("window closed", || !windows(&h).contains(&window));
    assert_eq!(sidebars(&h).len(), 1, "the other window keeps its sidebar");
}

/// A quarter of `window`'s width: what its sidebar should take.
fn quarter(h: &Harness, window: &str) -> u32 {
    let width: u32 = h
        .tmux(&["display-message", "-p", "-t", window, "#{window_width}"])
        .parse()
        .unwrap();
    width * 25 / 100
}

#[test]
fn resize_reasserts_width() {
    let mut h = Harness::new();
    h.start_daemon();
    toggle(&h);
    let (pane, window, width) = sidebars(&h).remove(0);
    assert_eq!(width, quarter(&h, &window));
    h.tmux(&["resize-pane", "-t", &pane, "-x", "70"]);
    eventually("a drag snaps back on its own", || {
        sidebars(&h)[0].2 == quarter(&h, &window)
    });
    h.tmux(&["resize-window", "-t", &window, "-x", "120"]);
    eventually("a quarter of the resized window", || {
        sidebars(&h)[0].2 == 30
    });
}

/// simul's own `window-layout-changed` hook, empty when unset.
fn layout_hook(h: &Harness) -> String {
    h.tmux(&["show-hooks", "-g", "window-layout-changed"])
        .lines()
        .filter(|l| l.contains("\"simul resized\""))
        .collect()
}

#[test]
fn internal_resized_reasserts_every_width() {
    let mut h = Harness::new();
    h.tmux(&[
        "new-session",
        "-d",
        "-x",
        "200",
        "-y",
        "50",
        "-s",
        "u",
        "sh",
    ]);
    h.start_daemon();
    toggle(&h);
    eventually("a sidebar in each session", || sidebars(&h).len() == 2);
    // Without the hook, a drag outside the control client's session is only noticed through
    // `internal resized`, as hooks a 0.11 daemon set still send during an update.
    h.tmux(&["set-hook", "-gu", "window-layout-changed[7463]"]);
    assert_eq!(layout_hook(&h), "");
    let side = sidebars(&h);
    for (pane, _, _) in &side {
        h.tmux(&["resize-pane", "-t", pane, "-x", "70"]);
    }
    let out = h.simul().args(["internal", "resized"]).output().unwrap();
    assert!(out.status.success());
    eventually("both widths restored", || {
        sidebars(&h).iter().all(|s| s.2 == quarter(&h, &s.1))
    });
}

#[test]
fn layout_hook_is_set_only_while_sidebars_are_shown() {
    let mut h = Harness::new();
    h.start_daemon();
    assert_eq!(layout_hook(&h), "");
    toggle(&h);
    // The hook names the daemon's control client, which may attach just after the toggle.
    eventually("the layout hook", || !layout_hook(&h).is_empty());
    assert!(
        !layout_hook(&h).contains("run-shell"),
        "a hook starts no process: {}",
        layout_hook(&h)
    );
    toggle(&h);
    assert_eq!(layout_hook(&h), "");
}

#[test]
fn a_zoomed_window_stays_zoomed() {
    let mut h = Harness::new();
    h.start_daemon();
    toggle(&h);
    let (pane, window, _) = sidebars(&h).remove(0);
    h.tmux(&["resize-pane", "-Z", "-t", &pane]);
    let zoomed = || {
        h.tmux(&[
            "display-message",
            "-p",
            "-t",
            &window,
            "#{window_zoomed_flag}",
        ])
    };
    assert_eq!(zoomed(), "1");
    // Long enough for the layout hook and a debounced width check.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(zoomed(), "1", "the daemon left the zoom alone");
    h.tmux(&["resize-pane", "-Z", "-t", &pane]);
    eventually("back to its share once unzoomed", || {
        sidebars(&h)[0].2 == quarter(&h, &window)
    });
}

#[test]
fn a_drag_in_another_session_snaps_back() {
    let mut h = Harness::new();
    // The daemon's control client attaches to one session; the hook covers the rest.
    h.tmux(&[
        "new-session",
        "-d",
        "-x",
        "200",
        "-y",
        "50",
        "-s",
        "u",
        "sh",
    ]);
    h.start_daemon();
    toggle(&h);
    eventually("a sidebar in each session", || sidebars(&h).len() == 2);
    for session in ["t", "u"] {
        let pane = sidebar_in(&h, session);
        let window = h.tmux(&["display-message", "-p", "-t", &pane, "#{window_id}"]);
        h.tmux(&["resize-pane", "-t", &pane, "-x", "70"]);
        eventually(&format!("{session}'s sidebar snaps back"), || {
            sidebars(&h)
                .iter()
                .any(|s| s.0 == pane && s.2 == quarter(&h, &window))
        });
    }
}

#[test]
fn sidebar_renders_agents() {
    let mut h = Harness::new();
    let agent = h.new_pane("sleep 600");
    h.start_daemon();
    h.hook_fixture(&agent, "Notification", "Notification-permission_prompt");
    toggle(&h);
    let side = sidebars(&h)
        .into_iter()
        .find(|s| s.1 != h.tmux(&["display-message", "-p", "-t", &agent, "#{window_id}"]))
        .unwrap();
    // Renaming after the sidebar opens checks that window renames reach it.
    h.tmux(&["rename-window", "-t", &agent, "agents"]);
    // The agent's place sits beside its symbol, with no line naming the agent.
    let row = format!("\n 1:agents\n   \u{2298} {}", place_of(&h, &agent));
    let mut screen = String::new();
    eventually("agent row rendered", || {
        screen = h.tmux(&["capture-pane", "-p", "-t", &side.0]);
        screen.contains(&row)
    });
    assert!(!screen.contains("claude"), "{screen}");
    assert!(screen.starts_with('t'), "session header first: {screen}");
    assert!(screen.contains("view: all"), "{screen}");
}

#[test]
fn toggle_after_daemon_restart_hides_existing_sidebars() {
    let mut h = Harness::new();
    h.start_daemon();
    toggle(&h);
    assert_eq!(sidebars(&h).len(), 1);
    h.stop_daemon();
    h.start_daemon();
    toggle(&h);
    eventually("sidebars removed", || sidebars(&h).is_empty());
}

#[test]
fn windows_in_every_session_get_sidebars() {
    let mut h = Harness::new();
    h.tmux(&["new-session", "-d", "-s", "u", "sh"]);
    h.start_daemon();
    toggle(&h);
    assert_eq!(sidebars(&h).len(), 2);
    for (session, want) in [("t:", 3), ("u:", 4)] {
        h.tmux(&["new-window", "-d", "-t", session, "sleep 600"]);
        eventually(&format!("sidebar in new window of {session}"), || {
            sidebars(&h).len() == want
        });
    }
}

#[test]
fn a_shown_sidebar_starts_no_tmux_snapshots_while_idle() {
    let mut h = Harness::new();
    let (cmd, calls) = h.simul_counting("tmux");
    h.start_daemon_with(cmd, &[]);
    toggle(&h);
    eventually("sidebar shown", || !sidebars(&h).is_empty());
    // Let the toggle's own reconciles finish.
    std::thread::sleep(Duration::from_secs(2));
    std::fs::write(&calls, "").unwrap();
    std::thread::sleep(Duration::from_secs(4));
    let log = std::fs::read_to_string(&calls).unwrap();
    let snapshots = log.lines().filter(|l| l.contains("list-panes")).count();
    assert_eq!(snapshots, 0, "tmux calls while idle:\n{log}");
}

#[test]
fn pane_rows_follow_the_configured_pane_line() {
    let mut h = Harness::with_config(
        "blocked_threshold_ms = 100\n[sidebar]\npane_line = \"<{command}>\"\n",
    );
    let dir = h.dir.path().to_str().unwrap().to_owned();
    let plain = h.tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        "t:",
        "-c",
        &dir,
        "sh",
    ]);
    h.tmux(&["rename-window", "-t", &plain, "plain"]);
    h.start_daemon();
    toggle(&h);
    let (pane, _, _) = sidebars(&h).remove(0);
    let row = || line_under(&h.tmux(&["capture-pane", "-p", "-t", &pane]), " 1:plain");
    // macOS's sh is bash, so ask tmux what the pane's command is called.
    let command = h.tmux(&[
        "display-message",
        "-p",
        "-t",
        &plain,
        "#{pane_current_command}",
    ]);
    let want = format!("<{}>", command.trim());
    let ok = poll(Duration::from_secs(10), || {
        row().as_deref() == Some(want.as_str())
    });
    assert!(ok, "want {want}, row {:?}", row());
}

#[test]
fn pane_rows_show_git_status_or_a_short_path() {
    // Edits from outside tmux show only at the fallback read, which this config makes quick.
    let mut h = Harness::with_config("blocked_threshold_ms = 100\n[panes]\ngit_refresh_secs = 1\n");
    let repo = h.dir.path().join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    // Without `-c`, tmux starts the pane in this test process's directory, not the session's.
    let dir = h.dir.path().to_str().unwrap().to_owned();
    let plain = h.tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        "t:",
        "-c",
        &dir,
        "sh",
    ]);
    h.tmux(&["rename-window", "-t", &plain, "plain"]);
    h.start_daemon();
    toggle(&h);
    let (pane, _, _) = sidebars(&h).remove(0);
    let row = || line_under(&h.tmux(&["capture-pane", "-p", "-t", &pane]), " 1:plain");
    let want = place_of(&h, &plain);
    eventually("directory listed", || row().as_ref() == Some(&want));
    h.tmux(&["send-keys", "-t", &plain, "cd repo/sub", "Enter"]);
    eventually("cd shown without a tmux event", || {
        row().is_some_and(|r| r.ends_with("/r/sub"))
    });
    git_repo(&repo, "trunk");
    // The status is re-read every `git_refresh_secs`.
    let slow = Duration::from_secs(10);
    assert!(
        poll(slow, || row().as_deref() == Some("trunk")),
        "{:?}",
        row()
    );
    std::fs::write(repo.join("new.txt"), "x").unwrap();
    assert!(
        poll(slow, || row().as_deref() == Some("trunk ?")),
        "{:?}",
        row()
    );
}

#[test]
fn a_command_ending_in_a_pane_rereads_its_git_status() {
    let mut h = Harness::new();
    let repo = h.dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_repo(&repo, "trunk");
    let dir = repo.to_str().unwrap().to_owned();
    let plain = h.tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        "t:",
        "-c",
        &dir,
        "sh",
    ]);
    h.tmux(&["rename-window", "-t", &plain, "plain"]);
    h.start_daemon();
    toggle(&h);
    let (pane, _, _) = sidebars(&h).remove(0);
    let row = || line_under(&h.tmux(&["capture-pane", "-p", "-t", &pane]), " 1:plain");
    eventually("status shown", || row().as_deref() == Some("trunk"));
    // Runs long enough for tmux to see it, then ends well before the 60 s fallback.
    h.tmux(&["send-keys", "-t", &plain, "touch new.txt; sleep 2", "Enter"]);
    assert!(
        // Unviewed, the row also marks the finished command.
        poll(Duration::from_secs(8), || row()
            .is_some_and(|r| r.contains("trunk ?"))),
        "{:?}",
        row()
    );
}

#[test]
fn hidden_sidebars_read_no_git_status_for_plain_panes() {
    let mut h =
        Harness::with_config("blocked_threshold_ms = 100\n[panes]\nhidden_check_secs = 1\n");
    let repo = h.dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_repo(&repo, "trunk");
    let (cmd, calls) = h.simul_counting("git");
    h.start_daemon_with(cmd, &[]);
    // After the first look, so the new pane is judged as new.
    h.wait_run(&h.first_pane(), None);
    let dir = repo.to_str().unwrap().to_owned();
    let plain = h.tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        "t:",
        "-c",
        &dir,
        "sh",
    ]);
    h.wait_run(&plain, None);
    h.tmux(&["send-keys", "-t", &plain, "sleep 2", "Enter"]);
    h.wait_run(&plain, Some("running"));
    h.wait_run(&plain, Some("finished"));
    let read = || {
        std::fs::read_to_string(&calls)
            .unwrap_or_default()
            .contains("status")
    };
    // A read would start just after the finish is marked.
    assert!(
        !poll(Duration::from_secs(2), read),
        "git while hidden:\n{}",
        std::fs::read_to_string(&calls).unwrap_or_default()
    );
}

#[test]
fn renumbered_windows_show_their_new_index() {
    let mut h = Harness::new();
    let dir = h.dir.path().to_str().unwrap().to_owned();
    h.tmux(&[
        "new-window",
        "-d",
        "-t",
        "t:5",
        "-n",
        "far",
        "-c",
        &dir,
        "sh",
    ]);
    h.start_daemon();
    toggle(&h);
    let (pane, _, _) = sidebars(&h).remove(0);
    let screen = || h.tmux(&["capture-pane", "-p", "-t", &pane]);
    eventually("window listed at 5", || screen().contains(" 5:far"));
    // Let the toggle's own reconciles finish.
    std::thread::sleep(Duration::from_secs(2));
    // Renumbering keeps the windows' order and sends no tmux notification.
    h.tmux(&["move-window", "-r", "-t", "t"]);
    eventually("window listed at 1", || screen().contains(" 1:far"));
}

#[test]
fn lists_windows_without_agents() {
    let mut h = Harness::new();
    let cwd = h.dir.path().to_str().unwrap().to_owned();
    h.tmux(&["new-session", "-d", "-c", &cwd, "-s", "u", "sh"]);
    h.tmux(&["rename-window", "-t", "u:0", "plain"]);
    h.start_daemon();
    toggle(&h);
    let (pane, _, _) = sidebars(&h).remove(0);
    let mut screen = String::new();
    eventually("agent-less session and window listed", || {
        screen = h.tmux(&["capture-pane", "-p", "-t", &pane]);
        screen.contains(&format!("\nu\n 0:plain\n     {}", place_of(&h, "u:0")))
    });
    assert!(
        screen.starts_with("t\n 0:"),
        "own session's window too: {screen}"
    );
}

#[test]
fn lone_sidebar_in_unattached_session_is_closed() {
    let mut h = Harness::new();
    let pane = h.new_pane("sleep 600");
    h.tmux(&["new-session", "-d", "-s", "u", "sh"]);
    h.start_daemon();
    toggle(&h);
    let window = h.tmux(&["display-message", "-p", "-t", &pane, "#{window_id}"]);
    h.tmux(&["kill-pane", "-t", &pane]);
    eventually("window closed", || !windows(&h).contains(&window));
}

#[test]
fn closing_sidebars_does_not_log_errors() {
    let mut h = Harness::new();
    h.new_pane("sleep 600");
    h.start_daemon();
    toggle(&h);
    let side = sidebars(&h);
    // The session header is drawn from the first status the subscription delivers.
    eventually("sidebars subscribed", || {
        side.iter()
            .all(|s| h.tmux(&["capture-pane", "-p", "-t", &s.0]).starts_with('t'))
    });
    toggle(&h);
    eventually("sidebars removed", || sidebars(&h).is_empty());
    // A status push after the sidebars are gone hits their closed sockets.
    h.hook_fixture(&h.first_pane(), "UserPromptSubmit", "UserPromptSubmit");
    std::thread::sleep(std::time::Duration::from_millis(500));
    let log = std::fs::read_to_string(h.simul_sock.with_extension("log")).unwrap();
    assert!(!log.contains("Broken pipe"), "{log}");
}

#[test]
fn each_sidebar_highlights_its_own_windows_agent() {
    let mut h = Harness::new();
    let agent = h.new_pane("sleep 600");
    h.tmux(&["rename-window", "-t", &agent, "agents"]);
    h.start_daemon();
    h.hook_fixture(&agent, "UserPromptSubmit", "UserPromptSubmit");
    toggle(&h);
    let agent_window = h.tmux(&["display-message", "-p", "-t", &agent, "#{window_id}"]);
    for (pane, window, _) in sidebars(&h) {
        let want = window == agent_window;
        eventually(&format!("sidebar {pane} highlight = {want}"), || {
            let screen = h.tmux(&["capture-pane", "-e", "-p", "-t", &pane]);
            style_of(&screen, "1:agents").is_some_and(|s| s.bold == want)
        });
    }
}

#[test]
fn focused_pane_is_bold_running_ones_normal_idle_ones_dim() {
    let mut h = Harness::new();
    let mine = h.new_pane("sleep 600");
    let other = h.new_pane("sleep 600");
    h.tmux(&["rename-window", "-t", &mine, "mine"]);
    h.tmux(&["rename-window", "-t", &other, "other"]);
    // An idle window with a second, inactive idle shell in `/`.
    let idle = h.new_pane("sh");
    h.tmux(&["rename-window", "-t", &idle, "idle"]);
    h.tmux(&["split-window", "-d", "-t", &idle, "-c", "/", "sh"]);
    h.start_daemon();
    h.hook_fixture(&mine, "UserPromptSubmit", "UserPromptSubmit");
    h.hook_fixture(&other, "UserPromptSubmit", "UserPromptSubmit");
    toggle(&h);
    let mine_window = h.tmux(&["display-message", "-p", "-t", &mine, "#{window_id}"]);
    let (pane, _, _) = sidebars(&h)
        .into_iter()
        .find(|s| s.1 == mine_window)
        .unwrap();
    let mut screen = String::new();
    eventually("focused row bold", || {
        screen = h.tmux(&["capture-pane", "-e", "-p", "-t", &pane]);
        style_of(&screen, "other").is_some()
            && header(&screen, "/").is_some()
            && style_of(&screen, "mine").is_some_and(|s| s.bold)
    });
    assert!(!screen.contains("\x1b[7m"), "no reverse video: {screen:?}");
    let label = style_of(&screen, "mine").unwrap();
    assert_eq!(label.fg, None, "focused window in default fg: {screen:?}");
    let row = screen
        .lines()
        .skip_while(|l| !l.contains("mine"))
        .nth(1)
        .unwrap();
    assert!(
        style_of(row, &place_of(&h, &mine)).is_some_and(|s| s.bold),
        "the agent under its window header is highlighted: {row:?}"
    );
    let band = "48;2;42;42;48";
    assert!(row.contains(band), "the agent row is banded: {row:?}");
    let window_header = screen.lines().find(|l| l.contains("mine")).unwrap();
    assert!(
        !window_header.contains(band),
        "its window header is not: {window_header:?}"
    );
    let symbol = style_of(row, "\u{25d0}").unwrap();
    assert!(
        symbol.fg.is_some() && !symbol.muted(),
        "the highlighted symbol keeps its state color: {row:?}"
    );
    let rest = style_of(&screen, "other").unwrap();
    assert!(
        !rest.bold && !rest.muted(),
        "a window with a working agent is not dimmed: {screen:?}"
    );
    let plain = header(&screen, &place_of(&h, "t:0")).unwrap();
    assert!(
        !plain.bold && plain.muted(),
        "a shell at its prompt is dimmed, even as its window's active pane: {screen:?}"
    );
    let shell_window = style_of(&screen, "0:").unwrap();
    assert!(
        !shell_window.bold && shell_window.muted(),
        "a window running nothing is dimmed: {screen:?}"
    );
    let quiet = style_of(&screen, "idle").unwrap();
    assert!(
        !quiet.bold && quiet.muted(),
        "an idle window is dimmed: {screen:?}"
    );
    let inactive = header(&screen, "/").unwrap();
    assert!(
        !inactive.bold && inactive.muted(),
        "an idle pane is dimmed: {screen:?}"
    );
}

/// The `@simul-collapsed` option of session `session`, empty when unset.
fn collapsed_option(h: &Harness, session: &str) -> String {
    h.tmux(&[
        "show-options",
        "-qv",
        "-t",
        &format!("={session}:"),
        "@simul-collapsed",
    ])
}

/// Clicks row `row` (0-based) of sidebar pane `pane`, sending the SGR mouse report a terminal
/// would.
fn click(h: &Harness, pane: &str, row: usize) {
    let report = format!("\x1b[<0;1;{y}M\x1b[<0;1;{y}m", y = row + 1);
    let hex: Vec<String> = report.bytes().map(|b| format!("{b:02x}")).collect();
    let mut args = vec!["send-keys", "-t", pane, "-H"];
    args.extend(hex.iter().map(String::as_str));
    h.tmux(&args);
}

/// The row of sidebar pane `pane` that reads `text`, once drawn.
fn row_of(h: &Harness, pane: &str, text: &str) -> usize {
    let mut row = None;
    eventually(&format!("{text:?} drawn in {pane}"), || {
        let screen = h.tmux(&["capture-pane", "-p", "-t", pane]);
        row = screen.lines().position(|l| l.trim_end() == text);
        row.is_some()
    });
    row.unwrap()
}

/// The sidebar in the first window of `session`.
fn sidebar_in(h: &Harness, session: &str) -> String {
    let window = h.tmux(&[
        "display-message",
        "-p",
        "-t",
        &format!("={session}:"),
        "#{window_id}",
    ]);
    sidebars(h)
        .into_iter()
        .find(|s| s.1 == window)
        .unwrap_or_else(|| panic!("no sidebar in {session}"))
        .0
}

#[test]
fn clicking_a_session_folds_it_in_every_sidebar_and_it_persists() {
    let mut h = Harness::new();
    h.tmux(&["new-session", "-d", "-s", "u", "sleep 600"]);
    h.start_daemon();
    toggle(&h);
    eventually("a sidebar in each session", || sidebars(&h).len() == 2);
    // u's only pane runs `sleep`, which the folded header counts as running.
    let folded = "u \u{25b8} \u{25b6}1";
    let shows = |h: &Harness, session: &str, line: &str| {
        let screen = h.tmux(&["capture-pane", "-p", "-t", &sidebar_in(h, session)]);
        screen.lines().any(|l| l.trim_end() == line)
    };
    eventually("u listed", || shows(&h, "t", "u"));
    let side = sidebar_in(&h, "u");
    click(&h, &side, row_of(&h, &side, "u"));
    if !poll(Duration::from_secs(5), || shows(&h, "t", folded)) {
        let screen = |s| h.tmux(&["capture-pane", "-p", "-t", &sidebar_in(&h, s)]);
        panic!(
            "u never folded in t's sidebar\n-- t --\n{}\n-- u --\n{}",
            screen("t"),
            screen("u")
        );
    }
    // Each sidebar draws the fold when its own status arrives, so u's may lag t's.
    eventually("u folded in u's own sidebar too", || shows(&h, "u", folded));
    assert_eq!(collapsed_option(&h, "u"), "1");
    assert_eq!(collapsed_option(&h, "t"), "");

    h.stop_daemon();
    h.start_daemon();
    toggle(&h);
    eventually("sidebars removed", || sidebars(&h).is_empty());
    toggle(&h);
    eventually("sidebars back", || sidebars(&h).len() == 2);
    eventually("still folded after a daemon restart", || {
        shows(&h, "t", folded)
    });
    let side = sidebar_in(&h, "u");
    click(&h, &side, row_of(&h, &side, folded));
    eventually("u unfolded", || shows(&h, "t", "u"));
    assert_eq!(collapsed_option(&h, "u"), "");
}

#[test]
fn the_sidebar_hands_focus_back_after_a_click() {
    let mut h = Harness::new();
    h.start_daemon();
    toggle(&h);
    eventually("a sidebar", || sidebars(&h).len() == 1);
    let side = sidebars(&h)[0].0.clone();
    let shell = h.first_pane();
    let active = |pane: &str| h.tmux(&["display-message", "-p", "-t", pane, "#{pane_active}"]);
    h.tmux(&["select-pane", "-t", &side]);
    assert_eq!(active(&side), "1");
    click(&h, &side, row_of(&h, &side, "t"));
    eventually("t folded", || collapsed_option(&h, "t") == "1");
    eventually("focus back on the shell", || active(&shell) == "1");
    assert_eq!(active(&side), "0");
}

#[test]
fn clicking_a_pane_row_jumps_to_that_pane() {
    let mut h = Harness::new();
    let far = h.new_pane("sleep 600");
    let near = h.tmux(&[
        "split-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        &far,
        "sleep 601",
    ]);
    h.tmux(&["rename-window", "-t", &far, "far"]);
    h.tmux(&["select-pane", "-t", &near]);
    h.tmux(&["select-window", "-t", "t:0"]);
    h.start_daemon();
    toggle(&h);
    eventually("a sidebar in each window", || sidebars(&h).len() == 2);
    let field = |pane: &str, format: &str| h.tmux(&["display-message", "-p", "-t", pane, format]);
    let side = sidebar_in(&h, "t");
    // Pane rows follow their window's row in tmux's order, which puts `far` first.
    let row = row_of(&h, &side, " 1:far") + 1;
    click(&h, &side, row);
    eventually("far's window current and far active", || {
        field(&far, "#{window_active}#{pane_active}") == "11"
    });
}

#[test]
fn focus_returns_to_an_earlier_pane_when_the_last_one_is_gone() {
    let mut h = Harness::new();
    h.start_daemon();
    toggle(&h);
    eventually("a sidebar", || sidebars(&h).len() == 1);
    let side = sidebars(&h)[0].0.clone();
    let shell = h.first_pane();
    let extra = h.tmux(&["split-window", "-d", "-P", "-F", "#{pane_id}", "-t", &shell]);
    h.tmux(&["select-pane", "-t", &extra]);
    h.tmux(&["select-pane", "-t", &side]);
    // tmux keeps a stack of earlier panes, so `select-pane -l` still has one to go back to.
    h.tmux(&["kill-pane", "-t", &extra]);
    let active = |pane: &str| h.tmux(&["display-message", "-p", "-t", pane, "#{pane_active}"]);
    assert_eq!(active(&side), "1");
    click(&h, &side, row_of(&h, &side, "t"));
    eventually("focus on the shell", || active(&shell) == "1");
}

#[test]
fn own_session_is_bold_gold_running_ones_gold_idle_ones_dim() {
    const GOLD: &str = "38;2;246;193;119";
    const DIM_GOLD: &str = "38;2;147;115;71";
    let mut h = Harness::new();
    let agent = h.new_pane("sleep 600");
    h.tmux(&["new-session", "-d", "-s", "u", "sleep 600"]);
    h.tmux(&["new-session", "-d", "-s", "v", "sh"]);
    h.start_daemon();
    h.hook_fixture(&agent, "UserPromptSubmit", "UserPromptSubmit");
    let other = h.tmux(&["display-message", "-p", "-t", "u:", "#{pane_id}"]);
    h.hook_fixture(&other, "UserPromptSubmit", "UserPromptSubmit");
    toggle(&h);
    let (pane, _, _) = sidebars(&h)
        .into_iter()
        .find(|s| s.1 == h.tmux(&["display-message", "-p", "-t", &agent, "#{window_id}"]))
        .unwrap();
    let mut screen = String::new();
    eventually("all sessions listed", || {
        screen = h.tmux(&["capture-pane", "-e", "-p", "-t", &pane]);
        header(&screen, "u").is_some() && header(&screen, "v").is_some()
    });
    let own = header(&screen, "t").unwrap();
    assert!(
        own.bold && own.fg.as_deref() == Some(GOLD),
        "the sidebar's own session bright gold and bold, like its window: {screen:?}"
    );
    let other = header(&screen, "u").unwrap();
    assert!(
        !other.bold && other.fg.as_deref() == Some(GOLD),
        "session u holds a working agent, so bright gold, not bold: {screen:?}"
    );
    let idle = header(&screen, "v").unwrap();
    assert!(
        !idle.bold && idle.fg.as_deref() == Some(DIM_GOLD),
        "detached idle session v dim gold, not bold: {screen:?}"
    );

    // Folded away, u's sidebar highlights u's header.
    let side = sidebar_in(&h, "u");
    click(&h, &side, row_of(&h, &side, "u"));
    let folded = "u \u{25b8}";
    eventually("u folded and highlighted", || {
        screen = h.tmux(&["capture-pane", "-e", "-p", "-t", &side]);
        style_of(&screen, folded).is_some()
    });
    let highlighted = style_of(&screen, folded).unwrap();
    assert!(
        highlighted.bold && highlighted.fg.as_deref() == Some(GOLD),
        "the own folded session bright gold and bold, like status-left: {screen:?}"
    );
    let rest = header(&screen, "t").unwrap();
    assert!(
        !rest.bold && rest.fg.as_deref() == Some(GOLD),
        "another session with a working agent bright gold, not bold: {screen:?}"
    );
    let idle = header(&screen, "v").unwrap();
    assert!(
        !idle.bold && idle.fg.as_deref() == Some(DIM_GOLD),
        "another idle session dim gold: {screen:?}"
    );
    assert!(!screen.contains("\x1b[7m"), "no reverse video: {screen:?}");
}

/// Text attributes of a run of cells in `capture-pane -e` output.
#[derive(Clone, Debug, Default)]
struct Sgr {
    bold: bool,
    /// The foreground SGR parameters, e.g. "31" or "38;5;8"; `None` is the default.
    fg: Option<String>,
}

impl Sgr {
    fn muted(&self) -> bool {
        matches!(self.fg.as_deref(), Some("90" | "38;5;8"))
    }

    fn apply(&mut self, params: &str) {
        let mut it = params.split(';');
        while let Some(p) = it.next() {
            match p {
                "" | "0" => *self = Sgr::default(),
                "1" => self.bold = true,
                "22" => self.bold = false,
                "39" => self.fg = None,
                "38" => {
                    let fg: Vec<&str> = match it.next() {
                        Some("5") => vec!["38", "5", it.next().unwrap_or_default()],
                        Some("2") => ["38", "2"].into_iter().chain(it.by_ref().take(3)).collect(),
                        _ => continue,
                    };
                    self.fg = Some(fg.join(";"));
                }
                _ if matches!(p.parse::<u8>(), Ok(30..=37 | 90..=97)) => {
                    self.fg = Some(p.to_owned());
                }
                _ => {}
            }
        }
    }
}

/// Each line's runs of visible text with the attributes they are drawn in.
fn runs(line: &str) -> Vec<(String, Sgr)> {
    let mut out = Vec::new();
    let mut sgr = Sgr::default();
    let mut rest = line;
    while let Some(start) = rest.find("\x1b[") {
        out.push((rest[..start].to_owned(), sgr.clone()));
        let after = &rest[start + 2..];
        let Some(end) = after.find('m') else { break };
        sgr.apply(&after[..end]);
        rest = &after[end + 1..];
    }
    out.push((rest.to_owned(), sgr));
    out
}

/// Attributes of the first run of text containing `needle`.
fn style_of(screen: &str, needle: &str) -> Option<Sgr> {
    screen
        .lines()
        .flat_map(runs)
        .find_map(|(text, sgr)| text.contains(needle).then_some(sgr))
}

/// Attributes of the line whose text is just `session` (or another word), if present.
fn header(screen: &str, session: &str) -> Option<Sgr> {
    screen.lines().find_map(|line| {
        let runs = runs(line);
        let visible: String = runs.iter().map(|r| r.0.as_str()).collect();
        if visible.trim() != session {
            return None;
        }
        runs.into_iter()
            .find_map(|(text, sgr)| (!text.trim().is_empty()).then_some(sgr))
    })
}

#[test]
fn layout_hooks_see_the_sidebar_tag() {
    let mut h = Harness::new();
    // A user hook that hides pane borders when only one non-sidebar pane is left.
    h.tmux(&[
        "set-hook",
        "-g",
        "window-layout-changed",
        "if -F \"#{==:#{P:#{?#{@simul-sidebar},,x}},x}\" \"setw pane-border-status off\" \"setw pane-border-status top\"",
    ]);
    h.start_daemon();
    toggle(&h);
    assert_eq!(sidebars(&h).len(), 1);
    eventually("borders off with one real pane", || {
        h.tmux(&["show-options", "-wv", "-t", "t:0", "pane-border-status"]) == "off"
    });
}

fn status_format(h: &Harness) -> String {
    h.tmux(&["show-options", "-gv", "status-format[0]"])
}

#[test]
fn toggle_cuts_first_status_line_to_status_right() {
    let mut h = Harness::new();
    h.tmux(&["set-option", "-g", "status-format[0]", "#S custom"]);
    h.tmux(&["set-option", "-g", "status-left", "LEFT"]);
    h.tmux(&["set-option", "-g", "status-right", "RIGHT"]);
    h.tmux(&["rename-window", "-t", "t", "WINDOW"]);
    let second = h.tmux(&["show-options", "-gv", "status-format[1]"]);
    h.start_daemon();
    toggle(&h);
    let shown = h.tmux(&["display-message", "-p", "-t", "t", "#{E:status-format[0]}"]);
    assert!(shown.contains("RIGHT"), "{shown}");
    assert!(
        !shown.contains("LEFT") && !shown.contains("WINDOW"),
        "{shown}"
    );
    assert_eq!(h.tmux(&["show-options", "-gv", "status-format[1]"]), second);
    toggle(&h);
    assert_eq!(status_format(&h), "#S custom");
    assert_eq!(h.tmux(&["show-options", "-gq", "@simul-status-format"]), "");
}

#[test]
fn status_line_restored_after_daemon_restart() {
    let mut h = Harness::new();
    h.tmux(&["set-option", "-g", "status-format[0]", "#S custom"]);
    h.start_daemon();
    toggle(&h);
    assert!(!status_format(&h).contains("#S"), "{}", status_format(&h));
    h.stop_daemon();
    h.start_daemon();
    toggle(&h);
    assert_eq!(status_format(&h), "#S custom");
}

#[test]
fn hide_status_false_leaves_status_line() {
    let mut h = Harness::with_config("[sidebar]\nhide_status = false\n");
    h.tmux(&["set-option", "-g", "status-format[0]", "#S custom"]);
    h.start_daemon();
    toggle(&h);
    assert_eq!(sidebars(&h).len(), 1);
    assert_eq!(status_format(&h), "#S custom");
}

#[test]
fn status_line_restored_when_a_new_daemon_finds_no_sidebar() {
    // The daemon was killed while the sidebar was shown, and its sidebars were closed by hand.
    let mut h = Harness::new();
    h.tmux(&["set-option", "-g", "status-format[0]", "#S custom"]);
    h.start_daemon();
    toggle(&h);
    h.stop_daemon();
    for (pane, ..) in sidebars(&h) {
        h.tmux(&["kill-pane", "-t", &pane]);
    }
    assert!(!status_format(&h).contains("#S"), "{}", status_format(&h));
    h.start_daemon();
    // The daemon restores the line, then clears the saved copy, in two tmux commands.
    eventually("status line restored and the saved copy cleared", || {
        status_format(&h) == "#S custom"
            && h.tmux(&["show-options", "-gq", "@simul-status-format"])
                .is_empty()
    });
}

/// Subscribes once every sidebar runs and statuses from their start have stopped: no status
/// for 2.5s, which holds at least two of the reconciles that run every second while sidebars
/// are shown. The reader keeps that timeout.
fn subscribe_when_quiet(
    h: &Harness,
) -> std::io::Lines<std::io::BufReader<std::os::unix::net::UnixStream>> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    eventually("sidebar running", || {
        sidebars(h).iter().all(|s| {
            h.tmux(&[
                "display-message",
                "-p",
                "-t",
                &s.0,
                "#{pane_current_command}",
            ]) == "simul"
        })
    });
    let mut stream = UnixStream::connect(&h.simul_sock).unwrap();
    stream.write_all(b"{\"type\":\"subscribe\"}\n").unwrap();
    stream.set_read_timeout(Some(QUIET)).unwrap();
    let mut lines = BufReader::new(stream).lines();
    let start = std::time::Instant::now();
    loop {
        match lines.next() {
            Some(Ok(line)) => assert!(
                start.elapsed() < Duration::from_secs(15),
                "statuses never stopped coming; the last: {line}"
            ),
            Some(Err(e)) => {
                assert_timed_out(&e);
                return lines;
            }
            None => panic!("the daemon closed the subscription"),
        }
    }
}

const QUIET: Duration = Duration::from_millis(2500);

fn assert_timed_out(e: &std::io::Error) {
    assert!(
        matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "{e}"
    );
}

#[test]
fn an_unchanged_status_is_not_sent_again() {
    let mut h = Harness::new();
    h.start_daemon();
    toggle(&h);
    // A status resent unchanged would never leave a quiet gap.
    subscribe_when_quiet(&h);
}

#[test]
fn tool_hooks_send_no_status_until_the_turn_ends() {
    let mut h = Harness::new();
    let agent = h.new_pane("sleep 600");
    h.start_daemon();
    h.hook_fixture(&agent, "UserPromptSubmit", "UserPromptSubmit");
    // The first tool hook brings the effort, which sidebars draw; later ones repeat it.
    h.hook_fixture(&agent, "PreToolUse", "PreToolUse");
    h.hook_fixture(&agent, "PostToolUse", "PostToolUse");
    h.wait_state(&agent, Some("working"));
    toggle(&h);
    let mut lines = subscribe_when_quiet(&h);
    // They change only the hook time and the pending tool, which no sidebar draws.
    h.hook_fixture(&agent, "PreToolUse", "PreToolUse");
    h.hook_fixture(&agent, "PostToolUse", "PostToolUse");
    match lines.next() {
        Some(Ok(line)) => panic!("a tool hook sent a status: {line}"),
        Some(Err(e)) => assert_timed_out(&e),
        None => panic!("the daemon closed the subscription"),
    }
    h.hook_fixture(&agent, "Stop", "Stop");
    match lines.next() {
        Some(Ok(line)) => assert!(line.contains(r#""state":"done""#), "{line}"),
        Some(Err(e)) => panic!("no status after Stop: {e}"),
        None => panic!("the daemon closed the subscription"),
    }
}

/// Session restore tools such as tmux-resurrect bring back pane titles but not pane options,
/// so the title is how a restored sidebar is recognized.
const SIDEBAR_TITLE: &str = "simul-sidebar";

/// What tmux-resurrect leaves where a sidebar was: a plain shell pane at the left of `window`,
/// titled like a sidebar but without the `@simul-sidebar` tag. Returns its pane id.
fn restored_slot(h: &Harness, window: &str) -> String {
    // The full-height split on the left is the window's `{left}` pane, so one tmux invocation
    // can title it and no reconcile sees it untitled; a title change wakes no reconcile.
    let left = format!("{window}.{{left}}");
    let pane = h.tmux(&[
        "split-window",
        "-hbfd",
        // At the sidebar's width, as the restored layout leaves it, so no resize follows.
        "-l",
        "25%",
        "-t",
        window,
        "-P",
        "-F",
        "#{pane_id}",
        "sh",
        ";",
        "select-pane",
        "-t",
        &left,
        "-T",
        SIDEBAR_TITLE,
    ]);
    assert_eq!(pane_field(h, &pane, "#{pane_title}"), SIDEBAR_TITLE);
    pane
}

fn pane_field(h: &Harness, pane: &str, format: &str) -> String {
    h.tmux(&["display-message", "-p", "-t", pane, format])
}

fn adopted(h: &Harness, pane: &str) -> bool {
    pane_field(h, pane, "#{@simul-sidebar} #{pane_current_command}") == "1 simul"
}

#[test]
fn sidebars_carry_the_restore_title() {
    let mut h = Harness::new();
    h.new_pane("sleep 600");
    h.start_daemon();
    toggle(&h);
    let found = sidebars(&h);
    assert_eq!(found.len(), 2);
    for (pane, ..) in found {
        assert_eq!(pane_field(&h, &pane, "#{pane_title}"), SIDEBAR_TITLE);
    }
}

#[test]
fn a_restored_sidebar_becomes_a_sidebar_again() {
    let mut h = Harness::new();
    h.tmux(&["set-option", "-g", "status-format[0]", "#S custom"]);
    let slot = restored_slot(&h, "t:");
    h.start_daemon();
    eventually("restored slot adopted", || adopted(&h, &slot));
    assert_eq!(sidebars(&h).len(), 1, "no second sidebar");
    assert_eq!(pane_field(&h, "t:", "#{window_panes}"), "2");
    // Adoption tags the pane a few tmux commands before it cuts the status line.
    eventually("status line cut down", || !status_format(&h).contains("#S"));
    // The sidebar counts as on, so a toggle hides it rather than adding more.
    toggle(&h);
    eventually("sidebars removed", || sidebars(&h).is_empty());
    assert_eq!(status_format(&h), "#S custom");
}

/// Waits for a status from the daemon that lists `pane` as a plain pane: proof that a
/// reconcile saw it and left it one.
fn wait_listed_plain(h: &Harness, pane: &str) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(&h.simul_sock).unwrap();
    stream.write_all(b"{\"type\":\"subscribe\"}\n").unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let needle = format!("\"id\":\"{pane}\"");
    for line in BufReader::new(stream).lines() {
        let line = line.unwrap_or_else(|e| panic!("no status listed {pane}: {e}"));
        if line.contains(&needle) {
            return;
        }
    }
    panic!("the daemon closed the subscription before listing {pane}");
}

/// A new window named `name` in session `t` whose only pane is a restored slot, created and
/// titled in one tmux invocation, so no reconcile sees it untitled. Returns the pane id.
fn lone_restored_slot(h: &Harness, name: &str) -> String {
    let dir = h.dir.path().to_string_lossy().into_owned();
    let target = format!("t:{name}");
    h.tmux(&[
        "new-window",
        "-d",
        "-t",
        "t:",
        "-n",
        name,
        "-c",
        &dir,
        "sh",
        ";",
        "select-pane",
        "-t",
        &target,
        "-T",
        SIDEBAR_TITLE,
    ]);
    pane_field(h, &target, "#{pane_id}")
}

#[test]
fn a_sidebar_restored_while_the_daemon_runs_turns_the_sidebar_on_everywhere() {
    let mut h = Harness::new();
    h.start_daemon();
    // Past the first reconcile, which would see every window as new.
    wait_listed_plain(&h, &h.first_pane());
    let pane = h.new_pane("sleep 600");
    let window = pane_field(&h, &pane, "#{window_id}");
    let slot = restored_slot(&h, &window);
    eventually("restored slot adopted", || adopted(&h, &slot));
    assert_eq!(pane_field(&h, &window, "#{window_panes}"), "2");
    // The sidebar is on now, so the window that had none gets one, and each window has one.
    eventually("one sidebar in every window", || {
        let found = sidebars(&h);
        let with: HashSet<String> = found.iter().map(|(_, w, _)| w.clone()).collect();
        found.len() == with.len() && with == windows(&h)
    });
}

#[test]
fn a_lone_restored_slot_waits_for_a_second_pane() {
    let mut h = Harness::new();
    h.start_daemon();
    let slot = lone_restored_slot(&h, "restored");
    // A restore creates the slot first and its window's other panes after; adopting it alone
    // would close it as a lone sidebar, and the window with it.
    wait_listed_plain(&h, &slot);
    assert_eq!(pane_field(&h, &slot, "#{@simul-sidebar}"), "");
    h.tmux(&["split-window", "-hd", "-t", &slot, "sleep 600"]);
    eventually("restored slot adopted", || adopted(&h, &slot));
}

#[test]
fn a_restore_while_the_sidebar_is_on_leaves_one_sidebar_per_window() {
    let mut h = Harness::new();
    h.start_daemon();
    toggle(&h);
    let slot = lone_restored_slot(&h, "restored");
    let window = pane_field(&h, &slot, "#{window_id}");
    wait_listed_plain(&h, &slot);
    assert_eq!(
        pane_field(&h, &window, "#{window_panes}"),
        "1",
        "no fresh sidebar"
    );
    h.tmux(&["split-window", "-hd", "-t", &slot, "sleep 600"]);
    eventually("restored slot adopted", || adopted(&h, &slot));
    assert_eq!(pane_field(&h, &window, "#{window_panes}"), "2");
}

#[test]
fn a_titled_pane_beside_a_sidebar_stays_a_pane() {
    let mut h = Harness::new();
    h.start_daemon();
    toggle(&h);
    h.stop_daemon();
    let pane = h.tmux(&[
        "split-window",
        "-hd",
        "-t",
        "t:",
        "-P",
        "-F",
        "#{pane_id}",
        "sh",
    ]);
    h.tmux(&["select-pane", "-t", &pane, "-T", SIDEBAR_TITLE]);
    h.start_daemon();
    wait_listed_plain(&h, &pane);
    assert_eq!(pane_field(&h, &pane, "#{@simul-sidebar}"), "");
    assert_eq!(sidebars(&h).len(), 1);
}

#[test]
fn an_adopted_sidebar_hands_focus_to_its_neighbor() {
    let mut h = Harness::new();
    let slot = restored_slot(&h, "t:");
    h.tmux(&["select-pane", "-t", &slot]);
    h.start_daemon();
    eventually("restored slot adopted", || adopted(&h, &slot));
    eventually("focus left the sidebar", || {
        pane_field(&h, &slot, "#{pane_active}") == "0"
    });
}

#[test]
fn layout_hooks_see_an_adopted_sidebar() {
    let mut h = Harness::new();
    // The user hook from layout_hooks_see_the_sidebar_tag: borders off with one real pane.
    h.tmux(&[
        "set-hook",
        "-g",
        "window-layout-changed",
        "if -F \"#{==:#{P:#{?#{@simul-sidebar},,x}},x}\" \"setw pane-border-status off\" \"setw pane-border-status top\"",
    ]);
    let slot = restored_slot(&h, "t:");
    // The split ran the hook while the slot was a plain pane.
    assert_eq!(
        h.tmux(&["show-options", "-wv", "-t", "t:0", "pane-border-status"]),
        "top"
    );
    h.start_daemon();
    eventually("restored slot adopted", || adopted(&h, &slot));
    eventually("borders off with one real pane", || {
        h.tmux(&["show-options", "-wv", "-t", "t:0", "pane-border-status"]) == "off"
    });
}
