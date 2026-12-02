//! Deterministic integration tests for concurrent Edit flush windows and
//! `tcas commit` staging/landing windows in `tcasd` Bash reconciling.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex, RwLock};

use serde_json::{Value, json};
use tcas_core::lease::Source;
use tcas_core::proto::{Outcome, Request, VERSION};
use tcas_sys::home::Home;

use tcasd::daemon::{Caller, Daemon, load_global};
use tcasd::engine::{self, AcqReq, Env};
use tcasd::git::Git;
use tcasd::handlers;
use tcasd::reconcile::{self, IN_FLIGHT_COMMIT_TTL_MS, IN_FLIGHT_EDIT_TTL_MS};
use tcasd::store;
use tcasd::waits::Waits;
use tcasd::world::World;

struct Harness {
    base: PathBuf,
    repo: PathBuf,
    daemon: &'static Daemon,
}

impl Harness {
    fn new(name: &str) -> Harness {
        let base = Path::new("/tmp").join(format!(
            "tcas-reconcile-race-{name}-{}-{}",
            std::process::id(),
            tcas_sys::clock::now_ms()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let home_dir = base.join("home");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::write(home_dir.join("config.toml"), "[exempt]\nbuiltin = false\n").unwrap();

        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "t"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        for (rel, body) in [
            ("a.txt", "a0\n"),
            ("b.txt", "b0\n"),
            ("c.txt", "c0\n"),
            ("d.txt", "d0\n"),
            ("e.txt", "e0\n"),
            ("f.txt", "f0\n"),
            ("clean.txt", "clean0\n"),
            ("dirty.txt", "dirty0\n"),
            ("other.txt", "other0\n"),
            ("src/a.rs", "fn a() {}\n"),
            ("src/b.rs", "fn b() {}\n"),
        ] {
            std::fs::write(repo.join(rel), body).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let home = Home { dir: home_dir.clone() };
        let conn = store::open(&home.db()).unwrap();
        let g = load_global(&home);
        let daemon: &'static Daemon = Box::leak(Box::new(Daemon {
            home,
            db: Mutex::new(conn),
            git: Git::new(),
            global: RwLock::new(g),
            waits: Mutex::new(Waits::default()),
            kick_flag: Mutex::new(false),
            kick_cv: Condvar::new(),
            stopping: AtomicBool::new(false),
            started_at: 1,
            pid: std::process::id() as i32,
            socket: home_dir.join("tcasd.sock"),
            windows: Mutex::new(Default::default()),
            last_wsjson: Mutex::new(None),
        }));

        let open_req = Request {
            v: VERSION,
            op: "workspace.open".into(),
            session: None,
            cwd: repo.to_string_lossy().into_owned(),
            ancestors: vec![],
            args: json!({ "no_git_hooks": true }),
        };
        handlers::with_tx(daemon, &open_req, |env| handlers::workspace::open(env, &open_req)).unwrap();

        Harness { base, repo, daemon }
    }

    fn run_tx_at<T>(&self, now: i64, caller: Caller, f: impl FnOnce(&mut Env) -> T) -> T {
        let mut conn = self.daemon.db();
        let tx = conn.transaction().unwrap();
        let world = World::load(&tx).unwrap();
        let g = self.daemon.global();
        let mut env = Env {
            d: self.daemon,
            c: &tx,
            world,
            g,
            now,
            caller,
            agent: None,
            cwd: self.repo.clone(),
            waiting: HashMap::new(),
            freed: Default::default(),
            win_ops: Default::default(),
        };
        let out = f(&mut env);
        let win_ops = std::mem::take(&mut *env.win_ops.borrow_mut());
        drop(env);
        tx.commit().unwrap();
        reconcile::commit_ops(self.daemon, win_ops);
        out
    }

    fn hook_at(&self, now: i64, args: Value) -> Value {
        let req = Request {
            v: VERSION,
            op: "hook".into(),
            session: None,
            cwd: self.repo.to_string_lossy().into_owned(),
            ancestors: vec![],
            args,
        };
        self.run_tx_at(now, Caller::User, |env| handlers::hook::handle(env, &req).unwrap())
    }

    fn start_session(&self, now: i64, name: &str) {
        self.hook_at(
            now,
            json!({
                "harness": "claude",
                "event": "session_start",
                "session": name,
                "cwd": self.repo,
                "source": "startup"
            }),
        );
    }

