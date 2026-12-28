//! `ccx spawn`: start a named Claude Code session in a new iTerm tab, or in
//! this terminal with `--here` (ADR 0017).
//!
//! 1. Find the project: a name from `[spawn.projects]` or `spawn.roots`, a
//!    path, or the project of the current directory.
//! 2. Make the session name from `spawn.name`. The number is the count of
//!    the running sessions in the project plus 1, or the next free number.
//! 3. Write the `claude` arguments to a private plan file and open a tab
//!    that runs `ccx spawn --start <plan>`. That call uses the usual launch
//!    path.
//! 4. Wait until a session with that name runs.
//!
//! A lock keeps steps 2 to 4 together, so that two spawns never get the
//! same name.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::{self, Config, Result, Spawn};
use crate::env::Env;
use crate::handoff;
use crate::paths::{canonical, tilde};
use crate::usage;

/// How often ccx looks for the new session.
const POLL: Duration = Duration::from_millis(200);

/// Opens a tab in the current iTerm window, or a new window when there is
/// none, and types the first argument in its shell.
const OPEN_TAB: &str = r#"on run argv
  tell application "iTerm2"
    if (count of windows) is 0 then
      set newWindow to (create window with default profile)
      set newSession to current session of newWindow
    else
      tell current window
        set newTab to (create tab with default profile)
      end tell
      set newSession to current session of newTab
    end if
    tell newSession to write text (item 1 of argv)
  end tell
end run"#;

pub struct Args {
    pub project: Option<String>,
    pub prompt: Option<String>,
    pub here: bool,
    /// More `claude` arguments, after `--`.
    pub claude_args: Vec<String>,
}

/// What `main` does after `run`.
pub enum Next {
    /// The work is done.
    Done,
    /// Start `claude` in this process with these arguments.
    Launch(Vec<OsString>),
}

/// A project: the name for the session name, and its directory.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Project {
    name: String,
    dir: PathBuf,
}

pub fn run(env: &Env, args: Args) -> Result<Next> {
    let config = config::load(env)?;
    let home = config::home(env)?;
    let cwd = std::env::current_dir().map_err(|e| format!("cannot get the cwd: {e}"))?;
    let (project, start_dir) = find_project(&config.spawn, args.project.as_deref(), &cwd, home)?;
    let dry_run = env.get("CCX_DRY_RUN") == Some("1".as_ref());

    // The lock ends when this function returns.
    let _lock = if dry_run { None } else { Some(lock(home)?) };
    let sessions = running_sessions(&config);
    let name = session_name(&config.spawn, &project, &sessions)?;
    let argv = claude_argv(&config.spawn, &name, &args);

    if args.here {
        std::env::set_current_dir(&start_dir)
            .map_err(|e| format!("cannot use {}: {e}", start_dir.display()))?;
        // With CCX_DRY_RUN=1, the launch path prints the plan.
        return Ok(Next::Launch(argv.into_iter().map(OsString::from).collect()));
    }
    if dry_run {
        println!("name: {name}");
        println!("dir: {}", start_dir.display());
        println!("argv: {argv:?}");
        return Ok(Next::Done);
    }

    let plan = usage::state_dir(home)
        .join("spawn")
        .join(format!("{}.json", std::process::id()));
    let text = serde_json::to_string(&argv).expect("a list of strings always serializes");
    usage::write_private(&plan, text.as_bytes())?;
    let exe = std::env::current_exe().map_err(|e| format!("cannot find ccx: {e}"))?;
    if let Err(e) = open_tab(&shell_line(&start_dir, &exe, &plan)?) {
        let _ = fs::remove_file(&plan);
        return Err(e);
    }

    let timeout = config.spawn.start_timeout_secs;
    let Some(account) = wait_for(&config, &name, Duration::from_secs(timeout)) else {
        return Err(format!(
            "opened a tab for {name}, but the session did not start in {timeout} seconds; look at the tab, it can show a question or an error"
        ));
    };
    eprintln!(
        "ccx: started {name} in {} on account {account}",
        tilde(&start_dir, home)
    );
    println!("{name}");
    Ok(Next::Done)
}

/// Reads and removes a plan file. Returns the `claude` arguments in it.
pub fn take_plan(path: &Path) -> Result<Vec<OsString>> {
    let error = |e: &dyn std::fmt::Display| format!("cannot use {}: {e}", path.display());
    let text = fs::read(path).map_err(|e| error(&e))?;
    let argv: Vec<String> = serde_json::from_slice(&text).map_err(|e| error(&e))?;
    fs::remove_file(path).map_err(|e| error(&e))?;
    Ok(argv.into_iter().map(OsString::from).collect())
}

