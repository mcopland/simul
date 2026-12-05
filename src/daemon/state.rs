use std::collections::BTreeMap;

use crate::claude_sessions::{Live, LiveStatus};
use crate::hook::{AgentEvent, Parsed, Screen};
use crate::kiro_sessions;
use crate::protocol::{Agent, PaneRecord, State};
use crate::tmux::{PaneInfo, Snapshot};

/// A pane's published record plus bookkeeping that never leaves the daemon.
#[derive(Debug)]
struct Tracked {
    rec: PaneRecord,
    /// Consecutive scrapes suggesting a busy pane has settled (idle, or no prompt left).
    idle_scrapes: u8,
    /// Time and status last read from the agent's own live session files, while it has them.
    live: Option<(u64, LiveStatus)>,
}

impl Tracked {
    fn new(pane: &str, agent: Agent, state: State, now: u64) -> Tracked {
        Tracked {
            rec: PaneRecord::new(pane, agent, state, now),
            idle_scrapes: 0,
            live: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    pub pane: String,
    pub agent: Agent,
    pub from: Option<State>,
    pub to: State,
}

/// How much later than Claude's own clock a hook can reach the daemon (shim start plus socket).
const HOOK_LAG_MS: u64 = 1000;

/// Consecutive idle scrapes required before demoting a busy pane, to ride out spinner redraws.
const IDLE_SCRAPES_TO_DEMOTE: u8 = 2;

#[derive(Debug, Default)]
pub struct Store {
    panes: BTreeMap<String, Tracked>,
}

impl Store {
    pub fn records(&self) -> Vec<PaneRecord> {
        self.panes.values().map(|t| t.rec.clone()).collect()
    }

    pub fn get(&self, pane: &str) -> Option<&PaneRecord> {
        self.panes.get(pane).map(|t| &t.rec)
    }

    pub fn apply(
        &mut self,
        pane: &str,
        agent: Agent,
        parsed: &Parsed,
        now: u64,
        viewed: bool,
    ) -> Option<Transition> {
        if parsed.event == AgentEvent::SessionEnd {
            self.panes.remove(pane);
            return None;
        }
        let created = !self.panes.contains_key(pane);
        let t = self
            .panes
            .entry(pane.to_owned())
            .or_insert_with(|| Tracked::new(pane, agent, State::Unknown, now));
        let rec = &mut t.rec;
        rec.agent = agent;
        // A hook that changes nothing (e.g. a subagent's) must not outrank the live status.
        if parsed.event != AgentEvent::NoChange {
            rec.last_event_ms = now;
            t.idle_scrapes = 0;
        }
        if parsed.meta.session_id.is_some() {
            rec.session_id.clone_from(&parsed.meta.session_id);
        }
        if parsed.meta.cwd.is_some() {
            rec.cwd.clone_from(&parsed.meta.cwd);
        }
        for (field, new) in [
            (&mut rec.model, &parsed.meta.model),
            (&mut rec.effort, &parsed.meta.effort),
            (&mut rec.transcript, &parsed.meta.transcript),
        ] {
            if new.is_some() {
                field.clone_from(new);
            }
        }
        let next = match &parsed.event {
            AgentEvent::SessionStart => Some(State::Idle),
            AgentEvent::PromptSubmit => Some(State::Working),
            AgentEvent::PreTool { tool } => {
                rec.pending_tool.clone_from(tool);
                Some(State::Working)
            }
            AgentEvent::PostTool { .. } => {
                rec.pending_tool = None;
                Some(State::Working)
            }
            AgentEvent::PermissionPrompt => Some(State::Blocked),
            AgentEvent::IdlePrompt => {
                (!matches!(rec.state, State::Done | State::Failed | State::Asking))
                    .then_some(State::Idle)
            }
            // The session log can report a question or an error before the turn's Stop arrives.
            AgentEvent::Stop => {
                rec.pending_tool = None;
                (!matches!(rec.state, State::Asking | State::Failed)).then_some(if viewed {
                    State::Idle
                } else {
                    State::Done
                })
            }
            // Stays failed even while viewed, so the error is still showing when you look.
            AgentEvent::StopFailure { error } => {
                rec.pending_tool = None;
                rec.error.clone_from(error);
                Some(State::Failed)
            }
            AgentEvent::Unrecognized => Some(State::Unknown),
            AgentEvent::NoChange | AgentEvent::SessionEnd => None,
        };
        let from = (!created).then_some(rec.state);
        set_state(t, next?, now, from)
    }

    pub fn reconcile(&mut self, snap: &Snapshot, now: u64) -> Vec<Transition> {
        let live: BTreeMap<&str, &PaneInfo> =
            snap.panes.iter().map(|p| (p.id.as_str(), p)).collect();
        self.panes.retain(|id, _| live.contains_key(id.as_str()));
        let mut out = Vec::new();
        for t in self.panes.values_mut() {
            if let Some(info) = live.get(t.rec.pane.as_str()) {
                place(&mut t.rec, info);
            }
            if t.rec.state == State::Done && snap.viewed.contains(&t.rec.pane) {
                let from = Some(t.rec.state);
                out.extend(set_state(t, State::Idle, now, from));
            }
        }
        out
    }

    /// Inserts records a stopped daemon saved, for panes that still run the same agent, and
    /// returns their ids. Hooks missed while no daemon ran are caught by the live session
    /// files and screen checks, which compare against each record's `last_event_ms`.
    pub fn restore(&mut self, saved: Vec<PaneRecord>, snap: &Snapshot) -> Vec<String> {
        let mut restored = Vec::new();
        for rec in saved {
            // A hook the new daemon handled already is newer than the save.
            if self.panes.contains_key(&rec.pane) {
                continue;
            }
            let Some(info) = snap
                .panes
                .iter()
                .find(|p| p.id == rec.pane && !p.is_sidebar)
            else {
                continue;
            };
            if Agent::for_process(&info.current_command) != Some(rec.agent) {
                continue;
            }
            let mut rec = rec;
            place(&mut rec, info);
            restored.push(info.id.clone());
            let t = Tracked {
                rec,
                idle_scrapes: 0,
                live: None,
            };
            self.panes.insert(info.id.clone(), t);
        }
        restored
    }

    /// Inserts agent panes found in the snapshot that no hook has reported yet.
    pub fn recover(&mut self, snap: &Snapshot, now: u64) -> Vec<String> {
        let mut added = Vec::new();
        for info in snap.panes.iter().filter(|p| !p.is_sidebar) {
            if self.panes.contains_key(&info.id) {
                continue;
            }
            let Some(agent) = Agent::for_process(&info.current_command) else {
                continue;
            };
            let mut t = Tracked::new(&info.id, agent, State::Unknown, now);
            t.rec.cwd = Some(info.path.clone());
            place(&mut t.rec, info);
            self.panes.insert(info.id.clone(), t);
            added.push(info.id.clone());
        }
        added
    }

    /// Applies each pane's live session status when it changed since the last call and is newer
    /// than the pane's last hook.
    pub fn apply_live(&mut self, live: &[Live], now: u64) -> Vec<Transition> {
        let mut out = Vec::new();
        for t in self.panes.values_mut() {
            let rec = &mut t.rec;
            let Some(l) = live
                .iter()
                .filter(|l| l.pane == rec.pane && rec.session.as_deref() == Some(&l.session))
                .max_by_key(|l| l.updated_ms)
            else {
                t.live = None;
                continue;
            };
            // Status counts too: Kiro's question can land a read after the turn_end it follows.
            let seen = (l.updated_ms, l.status);
            if t.live.replace(seen) == Some(seen) || l.updated_ms + HOOK_LAG_MS < rec.last_event_ms
            {
                continue;
            }
            let next = match l.status {
                LiveStatus::Busy => State::Working,
                LiveStatus::Waiting => State::Blocked,
                LiveStatus::Asking => State::Asking,
                LiveStatus::Failed => State::Failed,
                // Only the Stop hooks can tell a finished or failed turn from an interrupted one,
                // and a question stays until the next prompt.
                LiveStatus::Idle
                    if matches!(rec.state, State::Done | State::Failed | State::Asking) =>
                {
                    continue;
                }
                LiveStatus::Idle => State::Idle,
            };
            let from = Some(rec.state);
            out.extend(set_state(t, next, now, from));
        }
        out
    }

    /// Whether some pane runs `agent`.
    pub fn tracks(&self, agent: Agent) -> bool {
        self.panes.values().any(|t| t.rec.agent == agent)
    }

    /// Every tracked pane's working directory, where one is known.
    pub fn cwds(&self) -> impl Iterator<Item = &str> {
        self.panes.values().filter_map(|t| t.rec.cwd.as_deref())
    }

    /// Placed Kiro panes whose hooks reported a session id, to look up in Kiro's session files.
    pub fn kiro_panes(&self) -> Vec<kiro_sessions::Pane> {
        self.panes
            .values()
            .map(|t| &t.rec)
            .filter(|r| r.agent == Agent::Kiro)
            .filter_map(|r| {
                Some(kiro_sessions::Pane {
                    pane: r.pane.clone(),
                    session: r.session.clone()?,
                    session_id: r.session_id.clone()?,
                })
            })
            .collect()
    }

    /// Panes whose state should be checked against the screen: busy or unknown, with no recent hook
    /// and no live session file.
    pub fn needs_scrape(&self, now: u64, threshold_ms: u64) -> Vec<(String, Agent)> {
        self.panes
            .values()
            .filter(|t| t.live.is_none())
            .map(|t| &t.rec)
            .filter(|r| match r.state {
                State::Working | State::Blocked => {
                    now.saturating_sub(r.last_event_ms) >= threshold_ms
                }
                State::Unknown => true,
                State::Asking | State::Done | State::Failed | State::Idle => false,
            })
            .map(|r| (r.pane.clone(), r.agent))
            .collect()
    }

    pub fn apply_screen(&mut self, pane: &str, screen: Screen, now: u64) -> Option<Transition> {
        let t = self.panes.get_mut(pane)?;
        if !matches!(screen, Screen::Idle | Screen::NoPrompt) {
            t.idle_scrapes = 0;
        }
        let next = match (t.rec.state, screen) {
            (_, Screen::Unknown)
            | (State::Asking | State::Done | State::Failed | State::Idle, _) => None,
            (_, Screen::Blocked) => Some(State::Blocked),
            (_, Screen::Working) => Some(State::Working),
            (State::Unknown, Screen::Idle) => Some(State::Idle),
            (State::Working | State::Blocked, Screen::Idle) => {
                t.idle_scrapes += 1;
                (t.idle_scrapes >= IDLE_SCRAPES_TO_DEMOTE).then_some(State::Idle)
            }
            // The prompt was answered or dismissed; the turn's next hook says what happened.
            (State::Blocked, Screen::NoPrompt) => {
                t.idle_scrapes += 1;
                (t.idle_scrapes >= IDLE_SCRAPES_TO_DEMOTE).then_some(State::Working)
            }
            (State::Working | State::Unknown, Screen::NoPrompt) => None,
        };
        let from = Some(t.rec.state);
        set_state(t, next?, now, from)
    }

    pub fn locate(&mut self, info: &PaneInfo) {
        if let Some(t) = self.panes.get_mut(&info.id) {
            place(&mut t.rec, info);
        }
    }

    /// Records the model and effort a pane last ran with; `None` keeps the previous value.
    pub fn set_model(&mut self, pane: &str, model: Option<String>, effort: Option<String>) -> bool {
        let Some(rec) = self.panes.get_mut(pane).map(|t| &mut t.rec) else {
            return false;
        };
        let mut changed = false;
        for (field, new) in [(&mut rec.model, model), (&mut rec.effort, effort)] {
            if new.is_some() && *field != new {
                *field = new;
                changed = true;
            }
        }
        changed
    }

    pub fn set_branch(&mut self, cwd: &str, branch: Option<String>) -> bool {
        let mut changed = false;
        for rec in self.panes.values_mut().map(|t| &mut t.rec) {
            if rec.cwd.as_deref() == Some(cwd) && rec.branch != branch {
                rec.branch.clone_from(&branch);
                changed = true;
            }
        }
        changed
    }
}

/// Copies where the pane lives in tmux onto its record.
fn place(rec: &mut PaneRecord, info: &PaneInfo) {
    rec.session = Some(info.session.clone());
    rec.window = Some(info.window);
    rec.window_id = Some(info.window_id.clone());
    rec.window_name = Some(info.window_name.clone());
    rec.active = info.active;
}

fn set_state(t: &mut Tracked, next: State, now: u64, from: Option<State>) -> Option<Transition> {
    let rec = &mut t.rec;
    if next != State::Failed {
        rec.error = None;
    }
    if from == Some(next) {
        return None;
    }
    rec.state = next;
    rec.since_ms = now;
    t.idle_scrapes = 0;
    Some(Transition {
        pane: rec.pane.clone(),
        agent: rec.agent,
        from,
        to: next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_sessions::{Live, LiveStatus};
    use std::collections::HashSet;

    use crate::hook::Meta;
    use crate::protocol::Envelope;

    fn ev(event: AgentEvent) -> Parsed {
        Parsed {
            event,
            meta: Meta::default(),
        }
    }

    fn state(store: &Store, pane: &str) -> Option<State> {
        store.get(pane).map(|r| r.state)
    }

    #[test]
    fn cwds_lists_known_directories() {
        let mut s = Store::default();
        let mut start = ev(AgentEvent::SessionStart);
        start.meta.cwd = Some("/w".into());
        s.apply("%1", Agent::Claude, &start, 1, false);
        s.apply("%2", Agent::Claude, &ev(AgentEvent::SessionStart), 1, false);
        assert_eq!(s.cwds().collect::<Vec<_>>(), ["/w"]);
    }

    #[test]
    fn tracks_says_which_agents_have_a_pane() {
        let mut s = Store::default();
        assert!(!s.tracks(Agent::Claude));
        s.apply("%1", Agent::Kiro, &ev(AgentEvent::SessionStart), 1, false);
        assert!(s.tracks(Agent::Kiro));
        assert!(!s.tracks(Agent::Claude));
        s.apply("%2", Agent::Claude, &ev(AgentEvent::SessionStart), 1, false);
        assert!(s.tracks(Agent::Claude));
        s.apply("%2", Agent::Claude, &ev(AgentEvent::SessionEnd), 2, false);
        assert!(!s.tracks(Agent::Claude), "its pane ended");
    }

    #[test]
    fn hook_events_follow_the_table() {
        let cases = [
            (AgentEvent::SessionStart, State::Idle),
            (AgentEvent::PromptSubmit, State::Working),
            (AgentEvent::PreTool { tool: None }, State::Working),
            (AgentEvent::PermissionPrompt, State::Blocked),
            (AgentEvent::PostTool { tool: None }, State::Working),
            (AgentEvent::Stop, State::Done),
            (AgentEvent::StopFailure { error: None }, State::Failed),
            (AgentEvent::Unrecognized, State::Unknown),
        ];
        for (event, want) in cases {
            let mut s = Store::default();
            s.apply("%1", Agent::Claude, &ev(AgentEvent::PromptSubmit), 1, false);
            s.apply("%1", Agent::Claude, &ev(event.clone()), 2, false);
            assert_eq!(state(&s, "%1"), Some(want), "{event:?}");
        }
    }

    #[test]
    fn transition_reports_change_only() {
        let mut s = Store::default();
        let t = s.apply("%1", Agent::Claude, &ev(AgentEvent::PromptSubmit), 5, false);
        assert_eq!(
            t,
            Some(Transition {
                pane: "%1".into(),
                agent: Agent::Claude,
                from: None,
                to: State::Working
            })
        );
        assert_eq!(
            s.apply(
                "%1",
                Agent::Claude,
                &ev(AgentEvent::PostTool { tool: None }),
                9,
                false
            ),
            None
        );
        let rec = s.get("%1").unwrap();
        assert_eq!(rec.since_ms, 5);
        assert_eq!(rec.last_event_ms, 9);
    }

    #[test]
    fn session_end_removes_pane() {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(AgentEvent::SessionStart), 1, false);
        assert_eq!(
            s.apply("%1", Agent::Claude, &ev(AgentEvent::SessionEnd), 2, false),
            None
        );
        assert!(s.get("%1").is_none());
    }

    #[test]
    fn stop_while_viewed_goes_idle() {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(AgentEvent::PromptSubmit), 1, true);
        s.apply("%1", Agent::Claude, &ev(AgentEvent::Stop), 2, true);
        assert_eq!(state(&s, "%1"), Some(State::Idle));
    }

    fn failure(error: &str) -> Parsed {
        ev(AgentEvent::StopFailure {
            error: Some(error.into()),
        })
    }

    #[test]
    fn failed_stays_while_viewed() {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(AgentEvent::PromptSubmit), 1, true);
        s.apply("%1", Agent::Claude, &failure("rate_limit"), 2, true);
        assert_eq!(state(&s, "%1"), Some(State::Failed));
        let snap = Snapshot {
            panes: vec![pane("%1", "claude")],
            viewed: HashSet::from(["%1".to_string()]),
            ..Snapshot::default()
        };
        assert!(s.reconcile(&snap, 3).is_empty());
        assert_eq!(state(&s, "%1"), Some(State::Failed));
    }

    #[test]
    fn failed_is_sticky_until_next_prompt() {
        let mut s = placed(AgentEvent::PromptSubmit, 1);
        s.apply("%1", Agent::Claude, &failure("rate_limit"), 2, false);
        assert_eq!(s.get("%1").unwrap().error.as_deref(), Some("rate_limit"));
        s.apply("%1", Agent::Claude, &ev(AgentEvent::IdlePrompt), 3, false);
        assert!(s.apply_live(&[live(LiveStatus::Idle, 4)], 5).is_empty());
        assert_eq!(s.apply_screen("%1", Screen::Idle, 6), None);
        assert!(s.needs_scrape(100_000, 1500).is_empty());
        assert_eq!(state(&s, "%1"), Some(State::Failed));
        s.apply("%1", Agent::Claude, &ev(AgentEvent::PromptSubmit), 7, false);
        let rec = s.get("%1").unwrap();
        assert_eq!(rec.state, State::Working);
        assert_eq!(rec.error, None);
    }

    #[test]
    fn subagent_tool_use_after_stop_keeps_done() {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(AgentEvent::PromptSubmit), 1, false);
        s.apply("%1", Agent::Claude, &ev(AgentEvent::Stop), 2, false);
        let sub = serde_json::json!({"tool_name": "Read", "agent_id": "a1"});
        let parsed = Agent::Claude.parse("PreToolUse", &sub);
        assert_eq!(s.apply("%1", Agent::Claude, &parsed, 3, false), None);
        assert_eq!(state(&s, "%1"), Some(State::Done));
    }

