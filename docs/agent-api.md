# Agent API

Scripts, cron jobs, and other agents can drive simul with five commands: `watch`, `wait`, `send`, `read`, and `ls`. An agent learns them from the skill that `simul install-skill` installs.

## Reach the daemon

Each tmux server has its own daemon. A command finds its daemon in this order:

1. `$SIMUL_SOCKET`, the daemon socket itself.
2. `--tmux-socket PATH`, the tmux server socket. The flag goes before or after the subcommand.
3. `$TMUX`, set inside tmux.
4. The default tmux server, from `tmux display-message -p '#{socket_path}'`.

From cron or a script outside tmux, pass the tmux socket:

```sh
simul --tmux-socket /tmp/tmux-501/default ls
```

`send` and `read` also run tmux, and they use the same tmux server. A command refuses `--tmux-socket` while `$SIMUL_SOCKET` is set, because the two could name different servers.

## Targets

`wait`, `send`, and `read` take a target:

- A pane id, such as `%12`. The pane must exist. It can be a shell or an agent.
- `session:window`, where the window is an index or a name, such as `work:2` or `work:api`. An all-digit window name works if no window has that index. This picks the window's only agent. If the window has no agent and one pane, it picks that pane. Otherwise the command fails and lists the pane ids.

## watch

```sh
simul watch [--json]
```

`watch` prints one line per tracked agent, then one line per change, until you stop it. With `--json`, each line is one JSON object:

```json
{
    "schema_version": 1,
    "ts": "2026-12-04T08:36:00.123Z",
    "event": "change",
    "pane": "%12",
    "session": "me",
    "window": "2:api",
    "workspace": null,
    "agent": "claude",
    "state": "blocked",
    "prev_state": "working",
    "since": "2026-12-04T08:36:00.120Z"
}
```

| Field | Meaning |
| --- | --- |
| `schema_version` | Goes up when a field changes meaning or goes away. New fields do not change it. |
| `ts` | When the daemon sent the status, in UTC. |
| `event` | `snapshot` for each agent tracked when `watch` started; `change` for a new state or a newly tracked agent; `removed` when the agent exited or its pane closed. |
| `window` | `index:name`. |
| `workspace` | Always `null`. Workspaces come in a later version. |
| `state` | `working`, `blocked`, `asking`, `done`, `failed`, `idle`, or `unknown`. `null` for `removed`. |
| `prev_state` | The state before; `null` for a `snapshot` and for a newly tracked agent. |
| `since` | When the agent entered `state`. |

A `change` can have `state` equal to `prev_state`. That means the agent left the state and came back between two statuses that `watch` read.

If the daemon restarts, for example after an update, `watch` reconnects for up to 5 seconds. It prints only the changes since the last status it read. A restarted daemon keeps each agent's state and `since`, so the restart itself prints nothing. After a crash, the daemon saved nothing. Then each agent changes to `unknown` until the daemon reads its state again.

## wait

```sh
simul wait <target> --state <state>[,<state>...] [--timeout <duration>]
```

`wait` blocks until the agent is in one of the states, then prints that state. If the agent is already in one, `wait` returns at once. The states are `working`, `blocked`, `asking`, `done`, `failed`, and `idle`. A duration is `500ms`, `90s`, `30m`, `2h`, or a number of seconds. Without `--timeout`, `wait` waits until the state comes.

If the target is a pane id with no agent yet, `wait` waits for an agent to start there. If the daemon restarts, `wait` reconnects and goes on waiting. It treats an agent that the new daemon does not list yet as not tracked, not as exited.

| Exit code | Meaning                                       |
| --------- | --------------------------------------------- |
| 0         | The agent reached one of the states.          |
| 1         | An error, such as an unknown target or state. |
| 3         | The pane closed, or its agent exited.         |
| 124       | The timeout passed.                           |

The error message names the pane and the last state seen.

## send

```sh
simul send <target> <text>
simul send <target> --file <path>
simul send <target> --file -
```

`send` types the prompt into the pane and presses Enter:

1. It loads the prompt into a tmux buffer and pastes it with `paste-buffer -p`. An agent that turned on bracketed paste gets a multi-line prompt as one message.
2. It waits for the agent's submit delay (`Agent::submit_delay`), then sends Enter.
3. It waits until the agent enters a new state other than `idle` or `unknown`, which shows that the agent took the prompt.

`send` trims trailing blank lines from the prompt. `--file -` reads the prompt from stdin.

`send` refuses these panes:

- The pane that `send` runs in (`$TMUX_PANE`), if it is on the target's tmux server. `--force` does not change this.
- A pane that is not a tracked agent. A shell would run the text as a command. `--force` sends anyway.
- An agent in `blocked` or `asking`. Keys typed there pick answers. `--force` sends anyway.

| Option                         | Effect                                       |
| ------------------------------ | -------------------------------------------- |
| `--no-confirm`                 | Return after Enter, without step 3.          |
| `--confirm-timeout <duration>` | How long step 3 waits. The default is `15s`. |

Step 3 is skipped for an agent that is already `working`, and for a pane that is not an agent.

| Exit code | Meaning |
| --- | --- |
| 0 | The agent took the prompt. |
| 1 | An error, or a refused pane. |
| 3 | The agent exited, or the pane closed, before it took the prompt. |
| 124 | The agent did not start within `--confirm-timeout`. The prompt may still be in its input box. |

## read

```sh
simul read <target> [--lines N]
```

`read` prints the last `N` lines of the pane, 50 by default, with scrollback. It drops trailing spaces and the blank rows below the last line of output. `read` works on any pane.

## Delegate a task

A lead agent can start a worker, give it a task, and read the result:

```sh
pane=$(tmux split-window -d -P -F '#{pane_id}' claude)
simul wait "$pane" --state idle --timeout 60s
simul send "$pane" --file task.md
simul wait "$pane" --state done,idle,failed,blocked,asking --timeout 30m
simul read "$pane" --lines 100
```

## The agent skill

```sh
simul install-skill [claude | kiro]
simul uninstall-skill [claude | kiro]
```

`install-skill` writes `skills/simul/SKILL.md` into the agent's config directory: `$CLAUDE_CONFIG_DIR` or `~/.claude` for Claude, and `$KIRO_HOME` or `~/.kiro` for Kiro. Both agents read the same skill format. Without an agent name, it installs for each agent whose config directory exists.

The skill names the simul binary by its absolute path, because the TPM install does not put simul on `PATH`. After you move or update the binary, run `install-skill` again. `simul doctor` reports a skill that is out of date.

`install-skill` refuses to replace a `SKILL.md` that simul did not write.

Kiro support for the skill comes from the [Kiro docs](https://kiro.dev/docs/skills/) and is not tested against a live session.

## Claude's sandbox

With Claude's sandbox on, the agent's commands must reach two Unix sockets: the simul daemon socket and the tmux server socket. On macOS, Claude Code's sandbox lets them through with no extra setting. A lead session in auto mode ran the delegate workflow above on 2026-12-06, with Claude Code 2.1.337 and tmux 3.8. Linux is not tested.
