//! Helpers shared by the end-to-end tests: a temporary tcas home and
//! project directory, and the `tcas` program built by cargo.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

pub mod session;
#[allow(unused_imports)]
pub use session::*;

pub const TCAS: &str = env!("CARGO_BIN_EXE_tcas");

pub struct T {
    pub dir: tempfile::TempDir,
    pub root: PathBuf,
    pub home: PathBuf,
    pub proj: PathBuf,
}

pub struct Run {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Run {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap_or_else(|e| panic!("not JSON ({e}):\n{}\n{}", self.out, self.err))
    }
}

pub fn git(dir: &Path, args: &[&str]) {
    let r = user_git(dir, args, &[]);
    assert_eq!(r.code, 0, "git {args:?}:\n{}\n{}", r.out, r.err);
}

/// git run by the user in a terminal: no session variables (the tests
/// themselves may run inside one).
pub fn user_git(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Run {
    let mut c = Command::new("git");
    c.args(["-c", "user.email=t@example.com", "-c", "user.name=t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("TCAS_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CODEX_SANDBOX")
        .env_remove("CODEX_CI")
        .env_remove("TCAS_ALLOW")
        .stdin(Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().unwrap();
    Run {
        code: o.status.code().unwrap_or(-1),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

pub fn git_text(dir: &Path, args: &[&str]) -> String {
    let r = user_git(dir, args, &[]);
    assert_eq!(r.code, 0, "git {args:?}:\n{}\n{}", r.out, r.err);
    r.out
}

impl T {
    pub fn new() -> T {
        // /tmp keeps the socket path short; the built-in exempt list (which
        // includes the temp directories) is turned off in this home.
        let dir = tempfile::Builder::new().prefix("tcas-e2e.").tempdir_in("/tmp").unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let proj = root.join("proj");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(home.join("config.toml"), "[exempt]\nbuiltin = false\n").unwrap();
        T { dir, root, home, proj }
    }

    /// A repository at `proj/<name>` with the given files committed.
    pub fn repo(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let d = self.proj.join(name);
        std::fs::create_dir_all(&d).unwrap();
        git(&d, &["init", "-q", "-b", "main"]);
        git(&d, &["config", "user.name", "t"]);
        git(&d, &["config", "user.email", "t@example.com"]);
        git(&d, &["config", "commit.gpgsign", "false"]);
        for (p, text) in files {
            let f = d.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
        }
        git(&d, &["add", "-A"]);
        git(&d, &["commit", "-qm", "init"]);
        d
    }

    pub fn cmd(&self, session: Option<&str>, args: &[&str]) -> Command {
        let mut c = Command::new(TCAS);
        c.args(args)
            .current_dir(&self.proj)
            .env("TCAS_HOME", &self.home)
            .env_remove("TCAS_SESSION")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("ANTIGRAVITY_AGENT")
            .env_remove("CODEX_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("CODEX_SANDBOX")
            .env_remove("CODEX_CI")
            .env_remove("CODEX_HOME");
        if let Some(s) = session {
            c.env("TCAS_SESSION", s);
        }
        c
    }

    pub fn run(&self, session: Option<&str>, args: &[&str]) -> Run {
        let o: Output = self.cmd(session, args).stdin(Stdio::null()).output().unwrap();
        Run {
            code: o.status.code().unwrap_or(-1),
            out: String::from_utf8_lossy(&o.stdout).into_owned(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    pub fn ok(&self, session: Option<&str>, args: &[&str]) -> Run {
        let r = self.run(session, args);
        assert_eq!(r.code, 0, "tcas {args:?} as {session:?}:\n{}\n{}", r.out, r.err);
        r
    }

    pub fn spawn(&self, session: Option<&str>, args: &[&str]) -> Child {
        self.cmd(session, args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    }

    pub fn pid(&self) -> Option<i32> {
        std::fs::read_to_string(self.home.join("tcasd.pid")).ok()?.trim().parse().ok()
    }

    pub fn daemon_waits(&self) -> u64 {
        self.ok(None, &["--json", "daemon", "status"]).json()["waits"].as_u64().unwrap_or(0)
    }

    pub fn until(&self, what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for T {
    fn drop(&mut self) {
        let pid = self.pid();
        let _ = self.cmd(None, &["daemon", "stop"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        if let Some(pid) = pid
            && alive(pid)
        {
            kill(pid);
        }
    }
}

pub fn alive(pid: i32) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn kill(pid: i32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn finish(child: impl Into<Waitable>) -> Run {
    child.into().finish()
}

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

const HARNESS_SH_LOOP: &str = r#"
while IFS= read -r d; do
  [ -n "$d" ] || continue
  (
    ( . "$d/run.sh" ) </dev/null >"$d/out" 2>"$d/err" &
    c=$!
    printf '%s\n' "$c" > "$d/pid.tmp" && mv "$d/pid.tmp" "$d/pid"
    wait "$c"
    printf '%s\n' "$?" > "$d/code.tmp" && mv "$d/code.tmp" "$d/code"
    : > "$d/done.tmp" && mv "$d/done.tmp" "$d/done"
  ) </dev/null >/dev/null 2>&1 &
done
sleep 600
"#;

/// Spawns a persistent `/bin/sh` process representing a coding harness process
/// so every command executed through [`HarnessRunner`] genuinely has `proc.id()`
/// in its OS ancestor chain (`proc::ancestors()`).
pub fn spawn_harness_proc(work_root: &Path) -> (Child, HarnessRunner) {
    let jobs_dir = work_root.join(".harness-jobs");
    std::fs::create_dir_all(&jobs_dir).unwrap();
    let mut proc = Command::new("/bin/sh")
        .args(["-c", HARNESS_SH_LOOP])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = proc.stdin.take();
    let runner = HarnessRunner {
        jobs_dir,
        stdin: Rc::new(RefCell::new(stdin)),
        seq: Rc::new(Cell::new(0)),
    };
    (proc, runner)
}

#[derive(Clone)]
pub struct HarnessRunner {
    jobs_dir: PathBuf,
    stdin: Rc<RefCell<Option<ChildStdin>>>,
    seq: Rc<Cell<u64>>,
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub struct JobSpec<'a> {
    pub cwd: &'a Path,
    pub prog: &'a str,
    pub args: &'a [&'a str],
    pub env_set: &'a [(&'a str, &'a str)],
    pub env_unset: &'a [&'a str],
    pub stdin_bytes: &'a [u8],
}

impl HarnessRunner {
    pub fn close_stdin(&self) {
        let _ = self.stdin.borrow_mut().take();
    }

    pub fn spawn_job(&self, spec: &JobSpec<'_>) -> BgChild {
        let id = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        self.seq.set(self.seq.get() + 1);
        let d = self.jobs_dir.join(format!("job_{id}"));
        std::fs::create_dir_all(&d).unwrap();
        let in_file = d.join("in");
        std::fs::write(&in_file, spec.stdin_bytes).unwrap();

        let mut script = String::new();
        script.push_str(&format!("cd {} || exit 125\n", sh_quote(&spec.cwd.to_string_lossy())));
        if !spec.env_unset.is_empty() {
            script.push_str("unset");
            for u in spec.env_unset {
                script.push(' ');
                script.push_str(u);
            }
            script.push('\n');
        }
        for (k, v) in spec.env_set {
            script.push_str(&format!("export {k}={}\n", sh_quote(v)));
        }
        script.push_str("exec ");
        script.push_str(&sh_quote(spec.prog));
        for a in spec.args {
            script.push(' ');
            script.push_str(&sh_quote(a));
        }
        script.push_str(&format!(" < {}\n", sh_quote(&in_file.to_string_lossy())));

        let run_sh = d.join("run.sh");
        std::fs::write(&run_sh, script).unwrap();
        std::fs::set_permissions(&run_sh, std::fs::Permissions::from_mode(0o700)).unwrap();

        let sent = {
            let mut guard = self.stdin.borrow_mut();
            if let Some(stdin) = guard.as_mut() {
                writeln!(stdin, "{}", d.display()).and_then(|()| stdin.flush()).is_ok()
            } else {
                false
            }
        };
        if !sent {
            std::fs::write(d.join("code"), "-1\n").unwrap();
            std::fs::write(d.join("out"), "").unwrap();
            std::fs::write(d.join("err"), "harness process is not running\n").unwrap();
            std::fs::write(d.join("done"), "").unwrap();
            return BgChild { dir: d, pid: 0 };
        }

        let pid_path = d.join("pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut wait_ms = 1u64;
        while !pid_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(wait_ms));
            wait_ms = (wait_ms * 2).min(10);
        }
        let pid = std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(0);
        BgChild { dir: d, pid }
    }

    pub fn run_job(&self, spec: &JobSpec<'_>) -> Run {
        self.spawn_job(spec).finish_with_timeout(Duration::from_secs(30))
    }
}

pub struct BgChild {
    dir: PathBuf,
    pid: i32,
}

impl BgChild {
    pub fn kill(&mut self) -> std::io::Result<()> {
        if self.pid > 0 {
            let _ = Command::new("pkill")
                .args(["-9", "-P", &self.pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = Command::new("kill")
                .args(["-9", &self.pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        Ok(())
    }

    pub fn wait(&mut self) -> std::io::Result<()> {
        let _ = self.finish_with_timeout(Duration::from_secs(15));
        Ok(())
    }

    pub fn finish_with_timeout(&mut self, timeout: Duration) -> Run {
        let done = self.dir.join("done");
        let deadline = Instant::now() + timeout;
        let mut wait_ms = 1u64;
        while !done.exists() {
            if Instant::now() > deadline {
                let _ = self.kill();
                panic!("child in {} did not finish within {timeout:?}", self.dir.display());
            }
            std::thread::sleep(Duration::from_millis(wait_ms));
            wait_ms = (wait_ms + 1).min(10);
        }
        let code = std::fs::read_to_string(self.dir.join("code"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        let out = std::fs::read_to_string(self.dir.join("out")).unwrap_or_default();
        let err = std::fs::read_to_string(self.dir.join("err")).unwrap_or_default();
        Run { code, out, err }
    }
}

pub enum Waitable {
    Direct(Child),
    Harness(BgChild),
}

impl From<Child> for Waitable {
    fn from(c: Child) -> Self {
        Waitable::Direct(c)
    }
}

impl From<BgChild> for Waitable {
    fn from(c: BgChild) -> Self {
        Waitable::Harness(c)
    }
}

impl Waitable {
    fn finish(self) -> Run {
        match self {
            Waitable::Direct(mut child) => {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    if child.try_wait().unwrap().is_some() {
                        break;
                    }
                    if Instant::now() > deadline {
                        let _ = child.kill();
                        panic!("child did not finish");
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let o = child.wait_with_output().unwrap();
                Run {
                    code: o.status.code().unwrap_or(-1),
                    out: String::from_utf8_lossy(&o.stdout).into_owned(),
                    err: String::from_utf8_lossy(&o.stderr).into_owned(),
                }
            }
            Waitable::Harness(mut bg) => bg.finish_with_timeout(Duration::from_secs(10)),
        }
    }
}

pub fn two_repos(t: &T) {
    for name in ["api", "web"] {
        t.repo(
            name,
            &[
                ("src/auth/session.ts", "a\n"),
                ("src/auth/redirect.ts", "b\n"),
                ("src/app.ts", "c\n"),
                (".gitignore", "build/\nvendor/\n"),
            ],
        );
    }
    t.ok(None, &["workspace", "open"]);
}

