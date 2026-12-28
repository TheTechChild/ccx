//! End-to-end tests for `ccx spawn`. Each test uses a temp HOME with two
//! account directories. `testdata/fakebin/osascript` runs the typed line,
//! and `testdata/fakebin/claude` writes a session file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

const CCX: &str = env!("CARGO_BIN_EXE_ccx");

const CONFIG: &str = r#"
[accounts.main]
dir = "~/.claude"

[accounts.angel2]
dir = "~/.claude-angel2"

[spawn]
args = ["--dangerously-skip-permissions"]
name = "{project}-{n}-{host}"
roots = ["~/projects"]
start_timeout_secs = 20
"#;

const OVERLAY: &str = "[spawn]\nhost = \"mac-mini\"\n";

struct Fixture {
    _tmp: tempfile::TempDir,
    /// The physical path of the temp HOME.
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("temp HOME");
        let home = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(home.join(".config/ccx")).unwrap();
        fs::write(home.join(".config/ccx/config.toml"), CONFIG).unwrap();
        fs::write(home.join(".config/ccx/config.local.toml"), OVERLAY).unwrap();
        fs::create_dir_all(home.join("projects/thoth/.git")).unwrap();
        fs::create_dir_all(home.join("projects/it's here")).unwrap();
        Fixture { _tmp: tmp, home }
    }

    fn ccx(&self, args: &[&str]) -> Command {
        let fakebin = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/fakebin");
        let mut cmd = Command::new(CCX);
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", format!("{}:/usr/bin:/bin", fakebin.display()))
            .env("CCX_NO_REFRESH", "1")
            .env("FAKE_CLAUDE_LOG", self.home.join("claude.log"))
            .env("FAKE_OSASCRIPT_LOG", self.home.join("osascript.log"))
            .env("FAKE_SESSION_PID", std::process::id().to_string())
            .current_dir(&self.home);
        cmd
    }

    /// Writes a session file. The pid must be a live process.
    fn session(&self, account: &str, pid: u32, name: &str, cwd: &str, entrypoint: &str) {
        let dir = self.home.join(account).join("sessions");
        fs::create_dir_all(&dir).unwrap();
        let value = json!({
            "pid": pid, "name": name, "cwd": self.home.join(cwd), "entrypoint": entrypoint,
        });
        fs::write(dir.join(format!("{pid}.json")), value.to_string()).unwrap();
    }

    /// The calls of the fake `claude`.
    fn calls(&self) -> Vec<Value> {
        fs::read_to_string(self.home.join("claude.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn plans(&self) -> usize {
        fs::read_dir(self.home.join(".local/state/ccx/spawn")).map_or(0, Iterator::count)
    }
}

fn ok(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    String::from_utf8(out.stdout).unwrap()
}

fn fail(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(!out.status.success(), "ccx must fail");
    stderr(&out)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn spawn_starts_the_third_session_of_a_project() {
    let fx = Fixture::new();
    let parent = std::os::unix::process::parent_id();
    fx.session(".claude", 1, "thoth-1-mac-mini", "projects/thoth", "cli");
    fx.session(".claude-angel2", parent, "x", "projects/thoth/src", "cli");
    // These do not count: a stopped session, a `-p` run, another project.
    fx.session(".claude", 999_999_999, "a", "projects/thoth", "cli");
    fx.session(".claude-angel2", 1, "b", "projects/it's here", "cli");

    let out = ok(&mut fx.ccx(&["spawn", "thoth"]));
    assert_eq!(out, "thoth-3-mac-mini\n");
    let calls = fx.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]["argv"],
        json!(["--dangerously-skip-permissions", "-n", "thoth-3-mac-mini"])
    );
    let dir = fx.home.join("projects/thoth");
    assert_eq!(calls[0]["cwd"], json!(dir));
    assert_eq!(calls[0]["env"]["PWD"], json!(dir));
    assert_eq!(fx.plans(), 0, "ccx removes the plan file");
}

