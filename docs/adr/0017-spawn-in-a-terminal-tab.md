# 0017. `ccx spawn` starts a named session in a terminal tab

- **Status:** Accepted
- **Date:** 2026-12-28
- **Issue:** #78

## Context

A user who runs many sessions gives each session a name with a project and a number, for example `thoth-3-mac-mini`. By hand, the user must count the running sessions and type the flags. The names on one machine already had two formats.

The user also wants to tell Claude Code to start a session. An interactive session needs a terminal, and the Bash tool of Claude Code does not have one.

## Decision

- A new command `ccx spawn` calculates the name and starts the session. The rule is in ccx and not in a skill, so that the user and Claude Code always get the same result.
- Spawn opens a tab in iTerm with `osascript`. Other systems use `--here`. We did not select `claude --bg`, because the user wants to see the session and type in it immediately.
- The number is the count of the running sessions in the project plus 1, or the next number that is not in use. ccx gets the sessions from the `sessions/<pid>.json` files of all accounts ([ADR 0006](0006-m0-session-file-layout.md)). It does not count sessions whose `entrypoint` starts with `sdk` (`claude -p`).
- Spawn writes the `claude` arguments to a plan file at mode 0600 in `~/.local/state/ccx/spawn/`. It types only `cd <dir> && ccx spawn --start <plan>`. A terminal can cut a line of more than 1024 characters that comes before the shell is ready, and a prompt can contain each character. ccx removes the plan file when it reads it.
- Spawn waits until a session with the new name runs. A lock file, `~/.local/state/ccx/spawn.lock`, covers the count and the wait. Thus two spawns at the same time get two names.
- ccx has no default `claude` flags for spawn. A flag such as `--dangerously-skip-permissions` is a decision of the user, in `spawn.args`.

## Consequences

- `spawn` is a reserved first word. To send it to `claude` as a prompt, use `ccx -- spawn`.
- The new tab has the environment of a new shell. It does not get the variables of the session that called spawn, such as `CCX_DEPTH`.
- With `--here`, the lock ends when `claude` starts. A spawn at the same moment can get the same name.
- An older ccx refuses a config that has a `[spawn]` table.