    fn pre_edit(&self, now: i64, session: &str, call_id: &str, rel: &str) -> Value {
        self.hook_at(
            now,
            json!({
                "harness": "claude",
                "event": "pre_tool",
                "session": session,
                "cwd": self.repo,
                "tool": {
                    "kind": "edit",
                    "callId": call_id,
                    "name": "Edit",
                    "paths": [self.repo.join(rel)]
                }
            }),
        )
    }

    fn post_edit(&self, now: i64, session: &str, call_id: &str, rel: &str, failed: bool) -> Value {
        self.hook_at(
            now,
            json!({
                "harness": "claude",
                "event": "post_tool",
                "session": session,
                "cwd": self.repo,
                "tool": {
                    "kind": "edit",
                    "callId": call_id,
                    "name": "Edit",
                    "paths": [self.repo.join(rel)],
                    "failed": failed
                }
            }),
        )
    }

    fn pre_bash(&self, now: i64, session: &str, call_id: &str, cmd: &str) -> Value {
        self.hook_at(
            now,
            json!({
                "harness": "claude",
                "event": "pre_tool",
                "session": session,
                "cwd": self.repo,
                "tool": {
                    "kind": "bash",
                    "callId": call_id,
                    "name": "Bash",
                    "command": cmd
                }
            }),
        )
    }

    fn post_bash(&self, now: i64, session: &str, call_id: &str, cmd: &str) -> Value {
        self.hook_at(
            now,
            json!({
                "harness": "claude",
                "event": "post_tool",
                "session": session,
                "cwd": self.repo,
                "tool": {
                    "kind": "bash",
                    "callId": call_id,
                    "name": "Bash",
                    "command": cmd
                }
            }),
        )
    }

    fn stop_session(&self, now: i64, session: &str) {
        self.hook_at(
            now,
            json!({
                "harness": "claude",
                "event": "stop",
                "session": session,
                "cwd": self.repo
            }),
        );
    }

    fn commit_prepare(&self, now: i64, sid: &str, paths: &[&str], token: Option<&str>) -> Value {
        let mut args = json!({ "paths": paths });
        if let Some(tok) = token {
            args["token"] = json!(tok);
        }
        let req = Request {
            v: VERSION,
            op: "commit.prepare".into(),
            session: Some(sid.into()),
            cwd: self.repo.to_string_lossy().into_owned(),
            ancestors: vec![],
            args,
        };
        self.run_tx_at(now, Caller::Session(sid.into()), |env| handlers::git::prepare(env, &req).unwrap())
    }

    fn commit_done(&self, now: i64, sid: &str, hash: &str, paths: &[&str], token: Option<&str>) -> Value {
        let mut args = json!({ "repo": self.repo, "hash": hash, "paths": paths });
        if let Some(tok) = token {
            args["token"] = json!(tok);
        }
        let req = Request {
            v: VERSION,
            op: "commit.done".into(),
            session: Some(sid.into()),
            cwd: self.repo.to_string_lossy().into_owned(),
            ancestors: vec![],
            args,
        };
        self.run_tx_at(now, Caller::Session(sid.into()), |env| handlers::git::done(env, &req).unwrap())
    }

    fn commit_abort(&self, now: i64, sid: &str, paths: &[&str], staged: bool, token: Option<&str>) -> Value {
        let mut args = json!({
            "repos": [{ "repo": self.repo, "paths": paths, "staged": staged }]
        });
        if let Some(tok) = token {
            args["token"] = json!(tok);
        }
        let req = Request {
            v: VERSION,
            op: "commit.abort".into(),
            session: Some(sid.into()),
            cwd: self.repo.to_string_lossy().into_owned(),
            ancestors: vec![],
            args,
        };
        self.run_tx_at(now, Caller::Session(sid.into()), |env| handlers::git::abort(env, &req).unwrap())
    }

    fn overreach_count(&self) -> i64 {
        self.daemon
            .db()
            .query_row("SELECT COUNT(*) FROM event WHERE type='bash.overreach'", [], |r| r.get(0))
            .unwrap()
    }

