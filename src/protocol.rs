use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::line_format::{DEFAULT_LINE, Formats, LineFormat};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Claude,
    Kiro,
}

impl Agent {
    pub fn from_name(name: &str) -> Option<Agent> {
        match name {
            "claude" => Some(Agent::Claude),
            "kiro" => Some(Agent::Kiro),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Kiro => "kiro",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude",
            Agent::Kiro => "Kiro",
        }
    }

    pub fn tag(self) -> char {
        match self {
            Agent::Claude => 'C',
            Agent::Kiro => 'K',
        }
    }

    pub fn all() -> &'static [Agent] {
        &[Agent::Claude, Agent::Kiro]
    }

    /// How long `simul send` waits between pasting a prompt and pressing Enter, so the
    /// agent has taken in the paste and Enter submits it (see fixtures/CALIBRATION.md).
    pub fn submit_delay(self) -> std::time::Duration {
        match self {
            Agent::Claude | Agent::Kiro => std::time::Duration::from_millis(300),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Working,
    Blocked,
    /// The agent asked a question; lasts until the next prompt.
    Asking,
    Done,
    /// The turn ended in an error; lasts until the next prompt.
    Failed,
    Idle,
    /// Also any state a newer daemon reports that this build doesn't know.
    #[serde(other)]
    Unknown,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Working => "working",
            State::Blocked => "blocked",
            State::Asking => "asking",
            State::Done => "done",
            State::Failed => "failed",
            State::Idle => "idle",
            State::Unknown => "unknown",
        }
    }
}

/// One tracked agent pane, as the daemon reports it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PaneRecord {
    pub pane: String,
    pub agent: Agent,
    pub state: State,
    /// Unix ms of the last state change.
    pub since_ms: u64,
    /// Unix ms of the last hook event; 0 if none yet (recovered panes).
    pub last_event_ms: u64,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub pending_tool: Option<String>,
    /// Why the last turn failed, while the pane is `failed`.
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Transcript file, read after each turn for the current model.
    #[serde(default)]
    pub transcript: Option<String>,
    pub session: Option<String>,
    pub window: Option<u32>,
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub window_name: Option<String>,
    /// Whether this is the active pane of its window.
    #[serde(default)]
    pub active: bool,
}

impl PaneRecord {
    /// Whether `other` draws as this does in a sidebar. Every tool hook sets `last_event_ms`
    /// and `pending_tool`, which no sidebar draws; comparing them would wake every sidebar
    /// for each tool call.
    pub fn draws_same(&self, other: &PaneRecord) -> bool {
        let PaneRecord {
            pane,
            agent,
            state,
            since_ms,
            last_event_ms: _,
            session_id,
            cwd,
            branch,
            pending_tool: _,
            error,
            model,
            effort,
            transcript,
            session,
            window,
            window_id,
            window_name,
            active,
        } = self;
        *pane == other.pane
            && *agent == other.agent
            && *state == other.state
            && *since_ms == other.since_ms
            && *session_id == other.session_id
            && *cwd == other.cwd
            && *branch == other.branch
            && *error == other.error
            && *model == other.model
            && *effort == other.effort
            && *transcript == other.transcript
            && *session == other.session
            && *window == other.window
            && *window_id == other.window_id
            && *window_name == other.window_name
            && *active == other.active
    }

    /// A pane first seen at `now`, with nothing known about it yet.
    pub fn new(pane: &str, agent: Agent, state: State, now: u64) -> PaneRecord {
        PaneRecord {
            pane: pane.to_owned(),
            agent,
            state,
            since_ms: now,
            last_event_ms: 0,
            session_id: None,
            cwd: None,
            branch: None,
            pending_tool: None,
            error: None,
            model: None,
            effort: None,
            transcript: None,
            session: None,
            window: None,
            window_id: None,
            window_name: None,
            active: false,
        }
    }
}

/// What the shim sends to the daemon for one hook invocation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub agent: String,
    pub event: String,
    pub pane: Option<String>,
    pub tmux: Option<String>,
    pub payload: Value,
}

