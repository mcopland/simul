# simul roadmap

## Goal

Make simul a single tmux-native agent manager for personal use. It takes the best ideas from Orca, herdr, Rex, T3 Code, workmux, agent-manager, and Overseer, in one Rust binary on top of tmux, running on macOS, Linux, and WSL.

Starting point: v1.2.0. One daemon per tmux server tracks Claude Code and Kiro CLI through hooks, session files, and screen signatures, and shows them in a sidebar with notifications.

## Principles

- Detection is the core. Nothing ships that makes agent states less accurate. Fixtures are the gate.
- tmux owns the terminals: no PTY layer of our own, no terminal emulation, no GUI, no Electron, no HTTP port.
- Borrow ideas, not code. Take designs from other tools; don't copy their code.
- Shell out, don't embed. Run `git`, `tmux`, and `gh` as external commands. Prefer integrating an existing tool over rebuilding it.
- Personal use. Optimize for your own machines and workflow. TPM stays the install path.
- Trunk-based. Work lands on `main`; no feature assumes pull requests.
- Stay within the perf budget. No phase lands if `scripts/bench-all.sh` (idle and busy) regresses past the accepted budget: about 0.5% of a core idle, under 3% busy, daemon under 10 MB, sidebar under 5 MB.
- No adapter without calibration. An agent is supported only after fixtures from a real session of a version you run.
- No silent breakage. Config changes are allowed, but `simul doctor` flags anything stale.

## Where each idea comes from

| Feature | Borrowed from |
| --- | --- |
| Hook-based states with calibrated fixtures | simul (existing) |
| Opt-in detection by process name and screen output | herdr |
| Agents drive the tool (wait, send, read) plus an agent skill | herdr, Rex |
| One command installs hooks for every agent | Rex |
| Worktree plus tmux window in one command, merge and clean up in one command | workmux, Overseer |
| Pane layouts, copy or symlink files, lifecycle hooks | workmux |
| Project tree grouping, agent and shell per workspace | agent-manager, Overseer |
| Diff review, line comments sent as one prompt | agent-manager, Orca, Rex plugins |
| Failing checks sent back to the agent | Orca |
| Usage and rate-limit tracking (research) | Orca, Rex plugins |

## Out of scope

- Owning terminals or replacing tmux (herdr, Rex).
- GUI, Electron, localhost dashboard, mobile, cloud VMs, remote runtimes (Orca, T3 Code). SSH plus tmux covers remote use.
- A login service (systemd or launchd). Each daemon belongs to one tmux server: its socket is derived from the tmux socket (`src/paths.rs`), `simul.tmux` starts it with `--tmux-socket`, and it replaces itself on update. A service would start before any tmux server exists and would fight `--replace`.
- A separate `install.sh`. TPM already downloads and verifies the release (`scripts/install-binary.sh`).
- PR tracking, PR columns, and PR-comment feedback. Work is trunk-based.
- Reading agent output through `pipe-pane` (one process per pane streaming all output).
- Daily digests of upstream repos.

## Phase overview

| Phase | Deliverable | Version |
| --- | --- | --- |
| 1 | Agent API: `watch`, `wait`, `send`, `read`, outside-tmux access, skill | 1.3 |
| 2 | Workspaces: worktrees, layouts, local merge, clean | 1.4 |
| 3 | Review: diff view, line comments, CI feedback | 1.5 |
| 4 | Detection: config-defined agents, new agents as adopted | patch releases, any time |
| 5 | Extras: peek, usage research, scheduled prompts via cron | 1.6+ |

---

## Phase 1: Agent API

Goal: you and your agents can drive simul from scripts and prompts (from herdr and Rex).

### Reaching the daemon from outside tmux

- [x] `client_socket()` (`src/paths.rs`) refuses to run without `$TMUX` or `$SIMUL_SOCKET`. Add a global `--tmux-socket PATH` flag, and fall back to the default tmux server socket (`tmux display -p '#{socket_path}'`) when neither is set. Cron, scripts, and agents that strip env all need this.

### Commands

- [x] `simul watch --json`: newline-delimited JSON, a snapshot first, then one event per state change. Build it on the existing `Request::Subscribe`. Include a `schema_version`; `workspace` is null until Phase 2:
    ```json
    {
        "schema_version": 1,
        "ts": "...",
        "pane": "%12",
        "session": "me",
        "window": "2:api",
        "workspace": null,
        "agent": "claude",
        "state": "blocked",
        "prev_state": "working",
        "since": "..."
    }
    ```
