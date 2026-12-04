use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::{EXIT_GONE, EXIT_TIMEOUT, Exit};
use crate::client::Subscription;
use crate::paths::{self, env_var};
use crate::protocol::{PaneRecord, State, Status};
use crate::target;
use crate::tmux::Tmux;

/// For panes that are not tracked agents (`--force`).
const DEFAULT_SUBMIT_DELAY: Duration = Duration::from_millis(300);

pub struct Options {
    pub force: bool,
    pub no_confirm: bool,
    pub confirm_timeout: Duration,
}

/// The prompt from the argument, or from `file` (`-` for stdin), without trailing blanks.
pub fn prompt_text(text: Option<String>, file: Option<&Path>) -> Result<String> {
    let raw = match (text, file) {
        (Some(text), None) => text,
        (None, Some(path)) if path == Path::new("-") => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("failed to read the prompt from stdin")?;
            buf
        }
        (None, Some(path)) => std::fs::read_to_string(path)
            .with_context(|| format!("failed to read the prompt from {}", path.display()))?,
        _ => bail!("give the prompt as an argument or with --file PATH (- for stdin)"),
    };
    let trimmed = raw.trim_end();
    if trimmed.is_empty() {
        bail!("nothing to send: the prompt is empty");
    }
    Ok(trimmed.to_owned())
}

/// Types `text` into `spec`'s pane as one paste, presses Enter, and waits until the agent
/// takes the prompt.
pub fn run(
    spec: &str,
    text: Option<String>,
    file: Option<PathBuf>,
    opts: &Options,
    tmux_socket: Option<&Path>,
) -> Result<()> {
    let text = prompt_text(text, file.as_deref())?;
    // Subscribed before pasting, so the agent's reaction can't slip past.
    let mut sub = Subscription::open(&paths::client_socket(tmux_socket)?)?;
    let status = sub
        .next(Some(Instant::now() + Duration::from_secs(5)))?
        .context("no status from the simul daemon within 5s")?;
    let pane = target::resolve(&status, spec)?;
    let before = status.panes.iter().find(|r| r.pane == pane).cloned();
    check_allowed(
        &status,
        &pane,
        before.as_ref(),
        opts.force,
        env_var("TMUX_PANE"),
    )?;

    let tmux = Tmux::new(paths::client_tmux_socket(tmux_socket)?);
    let buffer = format!("simul-send-{}", std::process::id());
    tmux.run_stdin(&["load-buffer", "-b", &buffer, "-"], text.as_bytes())?;
    // -p wraps the text in bracketed-paste markers when the agent asked for them, so a
    // multi-line prompt arrives as one message instead of one submit per line.
    tmux.run(&["paste-buffer", "-p", "-d", "-b", &buffer, "-t", &pane])?;
    std::thread::sleep(
        before
            .as_ref()
            .map_or(DEFAULT_SUBMIT_DELAY, |r| r.agent.submit_delay()),
    );
    tmux.run(&["send-keys", "-t", &pane, "Enter"])?;

    match before {
        Some(rec) if !opts.no_confirm && rec.state != State::Working => {
            confirm(&mut sub, &rec, opts.confirm_timeout)
        }
        _ => Ok(()),
    }
}

/// The caller's pane, if it is on the tmux server `send` types into; pane ids repeat across
/// servers.
pub fn own_pane(
    flag: Option<&Path>,
    callers_server: Option<PathBuf>,
    tmux_pane: Option<String>,
) -> Option<String> {
    match flag {
        None => tmux_pane,
        Some(flag) if callers_server.as_deref() == Some(flag) => tmux_pane,
        Some(_) => None,
    }
}

/// Refuses panes where typed text could do harm: the caller's own pane, panes that aren't
/// agents (a shell would run the text), and agents waiting on a permission prompt or a
/// question, where keys pick answers. `force` allows all but the first.
pub fn check_allowed(
    status: &Status,
    pane: &str,
    rec: Option<&PaneRecord>,
    force: bool,
    own_pane: Option<String>,
) -> Result<()> {
    if own_pane.as_deref() == Some(pane) {
        bail!("refusing to send to {pane}: it is the pane this command runs in");
    }
    if force {
        return Ok(());
    }
    match rec {
        None => {
            let command = status
                .windows
                .iter()
                .flat_map(|w| &w.panes)
                .find(|p| p.id == pane)
                .map_or("unknown", |p| p.command.as_str());
            bail!(
                "{pane} is not a tracked agent (it runs {command}); pass --force to type into it anyway"
            );
        }
        Some(r) if matches!(r.state, State::Blocked | State::Asking) => bail!(
            "{pane} is waiting on a prompt (state {}); answer it first, or pass --force",
            r.state.name()
        ),
        Some(_) => Ok(()),
    }
}