#[test]
fn print_runs_do_not_count() {
    let fx = Fixture::new();
    fx.session(".claude", 1, "p", "projects/thoth", "sdk-cli");
    let out = ok(fx.ccx(&["spawn", "thoth"]).env("CCX_DRY_RUN", "1"));
    assert!(out.starts_with("name: thoth-1-mac-mini\n"), "{out}");
}

#[test]
fn a_long_prompt_gets_to_claude_unchanged() {
    let fx = Fixture::new();
    let prompt = format!(
        "Fix \"it\", don't\n\tstop: $(id) `id` \\ {}",
        "é".repeat(3000)
    );
    ok(&mut fx.ccx(&["spawn", "it's here", &prompt, "--", "--model", "opus"]));
    assert_eq!(
        fx.calls()[0]["argv"],
        json!([
            "--dangerously-skip-permissions",
            "-n",
            "it's here-1-mac-mini",
            prompt,
            "--model",
            "opus"
        ])
    );
    let typed = fs::read_to_string(fx.home.join("osascript.log")).unwrap();
    assert!(typed.len() < 1000 && !typed.contains("Fix"), "{typed}");
}

#[test]
fn two_spawns_at_the_same_time_get_two_names() {
    let fx = Fixture::new();
    let mut first = fx.ccx(&["spawn", "thoth"]);
    let mut second = fx.ccx(&["spawn", "thoth"]);
    second.env(
        "FAKE_SESSION_PID",
        std::os::unix::process::parent_id().to_string(),
    );
    let mut names = std::thread::scope(|scope| {
        let a = scope.spawn(|| ok(&mut first));
        let b = scope.spawn(|| ok(&mut second));
        [a.join().unwrap(), b.join().unwrap()]
    });
    names.sort();
    assert_eq!(names, ["thoth-1-mac-mini\n", "thoth-2-mac-mini\n"]);
}

#[test]
fn here_starts_claude_in_this_terminal() {
    let fx = Fixture::new();
    let out = ok(&mut fx.ccx(&["spawn", "thoth", "hello", "--here"]));
    let call: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        call["argv"],
        json!([
            "--dangerously-skip-permissions",
            "-n",
            "thoth-1-mac-mini",
            "hello"
        ])
    );
    assert_eq!(call["cwd"], json!(fx.home.join("projects/thoth")));
    assert!(!fx.home.join("osascript.log").exists());
}

#[test]
fn dry_run_starts_nothing() {
    let fx = Fixture::new();
    let out = ok(fx.ccx(&["spawn", "thoth"]).env("CCX_DRY_RUN", "1"));
    assert!(out.contains("name: thoth-1-mac-mini"), "{out}");
    assert!(out.contains("--dangerously-skip-permissions"), "{out}");
    assert!(!fx.home.join("osascript.log").exists());
    assert!(fx.calls().is_empty());
    assert_eq!(fx.plans(), 0);
}

#[test]
fn errors_tell_what_to_do() {
    let fx = Fixture::new();
    let err = fail(&mut fx.ccx(&["spawn", "nope"]));
    assert!(err.contains("unknown project `nope`"), "{err}");

    let err = fail(
        fx.ccx(&["spawn", "thoth"])
            .env("FAKE_OSASCRIPT_ERROR", "Not authorized. (-1743)"),
    );
    assert!(err.contains("Privacy & Security > Automation"), "{err}");
    assert_eq!(fx.plans(), 0, "ccx removes the plan file after an error");

    let empty = fx.home.join("empty");
    fs::create_dir(&empty).unwrap();
    let err = fail(fx.ccx(&["spawn", "thoth"]).env("PATH", &empty));
    assert!(err.contains("ccx spawn --here"), "{err}");

    let config = CONFIG.replace("start_timeout_secs = 20", "start_timeout_secs = 1");
    fs::write(fx.home.join(".config/ccx/config.toml"), config).unwrap();
    let err = fail(fx.ccx(&["spawn", "thoth"]).env("FAKE_OSASCRIPT_IDLE", "1"));
    assert!(err.contains("did not start in 1 seconds"), "{err}");
    assert!(err.contains("look at the tab"), "{err}");
}