/// The project and the directory where the session starts. `wanted` is a
/// project name or a path. Without it, the session starts in the main
/// directory of the current project, also from a git worktree.
fn find_project(
    spawn: &Spawn,
    wanted: Option<&str>,
    cwd: &Path,
    home: &OsStr,
) -> Result<(Project, PathBuf)> {
    let Some(wanted) = wanted else {
        let project = project_of(cwd, spawn);
        let dir = project.dir.clone();
        return Ok((project, dir));
    };
    if let Some(dir) = spawn.projects.get(wanted) {
        if !dir.is_dir() {
            return Err(format!(
                "spawn.projects.{wanted}: {} is not a directory",
                dir.display()
            ));
        }
        let project = Project {
            name: wanted.to_string(),
            dir: dir.clone(),
        };
        return Ok((project, dir.clone()));
    }
    if wanted.contains('/') || matches!(wanted, "." | ".." | "~") {
        let dir = cwd.join(canonical(wanted, home));
        let dir = fs::canonicalize(&dir)
            .ok()
            .filter(|d| d.is_dir())
            .ok_or_else(|| format!("{} is not a directory", dir.display()))?;
        return Ok((project_of(&dir, spawn), dir));
    }
    let found = spawn
        .roots
        .iter()
        .map(|root| root.join(wanted))
        .find(|dir| !wanted.is_empty() && dir.is_dir());
    match found {
        Some(dir) => {
            let project = Project {
                name: wanted.to_string(),
                dir: dir.clone(),
            };
            Ok((project, dir))
        }
        None if spawn.roots.is_empty() => Err(format!(
            "unknown project `{wanted}`; set spawn.roots or spawn.projects in config.toml, or give a path such as ./{wanted}"
        )),
        None => {
            let roots: Vec<_> = spawn.roots.iter().map(|r| tilde(r, home)).collect();
            Err(format!(
                "unknown project `{wanted}`; it is not in spawn.projects or in {}",
                roots.join(", ")
            ))
        }
    }
}

/// The project that contains `dir`: the nearest parent that is in
/// `spawn.projects`, is a git repo or is directly in one of `spawn.roots`.
/// A git worktree is part of the project of its main repo. With no such
/// parent, `dir` is the project.
fn project_of(dir: &Path, spawn: &Spawn) -> Project {
    let named = |dir: &Path| {
        let name = spawn
            .projects
            .iter()
            .find(|(_, d)| same_dir(d, dir))
            .map(|(name, _)| name.clone());
        let base = dir.file_name().unwrap_or(OsStr::new("root"));
        Project {
            name: name.unwrap_or_else(|| base.to_string_lossy().into_owned()),
            dir: dir.to_path_buf(),
        }
    };
    for parent in dir.ancestors() {
        if spawn.projects.values().any(|d| same_dir(d, parent)) {
            return named(parent);
        }
        let git = parent.join(".git");
        if git.exists() {
            let main = main_repo(parent, &git).filter(|main| main.is_dir());
            return named(main.as_deref().unwrap_or(parent));
        }
        let in_root = |above: &Path| spawn.roots.iter().any(|root| same_dir(root, above));
        if parent.parent().is_some_and(in_root) {
            return named(parent);
        }
    }
    named(dir)
}

/// The main directory of the git worktree `dir`. In a worktree, `.git` is
/// a file with the line `gitdir: <main>/.git/worktrees/<name>`. `None` when
/// `dir` is not a worktree.
fn main_repo(dir: &Path, git: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(git).ok()?;
    let gitdir = dir.join(text.trim().strip_prefix("gitdir: ")?);
    let worktrees = gitdir.parent()?;
    if worktrees.file_name()? != "worktrees" {
        return None; // For example a submodule.
    }
    fs::canonicalize(worktrees.parent()?.parent()?).ok()
}

/// True when the two paths are the same directory after symlinks.
fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// The running sessions of all accounts, without `-p` runs.
fn running_sessions(config: &Config) -> Vec<Value> {
    config
        .accounts
        .iter()
        .flat_map(|account| handoff::running_sessions(&account.dir))
        .filter(|s| !text(s, "entrypoint").is_some_and(|e| e.starts_with("sdk")))
        .collect()
}

fn text<'a>(session: &'a Value, key: &str) -> Option<&'a str> {
    session.get(key).and_then(Value::as_str)
}

