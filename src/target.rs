//! Resolving the targets `wait`, `send`, and `read` take: a pane id (`%12`) or
//! `session:window`, where the window is an index or a name.

use anyhow::{Result, bail};

use crate::protocol::{PaneRecord, Status, WindowInfo};

const FORMS: &str = "use a pane id (%12) or session:window (work:2 or work:api)";

/// The pane id `spec` names in `status`.
pub fn resolve(status: &Status, spec: &str) -> Result<String> {
    if spec.starts_with('%') {
        if pane_exists(status, spec) {
            return Ok(spec.to_owned());
        }
        bail!("no pane {spec} in this tmux server");
    }
    let Some((session, window)) = spec.split_once(':') else {
        bail!("unknown target {spec:?}: {FORMS}");
    };
    if session.is_empty() || window.is_empty() {
        bail!("unknown target {spec:?}: {FORMS}");
    }
    let w = find_window(status, session, window, spec)?;
    let agents: Vec<&PaneRecord> = status
        .panes
        .iter()
        .filter(|r| r.window_id.as_deref() == Some(w.id.as_str()))
        .collect();
    match agents.as_slice() {
        [one] => Ok(one.pane.clone()),
        [] => match w.panes.as_slice() {
            [one] => Ok(one.id.clone()),
            panes => bail!(
                "{spec} has no agent and {} panes ({}); name a pane id",
                panes.len(),
                join(panes.iter().map(|p| p.id.as_str()))
            ),
        },
        many => bail!(
            "{spec} has {} agents ({}); name a pane id",
            many.len(),
            join(many.iter().map(|r| r.pane.as_str()))
        ),
    }
}

/// Whether `pane` is still a pane of this tmux server, tracked or not.
pub fn pane_exists(status: &Status, pane: &str) -> bool {
    status.panes.iter().any(|r| r.pane == pane)
        || status
            .windows
            .iter()
            .flat_map(|w| &w.panes)
            .any(|p| p.id == pane)
}

fn find_window<'a>(
    status: &'a Status,
    session: &str,
    window: &str,
    spec: &str,
) -> Result<&'a WindowInfo> {
    let in_session = || status.windows.iter().filter(|w| w.session == session);
    let by_index: Vec<&WindowInfo> = match window.parse::<u32>() {
        Ok(index) => in_session().filter(|w| w.index == index).collect(),
        Err(_) => Vec::new(),
    };
    let found = if by_index.is_empty() {
        in_session().filter(|w| w.name == window).collect()
    } else {
        by_index
    };
    match found.as_slice() {
        [one] => Ok(one),
        [] => bail!("no window {spec} in this tmux server"),
        many => bail!(
            "{} windows are named {spec} ({}); use the window index",
            many.len(),
            join(many.iter().map(|w| format!("{session}:{}", w.index)))
        ),
    }
}

fn join<S: AsRef<str>>(items: impl Iterator<Item = S>) -> String {
    items
        .map(|s| s.as_ref().to_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::tests::{rec, status};
    use crate::protocol::{PaneSummary, State};

    fn pane(id: &str) -> PaneSummary {
        PaneSummary {
            id: id.into(),
            command: "zsh".into(),
            active: false,
            cwd: String::new(),
            git: None,
            run: None,
        }
    }

    fn window(id: &str, index: u32, name: &str, panes: &[&str]) -> WindowInfo {
        WindowInfo {
            id: id.into(),
            session: "me".into(),
            index,
            name: name.into(),
            panes: panes.iter().map(|p| pane(p)).collect(),
            sidebar: None,
            shown: true,
        }
    }

    /// Window 2 `api` holds agent %12 and shell %13; window 3 `logs` holds only %20;
    /// window 4 `two` holds agents %30 and %31; windows 5 and 6 are both `dup`.
    fn fixture() -> Status {
        let agent = |pane: &str, window_id: &str, index: u32| {
            let mut r = rec(pane, State::Idle, 0);
            r.window_id = Some(window_id.into());
            r.window = Some(index);
            r
        };
        let mut s = status(
            0,
            vec![
                agent("%12", "@2", 2),
                agent("%30", "@4", 4),
                agent("%31", "@4", 4),
            ],
        );
        s.windows = vec![
            window("@2", 2, "api", &["%12", "%13"]),
            window("@3", 3, "logs", &["%20"]),
            window("@4", 4, "two", &["%30", "%31"]),
            window("@5", 5, "dup", &["%50", "%51"]),
            window("@6", 6, "dup", &["%60"]),
            window("@7", 7, "2024", &["%70"]),
        ];
        s
    }

    fn err(spec: &str) -> String {
        resolve(&fixture(), spec).unwrap_err().to_string()
    }

    #[test]
    fn pane_ids_must_exist() {
        let s = fixture();
        assert_eq!(resolve(&s, "%12").unwrap(), "%12");
        assert_eq!(resolve(&s, "%13").unwrap(), "%13");
        assert_eq!(err("%99"), "no pane %99 in this tmux server");
    }

    #[test]
    fn windows_by_index_or_name_pick_their_agent() {
        let s = fixture();
        assert_eq!(resolve(&s, "me:2").unwrap(), "%12");
        assert_eq!(resolve(&s, "me:api").unwrap(), "%12");
        // No agent, one pane: that pane.
        assert_eq!(resolve(&s, "me:logs").unwrap(), "%20");
        // An all-digit name no index matches is still a name.
        assert_eq!(resolve(&s, "me:2024").unwrap(), "%70");
    }

    #[test]
    fn ambiguous_or_unknown_targets_name_the_choices() {
        assert_eq!(
            err("me:two"),
            "me:two has 2 agents (%30, %31); name a pane id"
        );
        assert_eq!(
            err("me:5"),
            "me:5 has no agent and 2 panes (%50, %51); name a pane id"
        );
        assert_eq!(
            err("me:dup"),
            "2 windows are named me:dup (me:5, me:6); use the window index"
        );
        assert_eq!(err("me:9"), "no window me:9 in this tmux server");
        assert_eq!(err("other:2"), "no window other:2 in this tmux server");
        assert!(err("api").starts_with("unknown target \"api\": use a pane id"));
        assert!(err(":2").starts_with("unknown target"));
    }
}