- [x] `simul wait <target> --state <state>[,<state>...] [--timeout 30m]`: block until the target reaches one of the states. Accept every state in `protocol::State`: `working`, `blocked`, `asking`, `done`, `failed`, `idle`. Exit nonzero on timeout, or if the pane closes, and name the pane and the last state seen.
- [x] `simul send <target> <text | --file PATH>`:
    - deliver with bracketed paste (`tmux load-buffer` plus `paste-buffer -p -d`) so a multi-line prompt arrives as one message
    - then `send-keys Enter` after a short delay, calibrated per agent, so the prompt is submitted rather than left in the input box
    - refuse panes that are not tracked agents unless `--force`, so an agent can't type commands into a shell
- [x] `simul read <target> [--lines N]`: return the pane's recent output via `capture-pane`.
- [x] Targets accept a pane ID or `session:window`. Workspace names come in Phase 2.

### Agent skill

- [x] `simul install-skill [claude | kiro]` installs a skill that teaches agents to use `wait`, `send`, and `read`, including a delegate-a-task workflow: start a worker, send a prompt, wait, read the result.
- [x] Test the skill from a Claude session with its sandbox on. If the sandbox blocks the daemon's socket, document the setting that lets it through. (On macOS it needs no setting.)

### Fixtures and docs

- [x] `fixtures/README.md`: the fixture format (hooks, screens, sessions), how to record one, and which tests replay it (`src/hook/claude.rs`, `src/hook/kiro.rs`, `src/daemon/state.rs`, `tests/daemon.rs`).
- [x] `docs/agent-api.md`.

Done when: a lead Claude session, using only the skill, sends a prompt to a worker agent in an existing pane, waits for it to finish, and reads its result; bench numbers are within budget.

---

## Phase 2: Workspaces

Goal: one command goes from an idea to an agent working in an isolated worktree, and one command merges and cleans up (from workmux, Overseer, and agent-manager).

### Decide first: integrate or build

- [x] Decided 2026-12-03: build workspaces in simul, without a workmux trial.

### Config

```toml
[workspaces]
dir = "{project}__worktrees"        # sibling of the repo
base = "main"
branch_names = "slug"               # "slug" (default) or "command"
branch_name_command = "claude -p"   # used when branch_names = "command"; falls back to a slug

[workspaces.files]
copy = [".env*"]
symlink = ["node_modules", ".pnpm-store"]

[workspaces.hooks]
post_create = ["pnpm install"]
pre_merge = ["just check"]

[[workspaces.layout]]               # default layout: agent plus shell
command = "{agent}"
focus = true

[[workspaces.layout]]
command = "{shell}"
split = "horizontal"
size = 30

[workspaces.layouts.web]            # named layout, used with --layout web
panes = [
  { command = "{agent}", focus = true },
  { command = "pnpm dev", split = "horizontal", size = 20 },
]

[agents.claude]
command = "claude"

[agents.kiro]
command = "kiro-cli"
```

### Commands

- [ ] `simul new [<branch>] [--repo PATH] [--agent NAME] [--layout NAME] [--prompt TEXT | --prompt-file PATH] [--base REF]`
    - with no branch, use a slug of the prompt (or `branch_name_command`, with a timeout and a slug fallback)
    - `git worktree add`, copy and symlink files (globs allowed), run `post_create` hooks
    - create the tmux window and panes from the layout
    - wait for the agent to be `idle`, then deliver the prompt with `simul send`; time out with a clear error
    - record workspace metadata (repo, branch, base, worktree, window, agent) in simul's state directory
- [ ] `simul merge [<workspace>]`: run `pre_merge` hooks, rebase onto base if needed, fast-forward base, then clean up. Never push; print the push command.
- [ ] `simul clean [<workspace> | --merged] [--force]`
    - `--merged` uses `git merge-base --is-ancestor <branch> <base>`
    - refuses dirty worktrees or unmerged commits unless `--force`
    - kills the window, removes the worktree, optionally deletes the branch
    - touches only workspaces in its own metadata
- [ ] Targets for `wait`, `send`, and `read` accept workspace names.
- [ ] `simul ls`: add workspace and branch columns.

### Sidebar

- [ ] Group by repo, then workspace, then pane, collapsible like sessions today.
- [ ] Clicking a workspace jumps to its window; a key opens it in your editor.

Done when: `simul new --prompt "..."` lands a named workspace with an agent working in it, and `simul merge` or `simul clean --merged` leaves no trace, without ever deleting uncommitted work.

Risks:

- Prompt timing: gate on `idle`, with a timeout and a clear error.
- Path or branch collisions: refuse unless `--reuse` is given.

---

## Phase 3: Review

Goal: review an agent's work and send precise feedback without leaving tmux (from agent-manager, Orca, and Rex's review plugins).