/// The name of the new session. The number starts at the count of the
/// sessions in the project plus 1. ccx adds 1 while a running session has
/// that name.
fn session_name(spawn: &Spawn, project: &Project, sessions: &[Value]) -> Result<String> {
    if spawn.name.contains("{host}") && spawn.host.is_none() {
        return Err(
            "spawn.name contains {host}; set spawn.host, for example in config.local.toml".into(),
        );
    }
    let host = spawn.host.as_deref().unwrap_or_default();
    let count = sessions
        .iter()
        .filter_map(|s| text(s, "cwd"))
        .filter(|cwd| same_dir(&project_of(Path::new(cwd), spawn).dir, &project.dir))
        .count();
    let used: BTreeSet<&str> = sessions.iter().filter_map(|s| text(s, "name")).collect();
    Ok((count + 1..)
        .map(|n| {
            // The project name comes last, so that ccx never replaces text in it.
            spawn
                .name
                .replace("{n}", &n.to_string())
                .replace("{host}", host)
                .replace("{project}", &project.name)
        })
        .find(|name| !used.contains(name.as_str()))
        .expect("the numbers do not end"))
}

/// The prompt comes just after the name. Thus a flag with many values,
/// such as `--allowedTools`, cannot take the prompt as a value.
fn claude_argv(spawn: &Spawn, name: &str, args: &Args) -> Vec<String> {
    let mut argv = spawn.args.clone();
    argv.extend(["-n".to_string(), name.to_string()]);
    argv.extend(args.prompt.clone());
    argv.extend(args.claude_args.iter().cloned());
    argv
}

/// The line that ccx types in the new tab. It is short, because a terminal
/// can cut a line that comes before the shell is ready.
fn shell_line(dir: &Path, exe: &Path, plan: &Path) -> Result<String> {
    Ok(format!(
        "cd {} && {} spawn --start {}",
        quote(dir)?,
        quote(exe)?,
        quote(plan)?
    ))
}

/// Quotes a path for zsh, bash and fish.
fn quote(path: &Path) -> Result<String> {
    let text = path
        .to_str()
        .filter(|text| !text.contains(char::is_control) && !text.contains('\\'))
        .ok_or_else(|| {
            format!(
                "cannot use the path {} in a shell command",
                path.to_string_lossy().escape_debug()
            )
        })?;
    Ok(format!("'{}'", text.replace('\'', r"'\''")))
}

fn open_tab(line: &str) -> Result<()> {
    let out = Command::new("osascript")
        .args(["-e", OPEN_TAB, line])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => {
                "ccx can open a tab only in iTerm on macOS; use `ccx spawn --here`".to_string()
            }
            _ => format!("cannot run osascript: {e}"),
        })?;
    if out.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&out.stderr);
    let why = why.trim();
    // -1743: macOS does not let this app control iTerm.
    let hint = if why.contains("-1743") {
        "; permit it in System Settings > Privacy & Security > Automation"
    } else {
        "; or use `ccx spawn --here`"
    };
    Err(format!("cannot open an iTerm tab: {why}{hint}"))
}