/// One newline-delimited JSON request on the daemon socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Fire-and-forget; the daemon sends no reply.
    Hook(Envelope),
    List,
    /// Replies with a `Status` now and another after every change a sidebar draws (see
    /// `Status::draws_same`). Use `List` for the other fields' latest values.
    Subscribe,
    Ping,
    Refresh,
    /// Shows or hides the sidebar in every window; replies with `Toggled`.
    Toggle,
    /// Reasserts sidebar widths after a client resize or a layout change.
    Resized,
    /// Folds or unfolds a session in every sidebar; replies with `Ack`.
    Collapse {
        session: String,
        collapsed: bool,
    },
    /// Replies with the daemon's `Identity`, so a newer build can tell it needs replacing.
    Identify,
    /// Replies with `Ack`, then the daemon exits so another can take its socket.
    Shutdown,
}

/// Which build a process runs: its version, its binary's resolved path, and that file's
/// modification time when the process started, so a rebuild in place counts as another build.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub version: String,
    pub exe: String,
    /// Seconds since the epoch; 0 if unknown.
    pub modified: u64,
}

impl Identity {
    /// This build, running from `exe`. Call it at startup: later, the file may be a newer build.
    pub fn of(exe: &std::path::Path) -> Identity {
        let modified = std::fs::metadata(exe)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        Identity {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            exe: exe.to_string_lossy().into_owned(),
            modified,
        }
    }

    /// As stored in a sidebar pane's `@simul-sidebar-exe` option.
    pub fn tag(&self) -> String {
        format!("{} {} {}", self.version, self.modified, self.exe)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub now_ms: u64,
    pub sidebar: bool,
    pub panes: Vec<PaneRecord>,
    /// Every tmux window, agent or not; absent from daemons before 0.2.
    #[serde(default)]
    pub windows: Vec<WindowInfo>,
    /// Sessions folded in the sidebar, by name; absent from daemons before 0.5.
    #[serde(default)]
    pub collapsed: Vec<String>,
    /// The daemon's row templates, so sidebars draw what the daemon reads; absent from
    /// daemons before 1.2, whose rows are the defaults.
    #[serde(default)]
    pub rows: RowFormats,
}

/// The `[sidebar]` row templates (see `line_format`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RowFormats {
    /// The text of an agent's row. Leaving out every git field, or both model and effort,
    /// also stops the daemon from reading them.
    pub agent_line: String,
    /// The text of a plain pane's row.
    pub pane_line: String,
}

impl Default for RowFormats {
    fn default() -> RowFormats {
        RowFormats {
            agent_line: DEFAULT_LINE.to_owned(),
            pane_line: DEFAULT_LINE.to_owned(),
        }
    }
}

impl RowFormats {
    pub fn formats(&self) -> anyhow::Result<Formats> {
        use anyhow::Context;
        let parse = |key: &str, template: &str| {
            LineFormat::parse(template).with_context(|| format!("invalid sidebar.{key}"))
        };
        Ok(Formats {
            agent: parse("agent_line", &self.agent_line)?,
            pane: parse("pane_line", &self.pane_line)?,
        })
    }
}