    #[test]
    fn pending_tool_tracks_pre_and_post() {
        let mut s = Store::default();
        let pre = ev(AgentEvent::PreTool {
            tool: Some("Write".into()),
        });
        s.apply("%1", Agent::Claude, &pre, 1, false);
        assert_eq!(s.get("%1").unwrap().pending_tool.as_deref(), Some("Write"));
        s.apply(
            "%1",
            Agent::Claude,
            &ev(AgentEvent::PostTool { tool: None }),
            2,
            false,
        );
        assert_eq!(s.get("%1").unwrap().pending_tool, None);
    }

    #[test]
    fn idle_prompt_clears_busy_but_not_done() {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(AgentEvent::PromptSubmit), 1, false);
        s.apply("%1", Agent::Claude, &ev(AgentEvent::IdlePrompt), 2, false);
        assert_eq!(state(&s, "%1"), Some(State::Idle));
        s.apply("%1", Agent::Claude, &ev(AgentEvent::Stop), 3, false);
        s.apply("%1", Agent::Claude, &ev(AgentEvent::IdlePrompt), 4, false);
        assert_eq!(state(&s, "%1"), Some(State::Done));
    }

    #[test]
    fn meta_is_recorded() {
        let mut s = Store::default();
        let p = Parsed {
            event: AgentEvent::SessionStart,
            meta: Meta {
                session_id: Some("abc".into()),
                cwd: Some("/w".into()),
                model: Some("claude-opus-5-5".into()),
                effort: Some("high".into()),
                transcript: Some("/t.jsonl".into()),
            },
        };
        s.apply("%1", Agent::Claude, &p, 1, false);
        s.apply("%1", Agent::Claude, &ev(AgentEvent::Stop), 2, false);
        let rec = s.get("%1").unwrap();
        assert_eq!(rec.session_id.as_deref(), Some("abc"));
        assert_eq!(rec.cwd.as_deref(), Some("/w"));
        assert_eq!(rec.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(rec.effort.as_deref(), Some("high"));
        assert_eq!(rec.transcript.as_deref(), Some("/t.jsonl"));
        assert!(s.set_model("%1", Some("claude-sonnet-5-5".into()), Some("low".into())));
        assert!(!s.set_model("%1", Some("claude-sonnet-5-5".into()), Some("low".into())));
        assert!(
            !s.set_model("%1", None, None),
            "unknown values keep the last known ones"
        );
        assert!(!s.set_model("%9", Some("x".into()), None));
        let rec = s.get("%1").unwrap();
        assert_eq!(rec.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(rec.effort.as_deref(), Some("low"));
    }

    fn pane(id: &str, cmd: &str) -> PaneInfo {
        PaneInfo {
            id: id.into(),
            session: "main".into(),
            window: 2,
            window_id: "@2".into(),
            current_command: cmd.into(),
            launched: String::new(),
            path: "/w".into(),
            is_sidebar: false,
            window_panes: 1,
            active: true,
            session_collapsed: false,
            width: 80,
            window_width: 80,
            window_zoomed: false,
            restored_sidebar: false,
            window_name: "api".into(),
            shell_command: None,
        }
    }

    #[test]
    fn reconcile_drops_vanished_and_clears_viewed_done() {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(AgentEvent::Stop), 1, false);
        s.apply("%2", Agent::Claude, &ev(AgentEvent::Stop), 1, false);
        s.apply("%3", Agent::Claude, &ev(AgentEvent::Stop), 1, false);
        let snap = Snapshot {
            panes: vec![pane("%1", "claude"), pane("%2", "claude")],
            viewed: HashSet::from(["%1".to_string()]),
            ..Snapshot::default()
        };
        let ts = s.reconcile(&snap, 7);
        assert_eq!(ts.len(), 1);
        assert_eq!(ts[0].to, State::Idle);
        assert_eq!(state(&s, "%1"), Some(State::Idle));
        assert_eq!(state(&s, "%2"), Some(State::Done));
        assert!(s.get("%3").is_none());
        let rec = s.get("%2").unwrap();
        assert_eq!(rec.session.as_deref(), Some("main"));
        assert_eq!(rec.window, Some(2));
        assert_eq!(rec.window_id.as_deref(), Some("@2"));
        assert_eq!(rec.window_name.as_deref(), Some("api"));
        assert!(rec.active);
    }

    #[test]
    fn recover_inserts_untracked_agents_as_unknown() {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(AgentEvent::Stop), 1, false);
        let mut side = pane("%4", "2.1.307");
        side.is_sidebar = true;
        let snap = Snapshot {
            panes: vec![
                pane("%1", "claude"),
                pane("%2", "2.1.307"),
                pane("%3", "zsh"),
                side,
            ],
            viewed: HashSet::new(),
            ..Snapshot::default()
        };
        assert_eq!(s.recover(&snap, 5), vec!["%2".to_string()]);
        assert_eq!(state(&s, "%1"), Some(State::Done));
        assert_eq!(state(&s, "%2"), Some(State::Unknown));
        assert_eq!(s.get("%2").unwrap().cwd.as_deref(), Some("/w"));
    }

    #[test]
    fn restore_keeps_saved_records_of_panes_that_still_run_their_agent() {
        let saved = |pane: &str, agent: Agent, state: State| {
            let mut r = PaneRecord::new(pane, agent, state, 100);
            r.last_event_ms = 90;
            r.error = Some("overloaded".into());
            r.model = Some("opus".into());
            r.session = Some("old".into());
            r
        };
        let mut s = Store::default();
        let snap = Snapshot {
            panes: vec![
                pane("%1", "claude"),
                pane("%2", "zsh"),
                pane("%3", "claude"),
                pane("%5", "2.1.307"),
            ],
            ..Snapshot::default()
        };
        let restored = s.restore(
            vec![
                saved("%1", Agent::Claude, State::Failed),
                // Now a shell, and now the other agent.
                saved("%2", Agent::Claude, State::Done),
                saved("%3", Agent::Kiro, State::Done),
                // Closed while no daemon ran.
                saved("%4", Agent::Claude, State::Done),
            ],
            &snap,
        );
        assert_eq!(restored, vec!["%1".to_string()]);
        // A hook the new daemon handled first is newer than any save.
        s.apply(
            "%5",
            Agent::Claude,
            &ev(AgentEvent::PromptSubmit),
            150,
            false,
        );
        assert!(
            s.restore(vec![saved("%5", Agent::Claude, State::Done)], &snap)
                .is_empty()
        );
        assert_eq!(state(&s, "%5"), Some(State::Working));
        s.panes.remove("%5");
        let rec = s.get("%1").unwrap();
        assert_eq!(rec.state, State::Failed);
        assert_eq!((rec.since_ms, rec.last_event_ms), (100, 90));
        assert_eq!(rec.error.as_deref(), Some("overloaded"));
        assert_eq!(rec.model.as_deref(), Some("opus"));
        assert_eq!(rec.session.as_deref(), Some("main"), "placement is current");
        assert!(s.get("%2").is_none());
        assert!(s.get("%4").is_none());
        assert_eq!(
            s.recover(&snap, 200),
            vec!["%3".to_string(), "%5".to_string()],
            "recover adds only the panes restore did not"
        );
        assert_eq!(state(&s, "%1"), Some(State::Failed));
    }

    #[test]
    fn scrape_selection_respects_threshold() {
        let mut s = Store::default();
        s.apply(
            "%1",
            Agent::Claude,
            &ev(AgentEvent::PromptSubmit),
            1000,
            false,
        );
        s.apply("%2", Agent::Claude, &ev(AgentEvent::Stop), 1000, false);
        s.apply(
            "%3",
            Agent::Claude,
            &ev(AgentEvent::PermissionPrompt),
            1000,
            false,
        );
        assert!(s.needs_scrape(2000, 1500).is_empty());
        let mut got = s.needs_scrape(2600, 1500);
        got.sort();
        assert_eq!(
            got,
            vec![
                ("%1".to_string(), Agent::Claude),
                ("%3".to_string(), Agent::Claude)
            ]
        );
    }

    #[test]
    fn idle_streak_requires_consecutive_scrapes() {
        let mut s = Store::default();
        s.apply(
            "%1",
            Agent::Claude,
            &ev(AgentEvent::PermissionPrompt),
            1,
            false,
        );
        s.apply_screen("%1", Screen::Idle, 2);
        s.apply_screen("%1", Screen::Blocked, 3);
        assert_eq!(s.apply_screen("%1", Screen::Idle, 4), None);
        assert_eq!(state(&s, "%1"), Some(State::Blocked));
        s.apply("%2", Agent::Claude, &ev(AgentEvent::PromptSubmit), 1, false);
        s.apply_screen("%2", Screen::Idle, 2);
        s.apply_screen("%2", Screen::Unknown, 3);
        assert_eq!(s.apply_screen("%2", Screen::Idle, 4), None);
        assert_eq!(state(&s, "%2"), Some(State::Working));
    }

    #[test]
    fn screen_corrects_busy_states() {
        let mut s = Store::default();
        s.apply(
            "%1",
            Agent::Claude,
            &ev(AgentEvent::PreTool { tool: None }),
            1,
            false,
        );
        assert_eq!(
            s.apply_screen("%1", Screen::Blocked, 2).map(|t| t.to),
            Some(State::Blocked)
        );
        assert_eq!(s.apply_screen("%1", Screen::Blocked, 3), None);
        assert_eq!(s.apply_screen("%1", Screen::Idle, 4), None);
        assert_eq!(state(&s, "%1"), Some(State::Blocked));
        assert_eq!(
            s.apply_screen("%1", Screen::Idle, 5).map(|t| t.to),
            Some(State::Idle)
        );
        assert_eq!(s.apply_screen("%1", Screen::Working, 6), None);
    }

    #[test]
    fn missing_prompt_clears_blocked_after_a_streak() {
        let mut s = Store::default();
        s.apply(
            "%1",
            Agent::Kiro,
            &ev(AgentEvent::PreTool { tool: None }),
            1,
            false,
        );
        assert_eq!(
            s.apply_screen("%1", Screen::Blocked, 2).map(|t| t.to),
            Some(State::Blocked)
        );
        // Approved, denied, or interrupted: none of these sends a Kiro hook.
        assert_eq!(s.apply_screen("%1", Screen::NoPrompt, 3), None);
        s.apply_screen("%1", Screen::Blocked, 4);
        assert_eq!(
            s.apply_screen("%1", Screen::NoPrompt, 5),
            None,
            "streak restarts"
        );
        assert_eq!(
            s.apply_screen("%1", Screen::NoPrompt, 6).map(|t| t.to),
            Some(State::Working)
        );
    }

    #[test]
    fn missing_prompt_tells_nothing_about_other_states() {
        let mut s = Store::default();
        s.apply("%1", Agent::Kiro, &ev(AgentEvent::PromptSubmit), 1, false);
        let snap = Snapshot {
            panes: vec![pane("%2", "kiro-cli")],
            viewed: HashSet::new(),
            ..Snapshot::default()
        };
        s.recover(&snap, 1);
        for at in 2..6 {
            assert_eq!(s.apply_screen("%1", Screen::NoPrompt, at), None);
            assert_eq!(s.apply_screen("%2", Screen::NoPrompt, at), None);
        }
        assert_eq!(state(&s, "%1"), Some(State::Working));
        assert_eq!(state(&s, "%2"), Some(State::Unknown));
    }

    #[test]
    fn working_screen_resets_idle_streak() {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(AgentEvent::PromptSubmit), 1, false);
        s.apply_screen("%1", Screen::Idle, 2);
        s.apply_screen("%1", Screen::Working, 3);
        assert_eq!(s.apply_screen("%1", Screen::Idle, 4), None);
        assert_eq!(state(&s, "%1"), Some(State::Working));
    }

    #[test]
    fn unknown_resolves_from_first_screen() {
        let mut s = Store::default();
        let snap = Snapshot {
            panes: vec![pane("%2", "claude")],
            viewed: HashSet::new(),
            ..Snapshot::default()
        };
        s.recover(&snap, 1);
        assert_eq!(
            s.needs_scrape(1, 1500),
            vec![("%2".to_string(), Agent::Claude)]
        );
        assert_eq!(
            s.apply_screen("%2", Screen::Idle, 2).map(|t| t.to),
            Some(State::Idle)
        );
        assert!(s.needs_scrape(10_000, 1500).is_empty());
        assert_eq!(s.apply_screen("%2", Screen::Unknown, 3), None);
    }

    #[test]
    fn hook_event_resets_scrape_timer() {
        let mut s = Store::default();
        s.apply(
            "%1",
            Agent::Claude,
            &ev(AgentEvent::PromptSubmit),
            1000,
            false,
        );
        s.apply(
            "%1",
            Agent::Claude,
            &ev(AgentEvent::PostTool { tool: None }),
            2400,
            false,
        );
        assert!(s.needs_scrape(2600, 1500).is_empty());
    }

    #[test]
    fn locate_copies_session_and_window() {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(AgentEvent::Stop), 1, false);
        s.locate(&pane("%1", "claude"));
        s.locate(&pane("%9", "claude"));
        let rec = s.get("%1").unwrap();
        assert_eq!(
            (rec.session.as_deref(), rec.window),
            (Some("main"), Some(2))
        );
        assert_eq!(rec.window_name.as_deref(), Some("api"));
        assert!(s.get("%9").is_none());
    }

    #[test]
    fn set_branch_updates_matching_cwd() {
        let mut s = Store::default();
        let p = Parsed {
            event: AgentEvent::SessionStart,
            meta: Meta {
                cwd: Some("/w".into()),
                ..Meta::default()
            },
        };
        s.apply("%1", Agent::Claude, &p, 1, false);
        assert!(s.set_branch("/w", Some("main".into())));
        assert!(!s.set_branch("/w", Some("main".into())));
        assert!(!s.set_branch("/other", Some("x".into())));
        assert_eq!(s.get("%1").unwrap().branch.as_deref(), Some("main"));
    }

    fn live(status: LiveStatus, updated_ms: u64) -> Live {
        Live {
            pane: "%1".into(),
            session: "main".into(),
            status,
            updated_ms,
        }
    }

    /// A pane placed in session `main` whose last hook arrived at `at`.
    fn placed(event: AgentEvent, at: u64) -> Store {
        let mut s = Store::default();
        s.apply("%1", Agent::Claude, &ev(event), at, false);
        s.locate(&pane("%1", "claude"));
        s
    }

    #[test]
    fn live_status_maps_to_states() {
        let mut s = placed(AgentEvent::SessionStart, 1);
        let t = s.apply_live(&[live(LiveStatus::Busy, 10)], 11);
        assert_eq!(t.iter().map(|t| t.to).collect::<Vec<_>>(), [State::Working]);
        s.apply_live(&[live(LiveStatus::Waiting, 20)], 21);
        assert_eq!(state(&s, "%1"), Some(State::Blocked));
        s.apply_live(&[live(LiveStatus::Idle, 30)], 31);
        assert_eq!(state(&s, "%1"), Some(State::Idle));
        assert_eq!(s.get("%1").unwrap().since_ms, 31);
    }

    #[test]
    fn unchanged_live_status_does_not_override_hooks() {
        let mut s = placed(AgentEvent::SessionStart, 1);
        s.apply_live(&[live(LiveStatus::Idle, 5)], 6);
        s.apply("%1", Agent::Claude, &ev(AgentEvent::PromptSubmit), 7, false);
        assert!(s.apply_live(&[live(LiveStatus::Idle, 5)], 8).is_empty());
        assert_eq!(state(&s, "%1"), Some(State::Working));
    }

    #[test]
    fn live_status_older_than_last_hook_is_ignored() {
        let mut s = placed(AgentEvent::PromptSubmit, 5000);
        assert!(
            s.apply_live(&[live(LiveStatus::Idle, 3000)], 5001)
                .is_empty()
        );
        assert_eq!(state(&s, "%1"), Some(State::Working));
    }

    #[test]
    fn live_status_just_before_a_late_hook_still_counts() {
        // Esc right after a prompt: the hook reaches the daemon after Claude wrote `idle`.
        let mut s = placed(AgentEvent::PromptSubmit, 5300);
        s.apply_live(&[live(LiveStatus::Idle, 5200)], 5301);
        assert_eq!(state(&s, "%1"), Some(State::Idle));
    }

    #[test]
    fn newest_live_entry_for_a_pane_wins() {
        let mut s = placed(AgentEvent::SessionStart, 1);
        // A crashed Claude's file can outlive it next to the new one's.
        s.apply_live(
            &[live(LiveStatus::Busy, 10), live(LiveStatus::Waiting, 20)],
            21,
        );
        assert_eq!(state(&s, "%1"), Some(State::Blocked));
        s.apply_live(
            &[live(LiveStatus::Waiting, 20), live(LiveStatus::Busy, 10)],
            22,
        );
        assert_eq!(state(&s, "%1"), Some(State::Blocked));
    }

    #[test]
    fn live_idle_keeps_unseen_done() {
        let mut s = placed(AgentEvent::PromptSubmit, 1);
        s.apply("%1", Agent::Claude, &ev(AgentEvent::Stop), 2, false);
        assert!(s.apply_live(&[live(LiveStatus::Idle, 3)], 4).is_empty());
        assert_eq!(state(&s, "%1"), Some(State::Done));
    }

    #[test]
    fn live_status_from_another_session_is_ignored() {
        let mut s = placed(AgentEvent::SessionStart, 1);
        let mut other = live(LiveStatus::Busy, 10);
        other.session = "elsewhere".into();
        assert!(s.apply_live(&[other], 11).is_empty());
        assert_eq!(state(&s, "%1"), Some(State::Idle));
    }

    #[test]
    fn live_panes_are_not_scraped_until_their_file_goes() {
        let mut s = placed(AgentEvent::PromptSubmit, 1000);
        s.apply_live(&[live(LiveStatus::Busy, 1001)], 1002);
        assert!(s.needs_scrape(9000, 1500).is_empty());
        s.apply_live(&[], 9001);
        assert_eq!(
            s.needs_scrape(9000, 1500),
            vec![("%1".to_string(), Agent::Claude)]
        );
    }

    #[test]
    fn live_status_resolves_recovered_panes() {
        let mut s = Store::default();
        let snap = Snapshot {
            panes: vec![pane("%1", "claude")],
            viewed: HashSet::new(),
            ..Snapshot::default()
        };
        s.recover(&snap, 1);
        s.apply_live(&[live(LiveStatus::Busy, 0)], 2);
        assert_eq!(state(&s, "%1"), Some(State::Working));
    }

    #[test]
    fn live_asking_and_failed_map_to_states() {
        let mut s = placed(AgentEvent::PromptSubmit, 1);
        let t = s.apply_live(&[live(LiveStatus::Asking, 10)], 11);
        assert_eq!(t.iter().map(|t| t.to).collect::<Vec<_>>(), [State::Asking]);
        s.apply(
            "%1",
            Agent::Claude,
            &ev(AgentEvent::PromptSubmit),
            12,
            false,
        );
        let t = s.apply_live(&[live(LiveStatus::Failed, 20)], 21);
        assert_eq!(t.iter().map(|t| t.to).collect::<Vec<_>>(), [State::Failed]);
    }

    #[test]
    fn asking_is_sticky_until_next_prompt() {
        let mut s = placed(AgentEvent::PromptSubmit, 1);
        s.apply_live(&[live(LiveStatus::Asking, 2)], 3);
        assert_eq!(
            s.apply("%1", Agent::Kiro, &ev(AgentEvent::Stop), 4, false),
            None,
            "a late Stop keeps the question"
        );
        s.apply("%1", Agent::Kiro, &ev(AgentEvent::IdlePrompt), 5, false);
        assert!(s.apply_live(&[live(LiveStatus::Idle, 6)], 7).is_empty());
        let snap = Snapshot {
            panes: vec![pane("%1", "kiro-cli")],
            viewed: HashSet::from(["%1".to_string()]),
            ..Snapshot::default()
        };
        assert!(s.reconcile(&snap, 8).is_empty(), "stays while viewed");
        s.apply_live(&[], 9);
        assert!(s.needs_scrape(100_000, 1500).is_empty());
        assert_eq!(s.apply_screen("%1", Screen::Working, 10), None);
        assert_eq!(s.apply_screen("%1", Screen::Blocked, 11), None);
        assert_eq!(state(&s, "%1"), Some(State::Asking));
        s.apply("%1", Agent::Kiro, &ev(AgentEvent::PromptSubmit), 12, false);
        assert_eq!(state(&s, "%1"), Some(State::Working));
    }

    #[test]
    fn late_stop_keeps_failed() {
        let mut s = placed(AgentEvent::PromptSubmit, 1);
        s.apply_live(&[live(LiveStatus::Failed, 2)], 3);
        assert_eq!(
            s.apply("%1", Agent::Kiro, &ev(AgentEvent::Stop), 4, false),
            None
        );
        assert_eq!(state(&s, "%1"), Some(State::Failed));
    }

    #[test]
    fn question_read_after_its_turn_end_still_counts() {
        let mut s = placed(AgentEvent::PromptSubmit, 1);
        s.apply_live(&[live(LiveStatus::Idle, 5)], 6);
        assert_eq!(state(&s, "%1"), Some(State::Idle));
        s.apply_live(&[live(LiveStatus::Asking, 5)], 7);
        assert_eq!(state(&s, "%1"), Some(State::Asking));
    }

    #[test]
    fn unknown_state_names_read_as_unknown() {
        let s: State = serde_json::from_str(r#""asking""#).unwrap();
        assert_eq!(s, State::Asking);
        let s: State = serde_json::from_str(r#""pondering""#).unwrap();
        assert_eq!(s, State::Unknown);
    }

    #[test]
    fn kiro_panes_need_a_session_id_and_a_place() {
        let mut s = Store::default();
        let start = |id: Option<&str>| Parsed {
            event: AgentEvent::SessionStart,
            meta: Meta {
                session_id: id.map(str::to_owned),
                ..Meta::default()
            },
        };
        s.apply("%1", Agent::Kiro, &start(Some("sess_a")), 1, false);
        s.apply("%2", Agent::Kiro, &start(None), 1, false);
        s.apply("%3", Agent::Claude, &start(Some("c")), 1, false);
        s.apply("%4", Agent::Kiro, &start(Some("sess_b")), 1, false);
        for p in ["%1", "%2", "%3"] {
            s.locate(&pane(p, "kiro-cli"));
        }
        assert_eq!(
            s.kiro_panes(),
            vec![kiro_sessions::Pane {
                pane: "%1".into(),
                session: "main".into(),
                session_id: "sess_a".into(),
            }]
        );
    }

    #[test]
    fn no_change_hooks_do_not_count_as_news() {
        let mut s = placed(AgentEvent::PromptSubmit, 1);
        s.apply("%1", Agent::Claude, &ev(AgentEvent::NoChange), 9, false);
        assert_eq!(s.get("%1").unwrap().last_event_ms, 1);
        s.apply_live(&[live(LiveStatus::Idle, 5)], 10);
        assert_eq!(state(&s, "%1"), Some(State::Idle));
    }

    /// Replays the recorded calibration session and checks the state after each event.
    #[test]
    fn replays_recorded_session() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/claude/session.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut s = Store::default();
        let mut seen = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let env: Envelope = serde_json::from_str(line).unwrap();
            let agent = Agent::from_name(&env.agent).unwrap();
            let pane = env.pane.clone().unwrap();
            let parsed = agent.parse(&env.event, &crate::hook::slim_payload(&env.payload));
            s.apply(&pane, agent, &parsed, i as u64, false);
            seen.push(state(&s, &pane).map_or("gone", State::name));
        }
        assert_eq!(
            seen,
            vec![
                "idle",    // SessionStart
                "working", // prompt: write hello.txt
                "working", // PreToolUse Write
                "blocked", // permission_prompt
                "working", // approved: PostToolUse
                "done",    // Stop
                "working", // prompt: write bye.txt
                "working", // PreToolUse, denied with 3 (no hook; scrape corrects)
                "working", // prompt: write bye2.txt
                "working", // PreToolUse
                "blocked", // permission_prompt, then Escape (no hook)
                "working", // essay prompt, interrupted (no hook)
                "working", // prompt: sleep 12
                "working", "working", "done", "working", // prompt: sleep 20
                "working", "working", "done",
                "done", // idle_prompt does not clear an unseen done
                "gone", // SessionEnd
            ]
        );
    }

    /// Replays the synthetic Kiro session (see `fixtures/CALIBRATION.md`).
    #[test]
    fn replays_kiro_session() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/kiro/session.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut s = Store::default();
        let mut seen = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let env: Envelope = serde_json::from_str(line).unwrap();
            let agent = Agent::from_name(&env.agent).unwrap();
            assert_eq!(agent, Agent::Kiro);
            let pane = env.pane.clone().unwrap();
            let parsed = agent.parse(&env.event, &crate::hook::slim_payload(&env.payload));
            s.apply(&pane, agent, &parsed, i as u64, false);
            seen.push(state(&s, &pane).map_or("gone", State::name));
        }
        assert_eq!(
            seen,
            vec![
                "idle",    // SessionStart
                "working", // prompt
                "working", // PreToolUse fs_write
                "working", // PostToolUse
                "done",    // Stop
                "working", // prompt
                "working", // PreToolUse, then Esc (no hook)
                "working", // next prompt
                "done",    // Stop
                "gone",    // SessionEnd
            ]
        );
    }
}
