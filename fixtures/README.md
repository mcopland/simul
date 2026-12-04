# Fixtures

Fixtures are recorded agent output that the tests replay. No agent is supported without fixtures from a real session of a version you run. `CALIBRATION.md` records what each recording showed and which version made it.

## Layout

```
fixtures/
  CALIBRATION.md              results of each recording, and the version
  <agent>/hooks/<Event>.json  one hook payload per event
  <agent>/session.jsonl       a whole session, in order, as shim envelopes
  <agent>/screens/<name>.txt  capture-pane output for each screen signature
  claude/sessions/<pid>.json  Claude's live session files
  claude/transcript.jsonl     a Claude transcript
```

## Formats

### Hook payloads

`<agent>/hooks/<Event>.json` is the JSON the agent writes to a hook's stdin for one event. The file name is the event name. If one event has variants, a suffix names the variant: `Notification-permission_prompt.json` and `Notification-idle_prompt.json`.

### Sessions

`<agent>/session.jsonl` holds one envelope per line, in the order the hooks fired. An envelope is what `simul hook` sends to the daemon:

```json
{"agent":"claude","event":"Stop","pane":"%0","tmux":"/tmp/tmux-1000/default,73907,0","payload":{...}}
```

### Screens

`<agent>/screens/<name>.txt` is the output of `tmux capture-pane -p -t <pane>` while the agent shows one screen. The name says what the screen is, such as `approval`, `working`, or `idle`. Some screens exist to prove what must not match, such as `claude/screens/echoed-list-prompt.txt`.

### Live session files

`claude/sessions/<pid>.json` are copies of the files Claude keeps in `~/.claude/sessions/` while it runs.

## Record a fixture

1. Start a scratch tmux server, so the recording holds no other panes: `tmux -L record new-session`.
2. Start the agent with a settings file whose hooks append each payload to a file. For Claude, use `claude --settings <recorder.json>`.
3. Drive the agent through every state: a prompt, a tool approval, a denial, an interrupt, a question, an error, and an exit.
4. For each screen, run `tmux -L record capture-pane -p -t <pane> > fixtures/<agent>/screens/<name>.txt`.
5. Sanitize every file. Replace your home directory with `/home/user`. Replace project paths with `/home/user/src/scratch`. Remove tokens, names, and work content.
6. Record the agent version, the tmux version, the date, and the results in `CALIBRATION.md`.

Do not commit fixtures recorded on work machines. Record only the sanitized results in `CALIBRATION.md`.

## Tests that replay fixtures

| Test | Fixtures |
| --- | --- |
| `src/hook/claude.rs` (`parses_every_recorded_event`, `classifies_recorded_screens`) | `claude/hooks/`, `claude/screens/` |
| `src/hook/kiro.rs` (`classifies_fixture_screens`) | `kiro/hooks/`, `kiro/screens/` |
| `src/daemon/state.rs` (`replays_recorded_session`, `replays_kiro_session`) | `<agent>/session.jsonl`; each test compares the state after each event with a list |
| `src/claude_sessions.rs` | `claude/sessions/` |
| `src/claude_metrics.rs` | `claude/transcript.jsonl` |
| `tests/daemon.rs`, `tests/sidebar.rs` | hook payloads through `Harness::hook_fixture`, and screens through `Harness::fake_agent_pane` |

Each test names its fixture files. A new fixture file is not tested until a test names it.
