use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::{EXIT_GONE, EXIT_TIMEOUT, Exit};
use crate::client::Subscription;
use crate::paths;
use crate::protocol::{State, Status};
use crate::target;

/// The states `--state` accepts; `unknown` is the daemon's placeholder, not a goal.
const STATES: [State; 6] = [
    State::Working,
    State::Blocked,
    State::Asking,
    State::Done,
    State::Failed,
    State::Idle,
];

/// How long a pane id the daemon doesn't list yet may take to appear, for a pane created
/// just before `wait` ran.
const APPEAR_GRACE: Duration = Duration::from_secs(3);

pub fn parse_states(list: &str) -> Result<Vec<State>> {
    list.split(',')
        .map(str::trim)
        .map(|name| {
            STATES.into_iter().find(|s| s.name() == name).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown state {name:?}: use working, blocked, asking, done, failed, or idle"
                )
            })
        })
        .collect()
}

/// Blocks until `spec`'s agent is in one of `states`, then prints that state.
pub fn run(
    spec: &str,
    states: &str,
    timeout: Option<&str>,
    tmux_socket: Option<&Path>,
) -> Result<()> {
    let states = parse_states(states)?;
    let limit = timeout.map(crate::text::parse_duration).transpose()?;
    let deadline = limit.map(|d| Instant::now() + d);
    let mut sub = Subscription::open(&paths::client_socket(tmux_socket)?)?;
    let reached = until(&mut sub, spec, &states, deadline, |pane, last| {
        let names: Vec<&str> = states.iter().map(|s| s.name()).collect();
        format!(
            "timed out after {} waiting for {pane} to reach {} (last state: {})",
            timeout.unwrap_or("?"),
            names.join(" or "),
            last.map_or("not tracked yet", State::name)
        )
    })?;
    println!("{}", reached.name());
    Ok(())
}

/// Reads statuses until `spec`'s agent is in one of `states`. Fails with `EXIT_TIMEOUT` at
/// `deadline` (message from `timed_out`) and with `EXIT_GONE` if the pane closes or its
/// agent exits.
pub fn until(
    sub: &mut Subscription,
    spec: &str,
    states: &[State],
    deadline: Option<Instant>,
    timed_out: impl Fn(&str, Option<State>) -> String,
) -> Result<State> {
    let started = Instant::now();
    let timeout = |pane: &str, last| Exit {
        code: EXIT_TIMEOUT,
        message: timed_out(pane, last),
    };
    // A pane id the daemon doesn't list yet gets `APPEAR_GRACE` to show up.
    let mut not_found = None;
    let (pane, mut status) = loop {
        let until = match not_found {
            Some(_) => earliest(deadline, started + APPEAR_GRACE),
            None => deadline,
        };
        let Some(status) = sub.next(until)? else {
            match not_found {
                Some(e) if !deadline.is_some_and(|d| Instant::now() >= d) => return Err(e),
                _ => return Err(timeout(spec, None).into()),
            }
        };
        match target::resolve(&status, spec) {
            Ok(pane) => break (pane, status),
            Err(e) if spec.starts_with('%') && started.elapsed() < APPEAR_GRACE => {
                not_found = Some(e);
            }
            Err(e) => return Err(e),
        }
    };
    let mut last: Option<State> = None;
    loop {
        match status.panes.iter().find(|r| r.pane == pane) {
            Some(rec) if states.contains(&rec.state) => return Ok(rec.state),
            Some(rec) => last = Some(rec.state),
            None => gone_check(&status, &pane, last)?,
        }
        status = match sub.next(deadline)? {
            Some(s) => s,
            None => return Err(timeout(&pane, last).into()),
        };
        if sub.take_reconnected() {
            // A daemon that crashed saved no states, so the new one may list the agent only
            // after its next hook: a missing record is "not tracked yet", not "exited".
            last = None;
        }
    }
}

/// Fails if `pane` closed, or if its agent was tracked (`last` is set) and stopped being.
fn gone_check(status: &Status, pane: &str, last: Option<State>) -> Result<()> {
    let last_name = last.map_or("never tracked", State::name);
    if !target::pane_exists(status, pane) {
        return Err(Exit {
            code: EXIT_GONE,
            message: format!("pane {pane} closed (last state: {last_name})"),
        }
        .into());
    }
    if last.is_some() {
        return Err(Exit {
            code: EXIT_GONE,
            message: format!("the agent in {pane} exited (last state: {last_name})"),
        }
        .into());
    }
    Ok(())
}

fn earliest(a: Option<Instant>, b: Instant) -> Option<Instant> {
    Some(a.map_or(b, |a| a.min(b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_restart_is_not_an_agent_exit() {
        use crate::events::tests::{rec, status};
        use crate::protocol::{PaneSummary, WindowInfo};
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        fn line(s: &Status) -> String {
            format!("{}\n", serde_json::to_string(s).unwrap())
        }
        fn with_window(mut s: Status) -> Status {
            s.windows = vec![WindowInfo {
                id: "@2".into(),
                session: "me".into(),
                index: 2,
                name: "api".into(),
                panes: vec![PaneSummary {
                    id: "%12".into(),
                    command: "claude".into(),
                    active: true,
                    cwd: String::new(),
                    git: None,
                    run: None,
                }],
                sidebar: None,
                shown: true,
            }];
            s
        }
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let accept = || {
                let (stream, _) = listener.accept().unwrap();
                let mut req = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut req)
                    .unwrap();
                stream
            };
            let mut old = accept();
            let working = with_window(status(1, vec![rec("%12", State::Working, 1)]));
            old.write_all(line(&working).as_bytes()).unwrap();
            drop(old);
            // The new daemon has not placed the agent yet, then a hook arrives.
            let mut new = accept();
            new.write_all(line(&with_window(status(2, vec![]))).as_bytes())
                .unwrap();
            let done = with_window(status(3, vec![rec("%12", State::Done, 3)]));
            new.write_all(line(&done).as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        let mut sub = Subscription::open(&sock).unwrap();
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let reached = until(&mut sub, "%12", &[State::Done], deadline, |_, _| "t".into());
        assert_eq!(reached.unwrap(), State::Done);
        server.join().unwrap();
    }

    #[test]
    fn parses_state_lists() {
        assert_eq!(
            parse_states("done,idle, failed").unwrap(),
            [State::Done, State::Idle, State::Failed]
        );
        let err = parse_states("done,unknown").unwrap_err().to_string();
        assert!(
            err.contains("\"unknown\"") && err.contains("working, blocked"),
            "{err}"
        );
        assert!(parse_states("").is_err());
    }
}
