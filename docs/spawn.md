# Start a named session in a new tab

`ccx spawn` opens a new iTerm tab and starts `claude` there with a session name such as `thoth-3-laptop`. You can use it in a terminal. Claude Code can also use it to start a session for you.

```sh
ccx spawn thoth                       # Start a session in the project thoth.
ccx spawn thoth "Fix issue 12"        # Give the session a first prompt.
ccx spawn thoth -- --model opus       # Send more arguments to claude.
ccx spawn                             # Use the current project.
ccx spawn thoth --here                # Use this terminal. Do not open a tab.
CCX_DRY_RUN=1 ccx spawn thoth         # Show the name, the directory and the arguments. Start nothing.
```

When the session runs, spawn prints its name on stdout. ccx selects the account as for `ccx` with no `@name` ([Automatic selection](launch.md#automatic-selection)).

## Set up

Add a `[spawn]` table to `config.toml`:

```toml
[spawn]
args = ["--model", "opus"]
name = "{project}-{n}-{host}"
roots = ["~/projects"]

[spawn.projects]
work = "~/work/main-repo"
```

Set `host` in `config.local.toml`, so that each machine has its own value:

```toml
[spawn]
host = "laptop"
```

ccx adds only the `claude` flags in `args`. If you add `--dangerously-skip-permissions`, each spawned session runs all tools with no permission prompt. [Configuration](configuration.md) has all the keys.

## The project

1. A name in `[spawn.projects]` gives that directory.
2. Other names give the directory with that name in one of the `roots`.
3. A path, such as `.` or `~/work/api`, starts the session in that directory.
4. With no project, the session starts in the main directory of the current project.

For a path or the current directory, the project is the nearest parent directory that is in `[spawn.projects]`, is a git repository or is directly in one of the `roots`. A git worktree is part of the project of its main repository.

## The number

`{n}` is the number of running sessions in the project plus 1. ccx counts the sessions of all accounts, also in the worktrees of the project. It does not count stopped sessions or `claude -p` runs. If a running session has the new name, ccx takes the next free number. For example, when only `thoth-2-laptop` runs, the next name is `thoth-3-laptop`.

## Problems

- **`ccx can open a tab only in iTerm on macOS`:** use `--here`.
- **`permit it in System Settings`:** macOS does not let your terminal app control iTerm. Permit it in System Settings > Privacy & Security > Automation.
- **`the session did not start`:** look at the new tab. It can show a question, for example from the trust prompt of a new directory, or an error. To wait longer, set `start_timeout_secs`.
