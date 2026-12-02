//! Deterministic integration tests for Task #126:
//! - Typed `SessionState` persistence and query semantics
//! - Unified `/clear` handoff window protection, same-process re-adoption, and timeout reclamation
//! - Single-source derived `stalled` predicate and `stalled_at` watermark lifecycle

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex, RwLock};

use rusqlite::params;
use serde_json::{Value, json};
use tcas_core::lease::{CLEAR_HANDOFF_MS, LeaseState, SessionState, Source};
use tcas_core::proto::{Outcome, Request, VERSION};
use tcas_sys::home::Home;

use tcasd::daemon::{Caller, Daemon, load_global};
use tcasd::engine::{self, AcqReq, Ctx, Env};
use tcasd::git::Git;
use tcasd::handlers;
use tcasd::liveness;
use tcasd::store;
use tcasd::waits::Waits;
use tcasd::world::World;

struct Harness {
    base: PathBuf,
    repo: PathBuf,
    daemon: &'static Daemon,
}

impl Harness {
    fn new(name: &str, tcas_toml: &str) -> Harness {
        let base = Path::new("/tmp").join(format!(
            "tcas-state-test-{name}-{}-{}",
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
        std::fs::write(repo.join("dirty.txt"), "orig\n").unwrap();
        std::fs::write(repo.join("clean.txt"), "orig\n").unwrap();
        std::fs::write(repo.join("other.txt"), "orig\n").unwrap();
        std::fs::write(repo.join("src/a.rs"), "fn a() {}\n").unwrap();
        if !tcas_toml.is_empty() {
            std::fs::write(repo.join(".tcas.toml"), tcas_toml).unwrap();
            git(&repo, &["add", ".tcas.toml"]);
        }
        git(&repo, &["add", "dirty.txt", "clean.txt", "other.txt", "src/a.rs"]);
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

        // Open workspace with `--no-git-hooks` so tests stay self-contained.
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

    fn ws_id(&self) -> String {
        store::workspaces(&self.daemon.db()).unwrap()[0].id.clone()
    }

    fn hook(&self, args: Value) -> Value {
        let req = Request {
            v: VERSION,
            op: "hook".into(),
            session: None,
            cwd: self.repo.to_string_lossy().into_owned(),
            ancestors: vec![],
            args,
        };
        handlers::with_tx(self.daemon, &req, |env| handlers::hook::handle(env, &req)).unwrap()
    }

    fn run_env<T>(&self, now: i64, caller: Caller, f: impl FnOnce(&Env) -> T) -> T {
        let mut conn = self.daemon.db();
        let tx = conn.transaction().unwrap();
        let world = World::load(&tx).unwrap();
        let g = self.daemon.global();
        let env = Env {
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
        let out = f(&env);
        drop(env);
        tx.commit().unwrap();
        out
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
fn session_state_sqlite_round_trip_and_typed_queries() {
    let h = Harness::new("session-state", "");
    let pid = std::process::id() as i32;
    let started_at = tcas_sys::proc::info(pid).map(|i| i.started_at).unwrap_or(100);

    h.hook(json!({
        "harness": "claude",
        "event": "session_start",
        "session": "s-typed",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "startup"
    }));
    {
        let conn = h.daemon.db();
        let row = store::session(&conn, "claude:s-typed").unwrap().unwrap();
        assert_eq!(row.state, SessionState::Active);
        let raw: String = conn.query_row("SELECT state FROM session WHERE id='claude:s-typed'", [], |r| r.get(0)).unwrap();
        assert_eq!(raw, "active");
    }

    h.hook(json!({
        "harness": "claude",
        "event": "stop",
        "session": "s-typed",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at
    }));
    {
        let conn = h.daemon.db();
        let row = store::session(&conn, "claude:s-typed").unwrap().unwrap();
        assert_eq!(row.state, SessionState::Idle);
        let raw: String = conn.query_row("SELECT state FROM session WHERE id='claude:s-typed'", [], |r| r.get(0)).unwrap();
        assert_eq!(raw, "idle");
    }

    h.hook(json!({
        "harness": "claude",
        "event": "session_end",
        "session": "s-typed",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "exit"
    }));
    {
        let conn = h.daemon.db();
        let row = store::session(&conn, "claude:s-typed").unwrap().unwrap();
        assert_eq!(row.state, SessionState::Ended);
        let raw: String = conn.query_row("SELECT state FROM session WHERE id='claude:s-typed'", [], |r| r.get(0)).unwrap();
        assert_eq!(raw, "ended");
    }
}

#[test]
fn clear_handoff_protects_clean_leases_readopts_within_window_and_reclaims_after_timeout() {
    let h = Harness::new("clear-handoff", "");
    let ws_id = h.ws_id();
    let pid = std::process::id() as i32;
    let started_at = tcas_sys::proc::info(pid).map(|i| i.started_at).unwrap_or(100);

    // Start sessions A and B.
    h.hook(json!({
        "harness": "claude",
        "event": "session_start",
        "session": "old-1",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "startup"
    }));
    h.hook(json!({
        "harness": "claude",
        "event": "session_start",
        "session": "peer-b",
        "cwd": h.repo,
        "pid": 0,
        "pidStartedAt": 0,
        "source": "startup"
    }));

    // Session A acquires clean file `clean.txt`, dir `src/`, and dirty file `dirty.txt`.
    let now = tcas_sys::clock::now_ms();
    h.run_env(now, Caller::Session("claude:old-1".into()), |env| {
        let r = engine::acquire(
            env,
            &AcqReq {
                session: "claude:old-1",
                inputs: &["clean.txt".into(), "src/".into(), "dirty.txt".into()],
                source: Source::Cli,
                brief: Some("work before clear".into()),
                check_size: true,
                record_denial: false,
            },
        )
        .unwrap();
        assert_eq!(r.result.outcome, Outcome::Granted);
    });
    std::fs::write(h.repo.join("dirty.txt"), "uncommitted change\n").unwrap();
    // Seed a stalled_at watermark on both dirty.txt and clean.txt to verify /clear clears both.
    {
        let conn = h.daemon.db();
        conn.execute("UPDATE lease SET stalled_at=?1 WHERE session='claude:old-1'", [now - 5_000]).unwrap();
    }

    // 1. `/clear` ends old-1: dirty.txt becomes orphaned, clean.txt and src/ stay active, stalled_at cleared.
    h.hook(json!({
        "harness": "claude",
        "event": "session_end",
        "session": "old-1",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "clear"
    }));
    let ended_at = {
        let conn = h.daemon.db();
        let s = store::session(&conn, "claude:old-1").unwrap().unwrap();
        assert_eq!(s.state, SessionState::Ended);
        let ended_at = s.ended_at.expect("ended_at recorded");
        assert!(s.state.in_clear_handoff(Some(ended_at), ended_at + 1_000, CLEAR_HANDOFF_MS));
        let ls = store::leases_session(&conn, "claude:old-1").unwrap();
        assert_eq!(ls.len(), 3);
        assert!(ls.iter().all(|l| l.stalled_at.is_none()), "clear end must clear stalled_at: {ls:?}");
        assert!(ls.iter().any(|l| l.path == "dirty.txt" && l.state == LeaseState::Orphaned));
        assert!(ls.iter().any(|l| l.path == "clean.txt" && l.state == LeaseState::Active));
        assert!(ls.iter().any(|l| l.path == "src" && l.is_prefix && l.state == LeaseState::Active));
        ended_at
    };

    // 2. Inside the 60s handoff window, peer B cannot steal clean.txt or src/a.rs.
    let inside_now = ended_at + 1_000;
    h.run_env(inside_now, Caller::Session("claude:peer-b".into()), |env| {
        let acq_file = engine::acquire(
            env,
            &AcqReq {
                session: "claude:peer-b",
                inputs: &["clean.txt".into()],
                source: Source::Cli,
                brief: None,
                check_size: true,
                record_denial: false,
            },
        )
        .unwrap();
        assert_eq!(acq_file.result.outcome, Outcome::Denied, "clean.txt must be protected in /clear handoff");
        assert_eq!(acq_file.next_change, Some(ended_at + CLEAR_HANDOFF_MS));

        let acq_dir = engine::acquire(
            env,
            &AcqReq {
                session: "claude:peer-b",
                inputs: &["src/a.rs".into()],
                source: Source::Cli,
                brief: None,
                check_size: true,
                record_denial: false,
            },
        )
        .unwrap();
        assert_eq!(acq_dir.result.outcome, Outcome::Denied, "src/ must be protected in /clear handoff");
        assert_eq!(acq_dir.next_change, Some(ended_at + CLEAR_HANDOFF_MS));
    });

    // 3. Replacement session `new-2` in the same process takes over all 3 leases inside the window.
    let start_res = h.hook(json!({
        "harness": "claude",
        "event": "session_start",
        "session": "new-2",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "clear"
    }));
    let ctx_text = start_res["context"].as_str().unwrap_or("");
    assert!(ctx_text.contains("clean.txt") && ctx_text.contains("dirty.txt") && ctx_text.contains("src/"), "{ctx_text}");
    {
        let conn = h.daemon.db();
        let old_ls = store::leases_session(&conn, "claude:old-1").unwrap();
        assert!(old_ls.is_empty());
        let new_ls = store::leases_session(&conn, "claude:new-2").unwrap();
        assert_eq!(new_ls.len(), 3);
        assert!(new_ls.iter().all(|l| l.state == LeaseState::Active && l.stalled_at.is_none()));
    }

    // 4. Now `new-2` runs `/clear`, and the 60s window expires without replacement:
    // liveness::check_with_handoff_ms reclaims active clean/dir leases while preserving dirty orphan.
    h.hook(json!({
        "harness": "claude",
        "event": "session_end",
        "session": "new-2",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "clear"
    }));
    {
        let conn = h.daemon.db();
        conn.execute(
            "UPDATE session SET ended_at = ended_at - ?1 WHERE id='claude:new-2'",
            [CLEAR_HANDOFF_MS + 5_000],
        )
        .unwrap();
    }
    liveness::check_with_handoff_ms(h.daemon, CLEAR_HANDOFF_MS);
    {
        let conn = h.daemon.db();
        let rem = store::leases_ws(&conn, &ws_id).unwrap();
        assert_eq!(rem.len(), 1, "only dirty orphan should survive handoff timeout: {rem:?}");
        assert_eq!((rem[0].path.as_str(), rem[0].state), ("dirty.txt", LeaseState::Orphaned));
    }

    // 5. Even if liveness has NOT ticked yet, a late replacement `new-3` past CLEAR_HANDOFF_MS
    // reclaims expired active clean/dir leases and only takes over the dirty orphan,
    // while peer B can acquire expired active leases directly via verdict.
    h.hook(json!({
        "harness": "claude",
        "event": "session_start",
        "session": "mid-3",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "clear"
    }));
    let now2 = tcas_sys::clock::now_ms();
    h.run_env(now2, Caller::Session("claude:mid-3".into()), |env| {
        let r = engine::acquire(
            env,
            &AcqReq {
                session: "claude:mid-3",
                inputs: &["clean.txt".into(), "src/".into()],
                source: Source::Cli,
                brief: None,
                check_size: true,
                record_denial: false,
            },
        )
        .unwrap();
        assert_eq!(r.result.outcome, Outcome::Granted);
    });
    h.hook(json!({
        "harness": "claude",
        "event": "session_end",
        "session": "mid-3",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "clear"
    }));
    {
        let conn = h.daemon.db();
        conn.execute(
            "UPDATE session SET ended_at = ended_at - ?1 WHERE id='claude:mid-3'",
            [CLEAR_HANDOFF_MS + 5_000],
        )
        .unwrap();
    }
    // Without running liveness, peer B acquires `clean.txt` immediately (HolderEnded past handoff).
    let now3 = tcas_sys::clock::now_ms();
    h.run_env(now3, Caller::Session("claude:peer-b".into()), |env| {
        let r = engine::acquire(
            env,
            &AcqReq {
                session: "claude:peer-b",
                inputs: &["clean.txt".into()],
                source: Source::Cli,
                brief: None,
                check_size: true,
                record_denial: false,
            },
        )
        .unwrap();
        assert_eq!(r.result.outcome, Outcome::Granted, "expired /clear handoff lease must yield to B");
    });
    // Late `session_start(clear)` for `late-4` reclaims remaining expired active dir `src/` and takes over dirty `dirty.txt`.
    h.hook(json!({
        "harness": "claude",
        "event": "session_start",
        "session": "late-4",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "clear"
    }));
    {
        let conn = h.daemon.db();
        let late_ls = store::leases_session(&conn, "claude:late-4").unwrap();
        assert_eq!(late_ls.len(), 1, "late take_over must not resurrect expired clean dir src/: {late_ls:?}");
        assert_eq!((late_ls[0].path.as_str(), late_ls[0].state), ("dirty.txt", LeaseState::Active));
    }
}

#[test]
fn stalled_single_source_of_truth_and_watermark_lifecycle() {
    let h = Harness::new("stalled-ssot", "[lease]\nstalled_after_secs = 10\n");
    let ws_id = h.ws_id();
    let pid = std::process::id() as i32;
    let started_at = tcas_sys::proc::info(pid).map(|i| i.started_at).unwrap_or(100);

    h.hook(json!({
        "harness": "claude",
        "event": "session_start",
        "session": "holder-a",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "source": "startup"
    }));
    h.hook(json!({
        "harness": "claude",
        "event": "session_start",
        "session": "peer-b",
        "cwd": h.repo,
        "pid": 0,
        "pidStartedAt": 0,
        "source": "startup"
    }));

    let t0 = tcas_sys::clock::now_ms();
    h.run_env(t0, Caller::Session("claude:holder-a".into()), |env| {
        let r = engine::acquire(
            env,
            &AcqReq {
                session: "claude:holder-a",
                inputs: &["dirty.txt".into(), "clean.txt".into(), "other.txt".into()],
                source: Source::Cli,
                brief: Some("explicit work".into()),
                check_size: true,
                record_denial: false,
            },
        )
        .unwrap();
        assert_eq!(r.result.outcome, Outcome::Granted);
    });
    std::fs::write(h.repo.join("dirty.txt"), "dirty v1\n").unwrap();
    std::fs::write(h.repo.join("other.txt"), "dirty other\n").unwrap();

    // 1. Backdate holder-a past 10s stall threshold. BEFORE sync_stalled runs:
    // `stalled_at` in SQLite is still None, yet `lease_view` derives `stalled == true`.
    let past_seen = t0 - 20_000;
    {
        let conn = h.daemon.db();
        conn.execute("UPDATE session SET last_seen_at=?1 WHERE id='claude:holder-a'", [past_seen]).unwrap();
    }
    h.run_env(t0, Caller::User, |env| {
        let ws = env.world.ws(&ws_id).unwrap();
        let ctx = Ctx::load(env.c).unwrap();
        let leases = store::leases_ws(env.c, &ws_id).unwrap();
        let l_dirty = leases.iter().find(|l| l.path == "dirty.txt").unwrap();
        let l_clean = leases.iter().find(|l| l.path == "clean.txt").unwrap();
        assert_eq!(l_dirty.stalled_at, None);
        assert!(engine::lease_view(env, ws, l_dirty, &ctx, Some(true)).stalled);
        assert!(!engine::lease_view(env, ws, l_clean, &ctx, Some(false)).stalled);
    });

    // 2. Tampering a stale `stalled_at` onto a clean lease never makes `lease_view` report `stalled == true`.
    {
        let conn = h.daemon.db();
        conn.execute(
            "UPDATE lease SET stalled_at=?1 WHERE workspace=?2 AND path_key='clean.txt'",
            params![past_seen + 10_000, ws_id],
        )
        .unwrap();
    }
    h.run_env(t0, Caller::User, |env| {
        let ws = env.world.ws(&ws_id).unwrap();
        let ctx = Ctx::load(env.c).unwrap();
        let leases = store::leases_ws(env.c, &ws_id).unwrap();
        let l_clean = leases.iter().find(|l| l.path == "clean.txt").unwrap();
        assert!(l_clean.stalled_at.is_some());
        assert!(
            !engine::lease_view(env, ws, l_clean, &ctx, Some(false)).stalled,
            "stalled_at watermark must never override derived stalled state"
        );
    });

    // 3. Running `sync_stalled` twice sets `stalled_at` watermark on dirty leases,
    // clears the tampered watermark on clean.txt, and emits `lease.stalled` ONCE per lease.
    for _ in 0..2 {
        h.run_env(t0, Caller::User, |env| {
            let ws = env.world.ws(&ws_id).unwrap();
            engine::sync_stalled(env, ws).unwrap();
        });
    }
    {
        let conn = h.daemon.db();
        let leases = store::leases_ws(&conn, &ws_id).unwrap();
        let l_dirty = leases.iter().find(|l| l.path == "dirty.txt").unwrap();
        let l_clean = leases.iter().find(|l| l.path == "clean.txt").unwrap();
        assert_eq!(l_dirty.stalled_at, Some(past_seen + 10_000));
        assert_eq!(l_clean.stalled_at, None, "sync_stalled must clear stale watermark on clean lease");

        let stalled_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM event WHERE session='claude:holder-a' AND type='lease.stalled' AND payload LIKE '%dirty.txt%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stalled_count, 1, "lease.stalled must be deduplicated across repeated syncs");
    }

    // 4. Committing an explicit lease (`committed`) resets `stalled_at = None` and emits `lease.unstalled(reason="committed")`.
    git(&h.repo, &["add", "dirty.txt"]);
    git(&h.repo, &["commit", "-q", "-m", "commit dirty"]);
    let hash1 = git_head(&h.repo);
    h.run_env(t0 + 100, Caller::Session("claude:holder-a".into()), |env| {
        let ws = env.world.ws(&ws_id).unwrap();
        handlers::git::process_commit(env, ws, &ws.roots[0].name, "", &hash1, &["dirty.txt".into()], Some("claude:holder-a"))
            .unwrap();
    });
    {
        let conn = h.daemon.db();
        let l_dirty = store::leases_ws(&conn, &ws_id)
            .unwrap()
            .into_iter()
            .find(|l| l.path == "dirty.txt")
            .expect("explicit lease retained after commit");
        assert!(l_dirty.committed_at.is_some());
        assert_eq!(l_dirty.stalled_at, None, "committed explicit lease must reset stalled_at");
        let unstalled_committed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM event WHERE session='claude:holder-a' AND type='lease.unstalled' AND payload LIKE '%\"committed\"%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unstalled_committed, 1);
    }

    // 5. Re-acquiring/touching a lease resets `stalled_at = None` and emits `lease.unstalled(reason="active")`.
    h.run_env(t0 + 200, Caller::User, |env| {
        let r = engine::acquire(
            env,
            &AcqReq {
                session: "claude:holder-a",
                inputs: &["other.txt".into()],
                source: Source::Grant,
                brief: None,
                check_size: false,
                record_denial: false,
            },
        )
        .unwrap();
        assert_eq!(r.result.outcome, Outcome::Granted);
    });
    {
        let conn = h.daemon.db();
        let l_other = store::leases_ws(&conn, &ws_id)
            .unwrap()
            .into_iter()
            .find(|l| l.path == "other.txt")
            .unwrap();
        assert_eq!(l_other.stalled_at, None, "renew/touch must clear stalled_at");
    }

    // 6. Third-party commit releases a derived-stalled lease EVEN BEFORE `sync_stalled` sets `stalled_at`.
    // Right now `other.txt` is still dirty, `holder-a` is still past the 10s threshold, and `other.txt.stalled_at == None`.
    git(&h.repo, &["add", "other.txt"]);
    git(&h.repo, &["commit", "-q", "-m", "user commits stalled other.txt"]);
    let hash2 = git_head(&h.repo);
    h.run_env(t0 + 300, Caller::User, |env| {
        let ws = env.world.ws(&ws_id).unwrap();
        let done = handlers::git::process_commit(env, ws, &ws.roots[0].name, "", &hash2, &["other.txt".into()], None).unwrap();
        assert_eq!(done.released.len(), 1, "derived-stalled lease must be released on user commit even with stalled_at=None");
        assert_eq!(done.released[0].path, "other.txt");
    });
    {
        let conn = h.daemon.db();
        let rem = store::leases_ws(&conn, &ws_id).unwrap();
        assert!(!rem.iter().any(|l| l.path == "other.txt"), "other.txt lease should be released: {rem:?}");
    }

    // 7. File reverted clean clears `stalled_at` watermark on next `sync_stalled` (`reason = "clean"`),
    // and multi-path denial hitting the same stalled blocker emits `lease.stalled` only once.
    std::fs::write(h.repo.join("clean.txt"), "dirty then clean\n").unwrap();
    h.run_env(t0 + 400, Caller::Session("claude:peer-b".into()), |env| {
        // Request both `clean.txt` and `./clean.txt` (or dir + file) -> same blocker `clean.txt`.
        let r = engine::acquire(
            env,
            &AcqReq {
                session: "claude:peer-b",
                inputs: &["clean.txt".into(), "src/".into()],
                source: Source::Cli,
                brief: None,
                check_size: true,
                record_denial: false,
            },
        )
        .unwrap();
        assert_eq!(r.result.outcome, Outcome::Denied);
        assert!(r.result.blockers[0].lease.stalled);
    });
    {
        let conn = h.daemon.db();
        let l_clean = store::leases_ws(&conn, &ws_id).unwrap().into_iter().find(|l| l.path == "clean.txt").unwrap();
        assert!(l_clean.stalled_at.is_some(), "denial should sync stalled_at watermark");
    }
    git(&h.repo, &["checkout", "--", "clean.txt"]);
    h.run_env(t0 + 500, Caller::User, |env| {
        let ws = env.world.ws(&ws_id).unwrap();
        engine::sync_stalled(env, ws).unwrap();
    });
    {
        let conn = h.daemon.db();
        let l_clean = store::leases_ws(&conn, &ws_id).unwrap().into_iter().find(|l| l.path == "clean.txt").unwrap();
        assert_eq!(l_clean.stalled_at, None, "reverting file clean must clear stalled_at watermark");
        let unstalled_clean: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM event WHERE session='claude:holder-a' AND type='lease.unstalled' AND payload LIKE '%clean.txt%' AND payload LIKE '%\"clean\"%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(unstalled_clean >= 1);
    }

    // 8. Resuming holder activity via `post_tool(read)` clears `stalled_at` watermark (`reason = "active"`).
    std::fs::write(h.repo.join("clean.txt"), "dirty again\n").unwrap();
    h.run_env(t0 + 600, Caller::User, |env| {
        let ws = env.world.ws(&ws_id).unwrap();
        engine::sync_stalled(env, ws).unwrap();
    });
    {
        let conn = h.daemon.db();
        let l_clean = store::leases_ws(&conn, &ws_id).unwrap().into_iter().find(|l| l.path == "clean.txt").unwrap();
        assert!(l_clean.stalled_at.is_some());
    }
    h.hook(json!({
        "harness": "claude",
        "event": "post_tool",
        "session": "holder-a",
        "cwd": h.repo,
        "pid": pid,
        "pidStartedAt": started_at,
        "tool": {
            "kind": "read",
            "callId": "read-1",
            "name": "Read",
            "paths": [h.repo.join("clean.txt")]
        }
    }));
    {
        let conn = h.daemon.db();
        let l_clean = store::leases_ws(&conn, &ws_id).unwrap().into_iter().find(|l| l.path == "clean.txt").unwrap();
        assert_eq!(l_clean.stalled_at, None, "holder resuming activity must clear stalled_at");
    }
}

#[test]
fn identify_allows_non_session_proxy_without_resurrecting_ended_and_blocks_cross_session_spoof() {
    let h = Harness::new("identify-proxy", "");
    let worker_a_pid = 41_001;
    let worker_a_start = 100_000;
    let worker_b_pid = 41_002;
    let worker_b_start = 200_000;
    let orch_pid = 41_099;
    let orch_start = 50_000;

    // Seed live session A (with pid A) and idle/ended session B (with pid B).
    h.hook(json!({
        "harness": "claude",
        "event": "session_start",
        "session": "sess-a",
        "cwd": h.repo,
        "pid": worker_a_pid,
        "pidStartedAt": worker_a_start,
        "source": "startup"
    }));
    h.hook(json!({
        "harness": "codex",
        "event": "session_start",
        "session": "sess-b",
        "cwd": h.repo,
        "pid": worker_b_pid,
        "pidStartedAt": worker_b_start,
        "source": "startup"
    }));
    h.hook(json!({
        "harness": "codex",
        "event": "stop",
        "session": "sess-b",
        "cwd": h.repo,
        "pid": worker_b_pid,
        "pidStartedAt": worker_b_start
    }));

    let before_idle = store::session(&h.daemon.db(), "codex:sess-b").unwrap().unwrap();
    assert_eq!(before_idle.state, SessionState::Idle);
    assert_eq!(before_idle.pid, Some(worker_b_pid));

    // 1. Descendant of session A trying to act as codex:sess-b is rejected.
    {
        let conn = h.daemon.db();
        let err = tcasd::daemon::identify(
            &conn,
            &h.daemon.home,
            Some("codex:sess-b"),
            &[tcas_core::proto::ProcId { pid: worker_a_pid, started_at: worker_a_start }],
            "/tmp",
            before_idle.last_seen_at + 5_000,
        )
        .unwrap_err();
        assert!(
            err.message.contains("belongs to another process; a session may not act as another session"),
            "{}",
            err.message
        );
    }

    // 2. External orchestrator (ancestors match no registered session) acts on idle codex:sess-b
    // without mutating its state, pid, cwd, or last_seen_at.
    {
        let conn = h.daemon.db();
        let caller = tcasd::daemon::identify(
            &conn,
            &h.daemon.home,
            Some("codex:sess-b"),
            &[tcas_core::proto::ProcId { pid: orch_pid, started_at: orch_start }],
            "/tmp",
            before_idle.last_seen_at + 5_000,
        )
        .unwrap();
        assert_eq!(caller, Caller::Session("codex:sess-b".into()));
        let after_idle = store::session(&conn, "codex:sess-b").unwrap().unwrap();
        assert_eq!(after_idle.state, SessionState::Idle);
        assert_eq!(after_idle.pid, Some(worker_b_pid));
        assert_eq!(after_idle.pid_started_at, Some(worker_b_start));
        assert_eq!(after_idle.cwd, before_idle.cwd);
        assert_eq!(after_idle.last_seen_at, before_idle.last_seen_at);
    }

    // 3. End codex:sess-b, then verify external orchestrator still resolves Caller::Session
    // without resurrecting codex:sess-b or wiping its pid.
    h.hook(json!({
        "harness": "codex",
        "event": "session_end",
        "session": "sess-b",
        "cwd": h.repo,
        "pid": worker_b_pid,
        "pidStartedAt": worker_b_start,
        "source": "exit"
    }));
    let before_ended = store::session(&h.daemon.db(), "codex:sess-b").unwrap().unwrap();
    assert_eq!(before_ended.state, SessionState::Ended);
    assert!(before_ended.ended_at.is_some());

    {
        let conn = h.daemon.db();
        let caller = tcasd::daemon::identify(
            &conn,
            &h.daemon.home,
            Some("codex:sess-b"),
            &[tcas_core::proto::ProcId { pid: orch_pid, started_at: orch_start }],
            "/tmp",
            before_ended.last_seen_at + 10_000,
        )
        .unwrap();
        assert_eq!(caller, Caller::Session("codex:sess-b".into()));
        let after_ended = store::session(&conn, "codex:sess-b").unwrap().unwrap();
        assert_eq!(after_ended.state, SessionState::Ended);
        assert_eq!(after_ended.ended_at, before_ended.ended_at);
        assert_eq!(after_ended.pid, Some(worker_b_pid));
        assert_eq!(after_ended.pid_started_at, Some(worker_b_start));
        assert_eq!(after_ended.last_seen_at, before_ended.last_seen_at);
    }
}