- [ ] `simul review [<workspace> | --pane ID]` opens a ratatui view in a tmux popup (`display-popup -E`).
- [ ] Left side: changed files. Right side: hunks from `git diff <base>...HEAD` plus uncommitted changes. No syntax highlighting in the first version; add syntect and a full-file toggle only if they are missed.
- [ ] Keys: move between files and hunks, `c` to comment on a line or range, `d` to delete a comment, `s` to send.
- [ ] Sending formats all comments as one prompt and delivers it with `simul send`:
    ```
    Review feedback:
    - src/auth.rs:42: this unwrap can panic on an empty token
    - src/auth.rs:88: add a test for the expired case
    ```
- [ ] `simul review --ci [<workspace>]`: fetch the failing run for the branch with `gh run list --branch <branch>` and `gh run view --log-failed`, trim the log, and send it as one prompt (from Orca).
- [ ] From the sidebar: a key on a `done` agent opens review for its workspace.
- [ ] `docs/review.md`.

Done when: review comments and CI failures arrive as one well-formed prompt in Claude and Kiro.

---

## Phase 4: Detection (ongoing)

Goal: more agents show accurate states, without false positives and without new per-pane polling.

### Config-defined agents

- [ ] Add one data-driven variant to `enum Agent` (`src/protocol.rs`) for agents defined in config. The existing per-agent code (`matches_process`, `classify_screen` in `src/hook/`) stays a closed enum for built-in agents.
    ```toml
    [agents.aider]
    process = ["aider"]
    working = ["..."]       # screen patterns, matched on the bottom of the pane
    blocked = ["..."]
    idle = ["..."]
    ```
- [ ] Only panes whose process matches an entry are tracked. No "working while output changes" fallback for arbitrary panes; `[panes] runs` (OSC 133) already covers plain commands.
- [ ] Screen checks for these agents follow the existing scrape rules (`needs_scrape`), not a new poll loop. Bench before landing.

### Adding a built-in agent

For each agent you actually adopt (Codex, OpenCode, Gemini CLI, or others):

- [ ] Research its hooks, plugins, notifications, or session logs.
- [ ] Record fixtures from a real session for each state it can reach.
- [ ] Implement it, falling back to screen signatures where there is no hook.
- [ ] Document the verified version in `fixtures/CALIBRATION.md`.

### Kiro

- [ ] Verify the V3 hooks against a live session at work; update `CALIBRATION.md` with sanitized results.

### Setup

- [ ] `simul install-hooks --all` installs hooks for every supported agent found on PATH and reports what it did.
- [ ] `doctor` warns when an agent's installed version is newer than its last calibrated version.

### Upstream ideas

- [ ] A script (`scripts/upstream-log.sh <owner/repo> <since-sha> [pathspec...]`) that lists new commits in a repo's detection code, run on demand for agents you use. No scheduled workflow.
- [ ] Watch item: if agents you use start emitting Rex's status escape sequence (OSC 7501), find a way to read it without `pipe-pane`.

Done when (each agent): fixtures cover every state, `CALIBRATION.md` names the verified version, and bench numbers are within budget.

---

## Phase 5: Extras

- [ ] Peek: a sidebar key opens a popup with the last lines of an agent's pane (via `simul read`), with a toggle between the agent and shell panes (from Overseer), without switching windows.
- [ ] Scheduled prompts: document a crontab line that runs `simul new --tmux-socket ... --prompt-file ...`. The daemon dies with tmux, so it does not run schedules itself.
- [ ] Usage tracking (research first): find out which limits and reset times each agent writes locally (`src/claude_metrics.rs` already reads Claude transcripts). Build it only if the data is there.

---

## Cross-cutting

### Testing

- Fixture tests run in CI on every push to `main` (already true).
- Integration tests against an isolated tmux server (`tests/common`): `send`, `wait`, `read`, `new`, `merge`, `clean`, and review send.
- `scripts/bench-all.sh` idle and busy runs before each minor release, compared with the previous release.
- A manual WSL checklist before each minor release: TPM install, toast notifications, a full `new` to `merge` cycle, and review.

### Compatibility

- Version the event schema (`schema_version`) and refuse mismatched clients with a clear error.
- `doctor` detects unknown or outdated config keys and says what to change. Config does not reject unknown keys today, so they are silently ignored.

### Documentation

- README sections per phase, plus `docs/agent-api.md`, `docs/workspaces.md`, and `docs/review.md`.

### Releases

- One minor version per phase, cut with `scripts/bump-version.sh`; patch releases for detection fixes as agents change.

---

## Open questions

1. Which agents do you use day to day besides Claude and Kiro? That sets the Phase 4 order.