impl Status {
    /// Whether a sidebar would draw `other` as it draws this. The time is not drawn, and
    /// neither are the fields `PaneRecord::draws_same` skips.
    pub fn draws_same(&self, other: &Status) -> bool {
        let Status {
            now_ms: _,
            sidebar,
            panes,
            windows,
            collapsed,
            rows,
        } = self;
        *rows == other.rows
            && *sidebar == other.sidebar
            && panes.len() == other.panes.len()
            && panes.iter().zip(&other.panes).all(|(a, b)| a.draws_same(b))
            && *windows == other.windows
            && *collapsed == other.collapsed
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: String,
    pub session: String,
    pub index: u32,
    pub name: String,
    /// Non-sidebar panes in tmux's order; absent from daemons before 0.2.
    #[serde(default)]
    pub panes: Vec<PaneSummary>,
    /// The window's sidebar pane, which finds its own window by it; absent from daemons
    /// before 0.12, and left off the wire when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar: Option<String>,
    /// Whether the window is on some terminal (see `Snapshot::shown_windows`); a sidebar
    /// elsewhere skips drawing. Left off the wire when true, which older daemons imply.
    #[serde(default = "shown_default", skip_serializing_if = "is_shown")]
    pub shown: bool,
}

fn shown_default() -> bool {
    true
}

fn is_shown(shown: &bool) -> bool {
    *shown
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSummary {
    pub id: String,
    pub command: String,
    /// Whether this is the active pane of its window.
    pub active: bool,
    #[serde(default)]
    pub cwd: String,
    /// The repo state at `cwd`; `None` outside git or before the daemon has looked.
    #[serde(default)]
    pub git: Option<GitStatus>,
    /// What the pane's foreground process is doing, unless it is an agent or an idle shell.
    #[serde(default)]
    pub run: Option<Run>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    Running,
    /// An editor, pager, remote shell, or monitor: a program you work in, not one you wait on.
    Interactive,
    /// The process ended while you weren't looking; lasts until you view the pane. Its exit
    /// status is unknown: the shell sent none (see `Succeeded`).
    Finished,
    /// As `Finished`, for a command its shell reported exiting 0 through OSC 133.
    Succeeded,
    /// As `Finished`, for a command its shell reported exiting nonzero through OSC 133.
    Failed,
    /// Any state a newer daemon reports that this build doesn't know.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub state: RunState,
    /// Unix ms the pane entered `state`.
    pub since_ms: u64,
}

/// What `git status` reports, as counts of entries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatus {
    /// `None` on a detached HEAD.
    pub branch: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub conflicted: u32,
    pub staged: u32,
    pub deleted: u32,
    pub modified: u32,
    pub untracked: u32,
    pub stashed: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Toggled {
    pub sidebar: bool,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_without_windows_parses() {
        let s: Status =
            serde_json::from_value(json!({"now_ms": 1, "sidebar": false, "panes": []})).unwrap();
        assert!(s.windows.is_empty());
        assert!(s.collapsed.is_empty());
        let w: WindowInfo =
            serde_json::from_value(json!({"id": "@1", "session": "s", "index": 1, "name": "n"}))
                .unwrap();
        assert!(w.panes.is_empty());
        assert_eq!(w.sidebar, None);
        assert!(w.shown, "from an older daemon, a sidebar draws as if shown");
        let p: PaneSummary =
            serde_json::from_value(json!({"id": "%1", "command": "zsh", "active": true})).unwrap();
        assert_eq!(p.run, None);
    }

    #[test]
    fn a_commands_outcome_is_on_the_wire() {
        round_trips::<Run>(r#"{"state":"succeeded","since_ms":5}"#);
        round_trips::<Run>(r#"{"state":"failed","since_ms":5}"#);
    }

    #[test]
    fn run_states_read_forward_compatibly() {
        let r: Run = serde_json::from_value(json!({"state": "finished", "since_ms": 5})).unwrap();
        assert_eq!(r.state, RunState::Finished);
        let r: Run = serde_json::from_value(json!({"state": "paused", "since_ms": 5})).unwrap();
        assert_eq!(r.state, RunState::Unknown);
    }

    /// Asserts `json` survives a parse into `T` and back byte for byte.
    fn round_trips<T: Serialize + serde::de::DeserializeOwned>(json: &str) {
        let parsed: T = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
    }

    // Sidebars and `ls` of one build read daemons of another, so the bytes on the socket must
    // not shift when types move between modules.
    #[test]
    fn status_wire_format_is_pinned() {
        round_trips::<Status>(concat!(
            r#"{"now_ms":1700000000000,"sidebar":true,"panes":["#,
            r#"{"pane":"%1","agent":"claude","state":"failed","since_ms":10,"last_event_ms":20,"#,
            r#""session_id":"abc","cwd":"/w","branch":"main","pending_tool":"Bash","#,
            r#""error":"rate_limit","model":"claude-opus-5-5","effort":"high","#,
            r#""transcript":"/t.jsonl","session":"me","window":2,"window_id":"@2","#,
            r#""window_name":"code","active":true},"#,
            r#"{"pane":"%2","agent":"kiro","state":"unknown","since_ms":0,"last_event_ms":0,"#,
            r#""session_id":null,"cwd":null,"branch":null,"pending_tool":null,"error":null,"#,
            r#""model":null,"effort":null,"transcript":null,"session":null,"window":null,"#,
            r#""window_id":null,"window_name":null,"active":false}],"#,
            r#""windows":[{"id":"@2","session":"me","index":2,"name":"code","panes":["#,
            r#"{"id":"%3","command":"cargo","active":true,"cwd":"/w","#,
            r#""git":{"branch":"main","ahead":1,"behind":2,"conflicted":3,"staged":4,"#,
            r#""deleted":5,"modified":6,"untracked":7,"stashed":8},"#,
            r#""run":{"state":"running","since_ms":30}},"#,
            r#"{"id":"%4","command":"zsh","active":false,"cwd":"/x","#,
            r#""git":{"branch":null,"ahead":0,"behind":0,"conflicted":0,"staged":0,"#,
            r#""deleted":0,"modified":0,"untracked":0,"stashed":0},"run":null}]}],"#,
            r#""collapsed":["other"],"#,
            r#""rows":{"agent_line":"{branch} {age}","pane_line":"{place} {age}"}}"#,
        ));
    }

    #[test]
    fn a_status_without_rows_draws_the_default_rows() {
        let s: Status =
            serde_json::from_value(json!({"now_ms": 1, "sidebar": false, "panes": []})).unwrap();
        assert_eq!(s.rows, RowFormats::default());
        assert_eq!(s.rows.agent_line, "{place} {age}");
    }

    #[test]
    fn window_sidebar_and_shown_are_on_the_wire_only_when_set() {
        round_trips::<WindowInfo>(concat!(
            r#"{"id":"@1","session":"s","index":1,"name":"n","panes":[],"#,
            r#""sidebar":"%9","shown":false}"#,
        ));
        let w: WindowInfo = serde_json::from_str(
            r#"{"id":"@1","session":"s","index":1,"name":"n","panes":[],"shown":false}"#,
        )
        .unwrap();
        assert!(!w.shown);
    }

    #[test]
    fn statuses_differ_in_more_than_their_time() {
        let a: Status =
            serde_json::from_value(json!({"now_ms": 1, "sidebar": false, "panes": []})).unwrap();
        let mut b = a.clone();
        b.now_ms = 2;
        assert!(a.draws_same(&b));
        b.sidebar = true;
        assert!(!a.draws_same(&b));
    }

    #[test]
    fn a_hook_time_or_pending_tool_alone_draws_the_same() {
        let status = |rec: PaneRecord| Status {
            now_ms: 1,
            sidebar: true,
            panes: vec![rec],
            windows: Vec::new(),
            collapsed: Vec::new(),
            rows: Default::default(),
        };
        let a = PaneRecord::new("%1", Agent::Claude, State::Working, 10);
        let mut b = a.clone();
        b.last_event_ms = 20;
        b.pending_tool = Some("Bash".into());
        assert!(status(a.clone()).draws_same(&status(b.clone())));
        b.state = State::Done;
        assert!(!status(a.clone()).draws_same(&status(b)));
        let mut c = a.clone();
        c.model = Some("claude-opus-5-5".into());
        assert!(!status(a.clone()).draws_same(&status(c)));
        let mut both = status(a.clone());
        both.panes.push(a.clone());
        assert!(!status(a).draws_same(&both), "a pane more");
    }

    #[test]
    fn hook_wire_format_is_pinned() {
        round_trips::<Request>(concat!(
            r#"{"type":"hook","agent":"claude","event":"Stop","pane":"%1","#,
            r#""tmux":"/tmp/t,1,0","payload":{"session_id":"abc","cwd":"/w"}}"#,
        ));
        round_trips::<Request>(
            r#"{"type":"hook","agent":"kiro","event":"Stop","pane":null,"tmux":null,"payload":null}"#,
        );
    }

    #[test]
    fn wire_format_is_tagged() {
        let hook = Request::Hook(Envelope {
            agent: "claude".into(),
            event: "Stop".into(),
            pane: Some("%1".into()),
            tmux: None,
            payload: json!({}),
        });
        let v = serde_json::to_value(&hook).unwrap();
        assert_eq!(v["type"], "hook");
        assert_eq!(v["event"], "Stop");
        assert_eq!(
            serde_json::to_value(Request::List).unwrap(),
            json!({"type": "list"})
        );
        let back: Request = serde_json::from_value(v).unwrap();
        assert_eq!(back, hook);
        assert_eq!(
            serde_json::to_value(Request::Collapse {
                session: "me".into(),
                collapsed: true
            })
            .unwrap(),
            json!({"type": "collapse", "session": "me", "collapsed": true})
        );
    }
}
