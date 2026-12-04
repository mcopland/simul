---
name: simul
description: Drive other coding agents (Claude Code, Kiro) running in tmux panes with simul. Use to delegate a task to another agent, check what an agent is doing, send it a prompt, wait for it to finish, or read its output.
---

<!-- simul-managed: `simul install-skill` writes this file. Edits are lost when it runs again. -->

# simul: drive agents in tmux panes

simul tracks coding agents in tmux and reports each one's state. The commands below run the simul binary at `{{simul}}`.

States: `working`, `blocked` (waits for a permission prompt), `asking` (asked the user a question), `done` (finished a turn, not yet viewed), `failed` (the turn ended in an error), `idle` (waits for a prompt).

## Targets

A target is a pane id such as `%12`, or `session:window` such as `work:2` or `work:api`. A `session:window` target picks the window's only agent. If the window has more than one agent, use a pane id.

## Commands

List agents, with their pane ids and states:

```sh
{{simul}} ls
{{simul}} ls --json
```

Wait until an agent reaches a state, then print that state:

```sh
{{simul}} wait %12 --state done,idle,failed --timeout 30m
```

- Exit 0: the agent reached a listed state. If it is already in one, `wait` returns at once.
- Exit 124: the timeout passed.
- Exit 3: the pane closed, or its agent exited.

Send a prompt and press Enter:

```sh
{{simul}} send %12 "Fix the failing test in src/auth.rs"
{{simul}} send %12 --file prompt.md
printf '%s\n' "line one" "line two" | {{simul}} send %12 --file -
```

- `send` delivers a multi-line prompt as one message.
- `send` returns after the agent starts working. If the agent does not start within 15 seconds, it exits 124.
- `send` refuses panes that are not agents, agents in `blocked` or `asking`, and your own pane.

Read the last lines of a pane, scrollback included:

```sh
{{simul}} read %12 --lines 80
```

Print one line per state change, until interrupted:

```sh
{{simul}} watch --json
```

## Delegate a task to another agent

1. Start a worker in a new pane, and keep its pane id:

    ```sh
    pane=$(tmux split-window -d -P -F '#{pane_id}' claude)
    ```

2. Wait for the worker to start:

    ```sh
    {{simul}} wait "$pane" --state idle --timeout 60s
    ```

3. Send the task. Give the worker all the context it needs, because it cannot see your conversation:

    ```sh
    {{simul}} send "$pane" --file task.md
    ```

4. Wait for the worker to finish:

    ```sh
    {{simul}} wait "$pane" --state done,idle,failed,blocked,asking --timeout 30m
    ```

5. Read the result:

    ```sh
    {{simul}} read "$pane" --lines 100
    ```

If step 4 prints `blocked` or `asking`, the worker needs an answer. Read its pane and tell the user. Do not answer permission prompts for the worker.

To use an agent that already runs, find its pane id with `{{simul}} ls`, then start at step 3.

## Rules

- Never use `send --force` to type into a shell pane unless the user asked for it. A shell runs the text as a command.
- Never send a prompt to a pane the user is typing in.
- If a command fails, report its error message to the user.