/// Waits until a session with `name` runs. Returns the name of its account.
fn wait_for(config: &Config, name: &str, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let found = config.accounts.iter().find(|account| {
            handoff::running_pid(&account.dir, |s| text(s, "name") == Some(name)).is_some()
        });
        if let Some(account) = found {
            return Some(account.name.clone());
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

/// Takes `~/.local/state/ccx/spawn.lock`. It waits for a different spawn.
fn lock(home: &OsStr) -> Result<fs::File> {
    let dir = usage::state_dir(home);
    let path = dir.join("spawn.lock");
    let error = |e: std::io::Error| format!("cannot lock {}: {e}", path.display());
    usage::make_private_dir(&dir).map_err(error)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(error)?;
    file.lock().map_err(error)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spawn(root: &Path) -> Spawn {
        Spawn {
            name: "{project}-{n}-{host}".into(),
            host: Some("mac-mini".into()),
            roots: vec![root.join("projects")],
            projects: [("angel".to_string(), root.join("angel-studios"))].into(),
            ..Spawn::default()
        }
    }

    fn project(name: &str, dir: PathBuf) -> Project {
        Project {
            name: name.into(),
            dir,
        }
    }

    /// A temp dir with a repo, a worktree, a plain project and a project
    /// that has a different name in the config.
    fn tree() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in [
            "projects/thoth/.git/worktrees/fix",
            "projects/thoth/src",
            "projects/plain/a/b",
            "angel-studios/notes",
            "angel-studios/api/.git",
            "wt/fix/src",
            "other",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let gitdir = root.join("projects/thoth/.git/worktrees/fix");
        fs::write(
            root.join("wt/fix/.git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        (tmp, root)
    }

    #[test]
    fn project_of_finds_the_nearest_project() {
        let (_tmp, root) = tree();
        let spawn = spawn(&root);
        for (dir, name, want) in [
            ("projects/thoth/src", "thoth", "projects/thoth"),
            ("wt/fix/src", "thoth", "projects/thoth"),
            ("projects/plain/a/b", "plain", "projects/plain"),
            ("angel-studios/notes", "angel", "angel-studios"),
            ("angel-studios/api", "api", "angel-studios/api"),
            ("other", "other", "other"),
        ] {
            assert_eq!(
                project_of(&root.join(dir), &spawn),
                project(name, root.join(want)),
                "{dir}"
            );
        }
    }

    #[test]
    fn a_submodule_is_not_a_worktree() {
        let (_tmp, root) = tree();
        let sub = root.join("projects/thoth/sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();
        assert_eq!(project_of(&sub, &spawn(&root)).name, "sub");
    }

    #[test]
    fn find_project_uses_the_config_then_the_roots_then_a_path() {
        let (_tmp, root) = tree();
        let spawn = spawn(&root);
        let home = root.as_os_str();
        let find = |wanted: Option<&str>, cwd: &str| {
            find_project(&spawn, wanted, &root.join(cwd), home).map(|(p, dir)| (p.name, dir))
        };
        let ok = |name: &str, dir: &str| Ok((name.to_string(), root.join(dir)));
        assert_eq!(find(Some("angel"), "other"), ok("angel", "angel-studios"));
        assert_eq!(find(Some("thoth"), "other"), ok("thoth", "projects/thoth"));
        assert_eq!(find(None, "wt/fix/src"), ok("thoth", "projects/thoth"));
        // A path starts the session in that directory.
        assert_eq!(find(Some("."), "wt/fix"), ok("thoth", "wt/fix"));
        assert_eq!(find(Some("~/wt/fix"), "other"), ok("thoth", "wt/fix"));
        let err = find(Some("nope"), "other").unwrap_err();
        assert!(err.contains("unknown project `nope`"), "{err}");
        assert!(err.contains("~/projects"), "{err}");
        assert!(find(Some("./nope"), "other").is_err());
        assert!(find(Some(""), "other").is_err());
    }

    #[test]
    fn the_number_is_the_count_plus_1_or_the_next_free_number() {
        let (_tmp, root) = tree();
        let spawn = spawn(&root);
        let thoth = project("thoth", root.join("projects/thoth"));
        let session = |name: &str, cwd: &str| json!({"name": name, "cwd": root.join(cwd)});
        let name = |sessions: &[Value]| session_name(&spawn, &thoth, sessions).unwrap();
        assert_eq!(name(&[]), "thoth-1-mac-mini");
        let one = session("thoth-1-mac-mini", "projects/thoth");
        let two = session("thoth-2-mac-mini", "wt/fix/src");
        let other = session("plain-1-mac-mini", "projects/plain");
        assert_eq!(name(&[one.clone(), other]), "thoth-2-mac-mini");
        assert_eq!(name(&[one, two.clone()]), "thoth-3-mac-mini");
        // Session 1 stopped. The count gives 2, but session 2 still runs.
        assert_eq!(name(&[two]), "thoth-3-mac-mini");
        // A name in a different format counts.
        let old = session("thoth-mac-mini-1", "projects/thoth");
        assert_eq!(name(&[old]), "thoth-2-mac-mini");
    }

    #[test]
    fn a_name_with_host_needs_the_host() {
        let (_tmp, root) = tree();
        let spawn = Spawn {
            host: None,
            ..spawn(&root)
        };
        let err = session_name(&spawn, &project("x", root), &[]).unwrap_err();
        assert!(err.contains("set spawn.host"), "{err}");
    }

    #[test]
    fn quote_is_safe_for_shells() {
        let q = |text: &str| quote(Path::new(text));
        assert_eq!(q("/a b/$(x)").unwrap(), "'/a b/$(x)'");
        assert_eq!(q("/it's").unwrap(), r"'/it'\''s'");
        assert!(q("/a\nb").is_err());
        assert!(q("/a\\b").is_err());
    }
}