/// Waits for the agent to enter a new state that a prompt causes: a submitted prompt makes it
/// `working`, though a fast turn may already be `done` when the next status arrives.
fn confirm(sub: &mut Subscription, before: &PaneRecord, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let pane = before.pane.as_str();
    let mut last = before.state;
    loop {
        let Some(status) = sub.next(Some(deadline))? else {
            return Err(Exit {
                code: EXIT_TIMEOUT,
                message: format!(
                    "sent to {pane}, but it did not start working within {timeout:?} (state {}); the prompt may still be in its input box",
                    last.name()
                ),
            }
            .into());
        };
        match status.panes.iter().find(|r| r.pane == pane) {
            Some(r) if accepted(before, r) => return Ok(()),
            Some(r) => last = r.state,
            None => {
                return Err(Exit {
                    code: EXIT_GONE,
                    message: format!(
                        "sent to {pane}, but its agent exited or the pane closed (last state: {})",
                        last.name()
                    ),
                }
                .into());
            }
        }
    }
}

/// `idle` comes from viewing a `done` pane, and `unknown` from a daemon that restarted;
/// neither shows the prompt landed.
fn accepted(before: &PaneRecord, now: &PaneRecord) -> bool {
    now.since_ms != before.since_ms && !matches!(now.state, State::Idle | State::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::tests::{rec, status};
    use crate::protocol::{PaneSummary, WindowInfo};

    fn shell_window() -> WindowInfo {
        WindowInfo {
            id: "@1".into(),
            session: "me".into(),
            index: 1,
            name: "sh".into(),
            panes: vec![PaneSummary {
                id: "%3".into(),
                command: "zsh".into(),
                active: true,
                cwd: String::new(),
                git: None,
                run: None,
            }],
            sidebar: None,
            shown: true,
        }
    }

    #[test]
    fn refuses_shells_prompts_and_its_own_pane() {
        let mut s = status(0, vec![rec("%12", State::Idle, 0)]);
        s.windows = vec![shell_window()];
        let idle = rec("%12", State::Idle, 0);
        let blocked = rec("%12", State::Blocked, 0);
        let asking = rec("%12", State::Asking, 0);
        assert!(check_allowed(&s, "%12", Some(&idle), false, None).is_ok());

        let err = check_allowed(&s, "%3", None, false, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not a tracked agent (it runs zsh)") && err.contains("--force"),
            "{err}"
        );
        assert!(check_allowed(&s, "%3", None, true, None).is_ok());

        for r in [&blocked, &asking] {
            let err = check_allowed(&s, "%12", Some(r), false, None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("waiting on a prompt"), "{err}");
            assert!(check_allowed(&s, "%12", Some(r), true, None).is_ok());
        }

        let err = check_allowed(&s, "%12", Some(&idle), true, Some("%12".into()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("the pane this command runs in"), "{err}");
    }

    #[test]
    fn own_pane_counts_only_on_the_callers_server() {
        let here = Some(PathBuf::from("/tmp/tmux-501/default"));
        let pane = Some("%3".to_owned());
        assert_eq!(own_pane(None, here.clone(), pane.clone()), pane);
        assert_eq!(
            own_pane(
                Some(Path::new("/tmp/tmux-501/default")),
                here.clone(),
                pane.clone()
            ),
            pane
        );
        assert_eq!(
            own_pane(Some(Path::new("/tmp/other")), here, pane.clone()),
            None
        );
        assert_eq!(own_pane(Some(Path::new("/tmp/other")), None, pane), None);
    }

    #[test]
    fn acceptance_needs_a_new_state_other_than_idle() {
        let before = rec("%12", State::Done, 100);
        assert!(!accepted(&before, &rec("%12", State::Done, 100)));
        // Viewing a done pane turns it idle; that is not the prompt landing.
        assert!(!accepted(&before, &rec("%12", State::Idle, 200)));
        assert!(accepted(&before, &rec("%12", State::Working, 200)));
        // A restarted daemon recovers panes as unknown; the prompt may not have landed.
        assert!(!accepted(&before, &rec("%12", State::Unknown, 200)));
        // A turn fast enough to finish between two statuses.
        assert!(accepted(&before, &rec("%12", State::Done, 200)));
    }

    #[test]
    fn prompt_text_trims_and_rejects_empty() {
        assert_eq!(prompt_text(Some("hi\n\n".into()), None).unwrap(), "hi");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.md");
        std::fs::write(&path, "line one\nline two\n").unwrap();
        assert_eq!(
            prompt_text(None, Some(&path)).unwrap(),
            "line one\nline two"
        );
        let err = prompt_text(Some(" \n".into()), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty"), "{err}");
        let missing = dir.path().join("missing.md");
        let err = format!("{:#}", prompt_text(None, Some(&missing)).unwrap_err());
        assert!(err.contains("missing.md"), "{err}");
    }
}