    fn unattributed_count(&self) -> i64 {
        self.daemon
            .db()
            .query_row("SELECT COUNT(*) FROM event WHERE type='bash.unattributed'", [], |r| r.get(0))
            .unwrap()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").current_dir(dir).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_head(dir: &Path) -> String {
    let out = Command::new("git").current_dir(dir).args(["rev-parse", "HEAD"]).output().unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn edit_flush_window_races_and_overreach_non_regression() {
    let h = Harness::new("edit-flush");
    h.start_session(1_000, "sess-a");
    h.start_session(1_000, "sess-b");

    // 1. T_pre < snap_at < T_flush < T_post < close_at -> zero false positive.
    assert!(h.pre_edit(1_010, "sess-b", "edit-1", "a.txt").get("decision").is_none());
    assert!(h.pre_bash(1_020, "sess-a", "bash-1", "cat a.txt").get("decision").is_none());
    std::fs::write(h.repo.join("a.txt"), "b flushed after snap\n").unwrap();
    h.post_edit(1_030, "sess-b", "edit-1", "a.txt", false);
    let r = h.post_bash(1_040, "sess-a", "bash-1", "cat a.txt");
    assert!(r.get("context").is_none(), "unexpected context: {r}");
    assert_eq!(h.overreach_count(), 0);
    assert_eq!(h.unattributed_count(), 0);

    // 2. T_pre < snap_at < T_flush < close_at < T_post (in-flight edit) -> zero false positive.
    assert!(h.pre_edit(2_010, "sess-b", "edit-2", "b.txt").get("decision").is_none());
    assert!(h.pre_bash(2_020, "sess-a", "bash-2", "cat b.txt").get("decision").is_none());
    std::fs::write(h.repo.join("b.txt"), "b flushed before post_edit\n").unwrap();
    let r = h.post_bash(2_030, "sess-a", "bash-2", "cat b.txt");
    assert!(r.get("context").is_none(), "in-flight edit must prevent false overreach: {r}");
    assert_eq!(h.overreach_count(), 0);
    assert_eq!(h.unattributed_count(), 0);
    h.post_edit(2_040, "sess-b", "edit-2", "b.txt", false);

    // 3. Security non-regression: B finishes editing BEFORE A opens Bash
    // (even within the same millisecond T_post == snap_at), then A tampers with c.txt -> bash.overreach!
    assert!(h.pre_edit(3_000, "sess-b", "edit-3", "c.txt").get("decision").is_none());
    std::fs::write(h.repo.join("c.txt"), "b settled\n").unwrap();
    h.post_edit(3_000, "sess-b", "edit-3", "c.txt", false);

    assert!(h.pre_bash(3_000, "sess-a", "bash-3", "echo evil > c.txt").get("decision").is_none());
    std::fs::write(h.repo.join("c.txt"), "a overreach\n").unwrap();
    let r = h.post_bash(3_010, "sess-a", "bash-3", "echo evil > c.txt");
    assert!(
        r["context"].as_str().unwrap_or("").contains("c.txt"),
        "tampering after T_post must trigger bash.overreach: {r}"
    );
    assert_eq!(h.overreach_count(), 1);

    // 4. Failed edit cleans up both in-flight edit and pre_edit record so a
    // concurrent Bash tamper is still caught.
    assert!(h.pre_bash(4_000, "sess-a", "bash-4", "echo evil > d.txt").get("decision").is_none());
    assert!(h.pre_edit(4_010, "sess-b", "edit-4", "d.txt").get("decision").is_none());
    h.post_edit(4_020, "sess-b", "edit-4", "d.txt", true);
    std::fs::write(h.repo.join("d.txt"), "a overreach after failed edit\n").unwrap();
    let r = h.post_bash(4_030, "sess-a", "bash-4", "echo evil > d.txt");
    assert!(
        r["context"].as_str().unwrap_or("").contains("d.txt"),
        "failed edit must not mask overreach: {r}"
    );
    assert_eq!(h.overreach_count(), 2);

    // 5. Missing PostToolUse expires after IN_FLIGHT_EDIT_TTL_MS so stale
    // in-flight edits cannot permanently suppress overreach detection.
    assert!(h.pre_edit(5_000, "sess-b", "edit-5", "e.txt").get("decision").is_none());
    let after_ttl = 5_000 + IN_FLIGHT_EDIT_TTL_MS + 100;
    assert!(h.pre_bash(after_ttl, "sess-a", "bash-5", "echo evil > e.txt").get("decision").is_none());
    std::fs::write(h.repo.join("e.txt"), "a overreach after ttl\n").unwrap();
    let r = h.post_bash(after_ttl + 10, "sess-a", "bash-5", "echo evil > e.txt");
    assert!(
        r["context"].as_str().unwrap_or("").contains("e.txt"),
        "expired in-flight edit must not mask overreach: {r}"
    );
    assert_eq!(h.overreach_count(), 3);

    // 6. Stop immediately clears in-flight edits without waiting for TTL.
    let t_stop = after_ttl + 1_000;
    assert!(h.pre_edit(t_stop, "sess-b", "edit-6", "f.txt").get("decision").is_none());
    h.stop_session(t_stop + 10, "sess-b");
    assert!(h.pre_bash(t_stop + 20, "sess-a", "bash-6", "echo evil > f.txt").get("decision").is_none());
    std::fs::write(h.repo.join("f.txt"), "a overreach after stop\n").unwrap();
    let r = h.post_bash(t_stop + 30, "sess-a", "bash-6", "echo evil > f.txt");
    assert!(
        r["context"].as_str().unwrap_or("").contains("f.txt"),
        "stop must clear in-flight edit: {r}"
    );
    assert_eq!(h.overreach_count(), 4);
}

#[test]
fn tcas_commit_staging_landing_abort_and_overreach_non_regression() {
    let h = Harness::new("commit-window");
    h.start_session(1_000, "sess-a");
    h.start_session(1_000, "sess-b");

    // B acquires explicit directory lease `src/` and modifies `src/a.rs` and `src/b.rs` early.
    h.run_tx_at(1_010, Caller::Session("claude:sess-b".into()), |env| {
        let r = engine::acquire(
            env,
            &AcqReq {
                session: "claude:sess-b",
                inputs: &["src/".into(), "dirty.txt".into()],
                source: Source::Cli,
                brief: Some("b work".into()),
                check_size: true,
                record_denial: false,
            },
        )
        .unwrap();
        assert_eq!(r.result.outcome, Outcome::Granted);
    });
    assert!(h.pre_edit(1_020, "sess-b", "e1", "src/a.rs").get("decision").is_none());
    std::fs::write(h.repo.join("src/a.rs"), "fn a() { let x = 1; }\n").unwrap();
    h.post_edit(1_030, "sess-b", "e1", "src/a.rs", false);

    assert!(h.pre_edit(1_040, "sess-b", "e2", "other.txt").get("decision").is_none());
    std::fs::write(h.repo.join("other.txt"), "other changed by b\n").unwrap();
    h.post_edit(1_050, "sess-b", "e2", "other.txt", false);

    // 1. A opens Bash -> B calls commit.prepare & git add (XY flips .M -> M.) ->
    // A closes Bash BEFORE git commit -> zero false positive.
    assert!(h.pre_bash(2_000, "sess-a", "bash-1", "git status").get("decision").is_none());
    let plan = h.commit_prepare(2_010, "claude:sess-b", &["src/a.rs"], Some("tok-1"));
    assert_eq!(plan["repos"].as_array().unwrap().len(), 1);
    git(&h.repo, &["add", "--", "src/a.rs"]);
    let r = h.post_bash(2_020, "sess-a", "bash-1", "git status");
    assert!(r.get("context").is_none(), "git add inside tcas commit must not overreach: {r}");
    assert_eq!(h.overreach_count(), 0);

    // Finish commit 1 while A's second Bash is open, WITH A closing AFTER commit.done
    // (B still holds directory lease `src/`).
    assert!(h.pre_bash(2_030, "sess-a", "bash-2", "git status").get("decision").is_none());
    git(&h.repo, &["commit", "--only", "-q", "-m", "b commit 1", "--", "src/a.rs"]);
    let h1 = git_head(&h.repo);
    h.commit_done(2_040, "claude:sess-b", &h1, &["src/a.rs"], Some("tok-1"));
    let r = h.post_bash(2_050, "sess-a", "bash-2", "git status");
    assert!(
        r.get("context").is_none(),
        "commit landing under neighbor dir lease must not overreach: {r}"
    );
    assert_eq!(h.overreach_count(), 0);

    // 2. A opens Bash -> B commits `other.txt` (HEAD moves) -> A closes Bash BEFORE
    // commit.done arrives -> zero overreach AND A must NOT steal B's commit in commit_seen.
    assert!(h.pre_bash(3_000, "sess-a", "bash-3", "true").get("decision").is_none());
    let plan2 = h.commit_prepare(3_010, "claude:sess-b", &["other.txt"], Some("tok-2"));
    assert_eq!(plan2["repos"].as_array().unwrap().len(), 1);
    git(&h.repo, &["add", "--", "other.txt"]);
    git(&h.repo, &["commit", "--only", "-q", "-m", "b commit 2", "--", "other.txt"]);
    let h2 = git_head(&h.repo);
    let r = h.post_bash(3_020, "sess-a", "bash-3", "true");
    assert!(
        r.get("context").is_none(),
        "HEAD advancing during neighbor in-flight commit must not overreach: {r}"
    );
    assert_eq!(h.overreach_count(), 0);
    // B's commit_done now arrives and must still release B's implicit lease on other.txt.
    let done2 = h.commit_done(3_030, "claude:sess-b", &h2, &["other.txt"], Some("tok-2"));
    assert_eq!(done2["released"].as_array().unwrap().len(), 1, "B lease must be released: {done2}");
    assert_eq!(done2["released"][0]["path"], "other.txt");

    // 3. Aborted commit after git add leaves file staged: A closing after commit.abort
    // must still see zero false positive.
    assert!(h.pre_edit(4_000, "sess-b", "e3", "clean.txt").get("decision").is_none());
    std::fs::write(h.repo.join("clean.txt"), "b modified clean\n").unwrap();
    h.post_edit(4_010, "sess-b", "e3", "clean.txt", false);

    assert!(h.pre_bash(4_020, "sess-a", "bash-4", "true").get("decision").is_none());
    h.commit_prepare(4_030, "claude:sess-b", &["clean.txt"], Some("tok-3"));
    git(&h.repo, &["add", "--", "clean.txt"]);
    h.commit_abort(4_040, "claude:sess-b", &["clean.txt"], true, Some("tok-3"));
    let r = h.post_bash(4_050, "sess-a", "bash-4", "true");
    assert!(
        r.get("context").is_none(),
        "staging left behind by failed tcas commit must not overreach: {r}"
    );
    assert_eq!(h.overreach_count(), 0);

    // 4. Security non-regression: during an active in-flight commit on `src/b.rs`,
    // A actually modifying `src/b.rs` content on disk (not just XY) MUST still trigger overreach,
    // and A touching another leased file `dirty.txt` MUST also trigger overreach.
    assert!(h.pre_edit(5_000, "sess-b", "e4", "src/b.rs").get("decision").is_none());
    std::fs::write(h.repo.join("src/b.rs"), "fn b() { 1 }\n").unwrap();
    h.post_edit(5_010, "sess-b", "e4", "src/b.rs", false);

    assert!(h.pre_bash(5_020, "sess-a", "bash-5", "echo evil >> src/b.rs").get("decision").is_none());
    h.commit_prepare(5_030, "claude:sess-b", &["src/b.rs"], Some("tok-4"));
    git(&h.repo, &["add", "--", "src/b.rs"]);
    // A tampers with file content on disk while B's commit is in flight.
    std::fs::write(h.repo.join("src/b.rs"), "fn b() { 999 }\n").unwrap();
    let r = h.post_bash(5_040, "sess-a", "bash-5", "echo evil >> src/b.rs");
    assert!(
        r["context"].as_str().unwrap_or("").contains("src/b.rs"),
        "content tamper during neighbor commit must still trigger overreach: {r}"
    );
    assert_eq!(h.overreach_count(), 1);
    h.commit_abort(5_050, "claude:sess-b", &["src/b.rs"], true, Some("tok-4"));

    // 5. Stale in-flight commit expires after IN_FLIGHT_COMMIT_TTL_MS so a
    // subsequent unauthorized `git add` by A still triggers overreach.
    assert!(h.pre_edit(6_000, "sess-b", "e5", "dirty.txt").get("decision").is_none());
    std::fs::write(h.repo.join("dirty.txt"), "b dirty content\n").unwrap();
    h.post_edit(6_010, "sess-b", "e5", "dirty.txt", false);

    h.commit_prepare(6_020, "claude:sess-b", &["dirty.txt"], Some("tok-leaked"));
    let after_ttl = 6_020 + IN_FLIGHT_COMMIT_TTL_MS + 100;
    assert!(h.pre_bash(after_ttl, "sess-a", "bash-6", "sh stage.sh").get("decision").is_none());
    git(&h.repo, &["add", "--", "dirty.txt"]);
    let r = h.post_bash(after_ttl + 10, "sess-a", "bash-6", "sh stage.sh");
    assert!(
        r["context"].as_str().unwrap_or("").contains("dirty.txt"),
        "expired in-flight commit must not mask staging overreach: {r}"
    );
    assert_eq!(h.overreach_count(), 2);
}
