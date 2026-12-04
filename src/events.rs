//! State-change events derived from the daemon's `Status` snapshots, for `simul watch`.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::protocol::{Agent, PaneRecord, State, Status};
use crate::text::fmt_rfc3339;

/// Bumped when a field of `Event` changes meaning or goes away; new fields don't bump it.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A pane tracked when the watch started.
    Snapshot,
    /// A pane changed state, or started being tracked.
    Change,
    /// A pane stopped being tracked: its agent exited or the pane closed.
    Removed,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Event {
    pub schema_version: u32,
    pub ts: String,
    pub event: Kind,
    pub pane: String,
    pub session: Option<String>,
    /// `index:name`, such as `2:api`.
    pub window: Option<String>,
    /// Always `null` until workspaces exist.
    pub workspace: Option<String>,
    pub agent: Agent,
    /// `null` for `removed`.
    pub state: Option<State>,
    pub prev_state: Option<State>,
    /// When the pane entered `state`.
    pub since: String,
}

impl Event {
    /// One line for people: `<ts> <pane> <session:window> <agent> <prev> -> <state>`.
    pub fn human(&self) -> String {
        let name = |s: Option<State>| s.map_or("-", State::name);
        let place = match (&self.session, &self.window) {
            (Some(s), Some(w)) => format!("{s}:{w}"),
            _ => "-".into(),
        };
        format!(
            "{} {} {place} {} {} -> {}",
            self.ts,
            self.pane,
            self.agent.name(),
            name(self.prev_state),
            name(self.state)
        )
    }
}

/// `index:name` of a record's window, or the index alone when the name is unknown.
pub fn window_label(rec: &PaneRecord) -> Option<String> {
    let index = rec.window?;
    Some(match &rec.window_name {
        Some(name) => format!("{index}:{name}"),
        None => index.to_string(),
    })
}

/// Remembers the last snapshot and turns the next one into events.
#[derive(Default)]
pub struct Tracker {
    known: BTreeMap<String, PaneRecord>,
    started: bool,
}

impl Tracker {
    pub fn update(&mut self, status: &Status) -> Vec<Event> {
        let ts = fmt_rfc3339(status.now_ms);
        let mut out = Vec::new();
        let mut seen = BTreeMap::new();
        for rec in &status.panes {
            let prev = self.known.get(&rec.pane);
            let kind = match prev {
                _ if !self.started => Some(Kind::Snapshot),
                None => Some(Kind::Change),
                // A changed `since_ms` with the same state means the pane left and came
                // back between two snapshots this client saw.
                Some(p) if p.state != rec.state || p.since_ms != rec.since_ms => Some(Kind::Change),
                Some(_) => None,
            };
            if let Some(kind) = kind {
                out.push(event(
                    &ts,
                    kind,
                    rec,
                    Some(rec.state),
                    prev.map(|p| p.state),
                    rec.since_ms,
                ));
            }
            seen.insert(rec.pane.clone(), rec.clone());
        }
        for (pane, rec) in &self.known {
            if !seen.contains_key(pane) {
                out.push(event(
                    &ts,
                    Kind::Removed,
                    rec,
                    None,
                    Some(rec.state),
                    status.now_ms,
                ));
            }
        }
        self.known = seen;
        self.started = true;
        out
    }
}

fn event(
    ts: &str,
    kind: Kind,
    rec: &PaneRecord,
    state: Option<State>,
    prev_state: Option<State>,
    since_ms: u64,
) -> Event {
    Event {
        schema_version: SCHEMA_VERSION,
        ts: ts.to_owned(),
        event: kind,
        pane: rec.pane.clone(),
        session: rec.session.clone(),
        window: window_label(rec),
        workspace: None,
        agent: rec.agent,
        state,
        prev_state,
        since: fmt_rfc3339(since_ms),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn rec(pane: &str, state: State, since_ms: u64) -> PaneRecord {
        PaneRecord {
            pane: pane.into(),
            agent: Agent::Claude,
            state,
            since_ms,
            last_event_ms: since_ms,
            session_id: None,
            cwd: None,
            branch: None,
            pending_tool: None,
            error: None,
            model: None,
            effort: None,
            transcript: None,
            session: Some("me".into()),
            window: Some(2),
            window_id: Some("@2".into()),
            window_name: Some("api".into()),
            active: true,
        }
    }

    pub fn status(now_ms: u64, panes: Vec<PaneRecord>) -> Status {
        Status {
            now_ms,
            sidebar: false,
            panes,
            windows: Vec::new(),
            collapsed: Vec::new(),
            rows: Default::default(),
        }
    }

    fn summary(events: &[Event]) -> Vec<(Kind, &str, Option<State>, Option<State>)> {
        events
            .iter()
            .map(|e| (e.event, e.pane.as_str(), e.prev_state, e.state))
            .collect()
    }

    #[test]
    fn snapshot_then_changes_then_removal() {
        let mut t = Tracker::default();
        let first = t.update(&status(1000, vec![rec("%1", State::Idle, 500)]));
        assert_eq!(
            summary(&first),
            [(Kind::Snapshot, "%1", None, Some(State::Idle))]
        );
        // Nothing drawn changed for this pane: no event.
        assert!(
            t.update(&status(2000, vec![rec("%1", State::Idle, 500)]))
                .is_empty()
        );
        let next = t.update(&status(
            3000,
            vec![
                rec("%1", State::Working, 3000),
                rec("%2", State::Idle, 3000),
            ],
        ));
        assert_eq!(
            summary(&next),
            [
                (Kind::Change, "%1", Some(State::Idle), Some(State::Working)),
                (Kind::Change, "%2", None, Some(State::Idle)),
            ]
        );
        let gone = t.update(&status(4000, vec![rec("%2", State::Idle, 3000)]));
        assert_eq!(
            summary(&gone),
            [(Kind::Removed, "%1", Some(State::Working), None)]
        );
        assert_eq!(gone[0].since, "1970-01-01T00:00:04.000Z");
    }

    #[test]
    fn same_state_with_new_since_is_a_change() {
        let mut t = Tracker::default();
        t.update(&status(1000, vec![rec("%1", State::Done, 500)]));
        let ev = t.update(&status(2000, vec![rec("%1", State::Done, 1500)]));
        assert_eq!(
            summary(&ev),
            [(Kind::Change, "%1", Some(State::Done), Some(State::Done))]
        );
    }

    #[test]
    fn json_shape_matches_the_documented_schema() {
        let mut t = Tracker::default();
        t.update(&status(0, vec![rec("%12", State::Working, 0)]));
        let ev = t.update(&status(1000, vec![rec("%12", State::Blocked, 1000)]));
        let json = serde_json::to_string(&ev[0]).unwrap();
        assert_eq!(
            json,
            r#"{"schema_version":1,"ts":"1970-01-01T00:00:01.000Z","event":"change","pane":"%12","session":"me","window":"2:api","workspace":null,"agent":"claude","state":"blocked","prev_state":"working","since":"1970-01-01T00:00:01.000Z"}"#
        );
        assert_eq!(
            ev[0].human(),
            "1970-01-01T00:00:01.000Z %12 me:2:api claude working -> blocked"
        );
    }
}
