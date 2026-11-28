//! Targeted regression tests for Task #66 (audit #55):
//! - P0-7: `lease` PK `is_prefix` collision protection & `lease.transfer`
//!   directory/file mutual exclusion + `read_hint`/`wait_notified` cleanup
//! - P1-1: `waits` `Outcome::Refused` terminal exit, `POLLHUP` half-close safety,
//!   and client-disconnect compensation
//! - P1-2: Enclosing directory leases in outer repo guarding nested repos/submodules
//! - P1-3/P1-4: `liveness` TOCTOU & `/clear` handoff timeout active-lease reclamation
//! - P1-5: `strict_edit` rollback truncating `env.freed` so `interest` survives
//! - P1-7: `reconcile::open` across exempt `cwd` into managed checkouts
//! - P1-10/P1-11: `deliver()` > `MAX_CONTEXT` preserving undelivered notices &
//!   saturated `u64 -> i64` time bounds

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::json;

use common::*;

const A: &str = "aaaa1111-2222";
const B: &str = "bbbb3333-4444";
const C: &str = "cccc5555-6666";

fn no_sign(dir: &Path) {
    git(dir, &["config", "commit.gpgsign", "false"]);
    git(dir, &["config", "user.name", "t"]);
    git(dir, &["config", "user.email", "t@example.com"]);
}

fn app(t: &T) -> std::path::PathBuf {
    let d = one_repo(t);
    no_sign(&d);
    d
}

/// P0-7 (part 1):
/// 1. Trailing `/` on an existing regular file resolves as a file, never turning
///    a dirty file lease into an `is_prefix` directory lease.
/// 2. Acquiring `foo/` on a deleted non-existent path while holding a file lease
///    `foo` is refused.
/// 3. Replacing a tracked file `foo` on disk with a directory `foo/` and acquiring
///    `foo/` keeps BOTH `(foo, is_prefix=0)` and `(foo, is_prefix=1)` in SQLite,
///    so the uncommitted file deletion never degrades to `Yield::Now`.
/// 4. Replacing a leased directory `newdir/` with a regular file `newdir` keeps
///    both leases distinct, and releasing `newdir/` retains dirty file `newdir`.
/// 5. Requesting `p` and `p/` together in one `lease acquire` is refused.
#[test]
fn same_path_key_different_is_prefix_never_overwrites() {
    let t = T::new();
    let app = app(&t);
    std::fs::write(app.join(".tcas.toml"), "[lease]\nexplicit_idle_secs = 1\n").unwrap();

    let (a, b) = (S::at(&t, A, &app), S::at(&t, B, &app));
    a.start("startup");
    b.start("startup");

    // 1. Existing dirty file `a.txt` + `tcas lease acquire a.txt/`
    assert!(!a.edit(&app.join("a.txt"), "dirty A\n").denied());
    let slash_acq = a.tcas(&["--json", "lease", "acquire", "a.txt/", "--brief", "slash"]);
    assert_eq!(slash_acq.code, 0, "{}\n{}", slash_acq.out, slash_acq.err);
    assert_eq!(slash_acq.json()["granted"][0]["path"]["is_dir"], false);

    std::thread::sleep(Duration::from_millis(1200));
    let b_try = b.pre_edit(&app.join("a.txt"));
    assert!(b_try.denied(), "dirty file lease must never degrade to expired dir lease: {}", b_try.v);
    assert!(b_try.reason().contains("uncommitted"), "{}", b_try.reason());

    // 2. Deleted dirty file `a.txt` (absent on disk) + `tcas lease acquire a.txt/` -> Refused.
    std::fs::remove_file(app.join("a.txt")).unwrap();
    let del_slash = a.tcas(&["lease", "acquire", "a.txt/", "--brief", "bad dir"]);
    assert_eq!(del_slash.code, 1, "{}\n{}", del_slash.out, del_slash.err);
    assert!(del_slash.out.contains("already leased as a file"), "{}", del_slash.out);

    // 3. Deleted tracked file `a.txt` replaced on disk by directory `a.txt/`
    std::fs::create_dir_all(app.join("a.txt")).unwrap();
    std::fs::write(app.join("a.txt/child.txt"), "inside\n").unwrap();
    let dir_acq = a.tcas(&["lease", "acquire", "a.txt/", "--brief", "now a dir"]);
    assert_eq!(dir_acq.code, 0, "{}\n{}", dir_acq.out, dir_acq.err);

    let ls = t.ok(None, &["--json", "lease", "list"]).json();
    let a_rows: Vec<&serde_json::Value> = ls
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["path"]["path"] == "a.txt")
        .collect();
    assert_eq!(a_rows.len(), 2, "both file and dir lease rows must coexist: {ls}");

    std::thread::sleep(Duration::from_millis(1200));
    // Even after the directory lease's `explicit_idle_secs` expires, the dirty
    // file lease `(a.txt, is_prefix=0)` still blocks session B!
    std::fs::remove_dir_all(app.join("a.txt")).unwrap();
    let b_acq = b.tcas(&["lease", "acquire", "a.txt"]);
    assert_eq!(b_acq.code, 3, "dirty file lease must still block B: {}\n{}", b_acq.out, b_acq.err);

    // Restore `a.txt` clean so we can test the reverse direction cleanly.
    git(&app, &["checkout", "--", "a.txt"]);

    // 4. Directory lease `newdir/` replaced on disk by regular file `newdir`.
    assert_eq!(a.tcas(&["lease", "acquire", "newdir/", "--brief", "future dir"]).code, 0);
    assert!(!a.edit(&app.join("newdir"), "file instead\n").denied());
    let ls2 = t.ok(None, &["--json", "lease", "list"]).json();
    let newdir_rows: Vec<bool> = ls2
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["path"]["path"] == "newdir")
        .map(|l| l["path"]["is_dir"].as_bool().unwrap())
        .collect();
    assert!(newdir_rows.contains(&true) && newdir_rows.contains(&false), "{ls2}");

    // Releasing `newdir/` drops the directory lease while keeping dirty file `newdir`.
    let rel = a.tcas(&["--json", "lease", "release", "newdir/"]).json();
    assert_eq!(rel["kept"][0]["display"], "newdir", "{rel}");
    assert!(b.pre_edit(&app.join("newdir")).denied());

    // 5. Requesting both `ghost` and `ghost/` in one call is refused.
    let both = a.tcas(&["lease", "acquire", "ghost", "ghost/"]);
    assert_eq!(both.code, 1, "{}\n{}", both.out, both.err);
}

/// P0-7 (part 2):
/// - `lease.transfer` refuses transferring a child file lease while its holder
///   retains an enclosing directory lease.
/// - `lease.transfer` on a directory lease migrates the holder's child leases
///   under it together so no overlapping leases split across two sessions.
/// - `lease.transfer` clears `read_hint` and `wait_notified` of the old holder.
#[test]
fn lease_transfer_enforces_exclusivity_and_cleans_hints() {
    let t = T::new();
    let app = app(&t);
    let (a, b, c) = (S::at(&t, A, &app), S::at(&t, B, &app), S::at(&t, C, &app));
    for s in [&a, &b, &c] {
        s.start("startup");
    }

    assert_eq!(a.tcas(&["lease", "acquire", "src/auth/", "--brief", "auth dir"]).code, 0);
    let _ = b.post_other();
    let _ = c.post_other();
    assert!(!a.edit(&app.join("src/auth/x.ts"), "dirty x\n").denied());

    // Populate `read_hint` (C reading A's file) and `wait_notified` (C waiting on A).
    let rh1 = c.read(&app.join("src/auth/x.ts")).context();
    assert!(rh1.contains("claude:aaaa…"), "{rh1}");
    assert!(c.read(&app.join("src/auth/x.ts")).silent());

    let mut w1 = c.spawn_tcas(&["lease", "wait", "src/auth/x.ts", "--timeout", "20", "--brief", "need x"]);
    t.until("C wait registered", || t.daemon_waits() == 1);
    let wn1 = a.post_other().context();
    assert!(wn1.contains("is waiting for ") && wn1.contains("src/auth/x.ts"), "{wn1}");
    let _ = w1.kill();
    let _ = w1.wait();
    t.until("C wait cancelled", || t.daemon_waits() == 0);

    // Splitting child file `src/auth/x.ts` away from A's directory `src/auth/` must be refused.
    let split = t.cmd(None, &["lease", "transfer", "src/auth/x.ts", "--to", &b.sid()])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!split.status.success(), "splitting child file from enclosing dir must fail");
    let split_err = String::from_utf8_lossy(&split.stderr);
    assert!(split_err.contains("still holds enclosing directory src/auth/"), "{split_err}");

    // Transferring `src/auth/` moves both `src/auth/` and `src/auth/x.ts` to B.
    let xfer = t.cmd(None, &["--json", "lease", "transfer", "src/auth/", "--to", &b.sid()])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(xfer.status.success(), "{}", String::from_utf8_lossy(&xfer.stderr));
    let xfer_j: serde_json::Value = serde_json::from_slice(&xfer.stdout).unwrap();
    assert_eq!(xfer_j["moved"].as_array().unwrap().len(), 2, "{xfer_j}");

    let cur = leases(&t);
    assert!(cur.iter().all(|l| l.0 == b.sid()), "all moved leases must belong to B: {cur:?}");

    // C reading `src/auth/x.ts` now gets a hint for B.
    let rh_b = c.read(&app.join("src/auth/x.ts")).context();
    assert!(rh_b.contains("claude:bbbb…"), "{rh_b}");

    // Transfer back to A: because A's earlier `read_hint` and `wait_notified` were
    // cleared when A lost the lease, C gets a fresh `read_hint` for A AND A gets a
    // fresh `wait.waiting` notice when C waits again!
    let xfer_back = t.cmd(None, &["lease", "transfer", "src/auth/", "--to", &a.sid()])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(xfer_back.status.success());
    let _ = a.post_other(); // drain transfer notices

    let rh_a_again = c.read(&app.join("src/auth/x.ts")).context();
    assert!(rh_a_again.contains("claude:aaaa…"), "old read_hint for A should have been cleared: {rh_a_again}");

    let mut w2 = c.spawn_tcas(&["lease", "wait", "src/auth/x.ts", "--timeout", "20", "--brief", "need x again"]);
    t.until("C second wait registered", || t.daemon_waits() == 1);
    let wn2 = a.post_other().context();
    assert!(
        wn2.contains("is waiting for ") && wn2.contains("src/auth/x.ts"),
        "old wait_notified for A should have been cleared: {wn2}"
    );
    let _ = w2.kill();
    let _ = w2.wait();
}

/// P1-2:
/// When an outer repository at workspace root (`repo = ""`) contains a nested
/// checkout `packages/sub`, a directory lease `packages/` (`l.repo = Some("")`)
/// held by session B must guard `packages/sub` across `bashguard`, `pre-commit`
/// git hooks, and `branch.changed` notifications.
#[test]
fn enclosing_dir_lease_guards_nested_repo_and_submodule() {
    let t = T::new();
    let outer = t.repo("outer", &[("root.txt", "r\n"), ("packages/readme.md", "p\n")]);
    no_sign(&outer);

    let sub = outer.join("packages/sub");
    std::fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q", "-b", "main"]);
    no_sign(&sub);
    std::fs::write(sub.join("sub.txt"), "s1\n").unwrap();
    git(&sub, &["add", "sub.txt"]);
    commit(&sub, &["sub.txt"]);

    let open = t.cmd(None, &["workspace", "open"]).current_dir(&outer).output().unwrap();
    assert!(open.status.success(), "{}", String::from_utf8_lossy(&open.stderr));

    let b = S::at(&t, B, &outer);
    let a = S::at(&t, A, &sub);
    b.start("startup");
    a.start("startup");

    assert_eq!(b.tcas(&["lease", "acquire", "packages/", "--brief", "outer packages lock"]).code, 0);
    let _ = a.post_other();

    // 1. Bash guard blocks destructive/overlapping git commands inside `packages/sub`.
    for cmd in [
        "git reset --hard",
        "git stash",
        "git switch -c feat",
        "git restore sub.txt",
        "git add sub.txt",
    ] {
        let r = a.pre_bash(cmd, false);
        assert!(r.denied(), "{cmd} in nested repo must be denied by outer packages/ lease: {}", r.v);
    }

    // 2. Git `pre-commit` hook in `packages/sub` blocks committing under B's `packages/` lease.
    std::fs::write(sub.join("sub.txt"), "s2\n").unwrap();
    git(&sub, &["add", "sub.txt"]);
    let path_env = path_with_tcas();
    let home_env = t.home.to_string_lossy().into_owned();
    let a_sid = a.sid();
    let hook_commit = a.tcas_env(&["git-hook", "pre-commit"], &[("PATH", &path_env), ("TCAS_HOME", &home_env), ("TCAS_SESSION", &a_sid)]);
    assert_ne!(hook_commit.code, 0, "pre-commit in nested repo must block A: {}\n{}", hook_commit.out, hook_commit.err);
    assert!(hook_commit.err.contains("commit refused"), "{}", hook_commit.err);
    git(&sub, &["reset", "-q", "HEAD", "--", "sub.txt"]);
    git(&sub, &["checkout", "--", "sub.txt"]);

    // 3. Branch change in `packages/sub` notifies holder B of `packages/`.
    git(&sub, &["switch", "-q", "-c", "next-branch"]);
    a.bash("true");
    let b_ctx = b.post_other().context();
    assert!(
        b_ctx.contains("packages/sub/") && b_ctx.contains("\"next-branch\""),
        "B holding packages/ must receive branch.changed for nested packages/sub/: {b_ctx}"
    );
}

/// P1-10:
/// When pending notices exceed `MAX_CONTEXT` (10,000 characters, measured in
/// Unicode characters), `deliver()` marks ONLY shown notices as delivered and
/// keeps the rest queued for subsequent hooks without losing any notice.
#[test]
fn deliver_over_max_context_keeps_undelivered_notices_for_next_hook() {
    let t = T::new();
    let mut init_files = vec![("marker.txt", "m\n")];
    let names: Vec<String> = (0..20).map(|i| format!("batch/f{i:02}.txt")).collect();
    for n in &names {
        init_files.push((n.as_str(), "x\n"));
    }
    let app = t.repo("app", &init_files);
    no_sign(&app);
    assert!(t.cmd(None, &["workspace", "open"]).current_dir(&app).output().unwrap().status.success());

    let (a, b) = (S::at(&t, A, &app), S::at(&t, B, &app));
    a.start("startup");
    b.start("startup");

    // Queue ~14,000+ characters of `lease.granted_by_user` notices (with CJK text) for B.
    let cjk_brief = "中文通知预算按字符计算测试".repeat(14); // 182 chars
    for i in 0..30 {
        let mut args: Vec<&str> = vec!["lease", "grant", Box::leak(format!("claude:{B}").into_boxed_str())];
        for n in &names {
            args.push(n.as_str());
        }
        let br = format!("{i:02}-{cjk_brief}");
        let mut full_args = vec!["lease", "grant"];
        let b_sid = b.sid();
        full_args.push(&b_sid);
        for n in &names {
            full_args.push(n.as_str());
        }
        full_args.push("--brief");
        full_args.push(&br);
        let out = t.cmd(None, &full_args).current_dir(&app).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let _ = args;
    }

    // Queue a distinct `lease.freed` notice for `marker.txt` at the very end of the queue.
    assert!(!a.edit(&app.join("marker.txt"), "A\n").denied());
    assert!(b.pre_edit(&app.join("marker.txt")).denied());
    assert_eq!(a.tcas(&["commit", "-m", "free marker"]).code, 0);

    // 1st hook: capped at MAX_CONTEXT, reports `more notices were not shown`, marker deferred.
    let ctx1 = b.post_other().context();
    assert!(ctx1.contains("more notices were not shown"), "{ctx1}");
    assert!(!ctx1.contains("marker.txt is now free"), "tail notice should wait for next hook: {ctx1}");

    // Drain remaining hooks until silent; `marker.txt is now free` MUST arrive!
    let mut combined = String::new();
    for _ in 0..4 {
        let next = b.post_other().context();
        if next.is_empty() {
            break;
        }
        combined.push_str(&next);
        combined.push('\n');
    }
    assert!(
        combined.contains("tcas: marker.txt is now free (committed as "),
        "deferred tail notice was lost! got:\n{combined}"
    );
    assert!(b.post_other().silent(), "all notices should now be delivered");
}

/// P1-5:
/// Rolling back `SAVEPOINT strict_edit` must also truncate `env.freed` so
/// `notify_freed_db` does not delete the requester's `interest` row.
#[test]
fn strict_rollback_truncates_freed_preserving_interest() {
    let t = T::new();
    let app = app(&t);
    let (a, c) = (S::at(&t, A, &app), S::at(&t, C, &app));
    a.start("startup");
    c.start("startup");

    // 1. A edits `a.txt` and ends -> `a.txt` is dirty & orphaned.
    assert!(!a.edit(&app.join("a.txt"), "dirty A\n").denied());
    assert!(t.cmd(None, &["session", "end", &a.sid()]).current_dir(&app).output().unwrap().status.success());

    // 2. C tries to edit `a.txt` -> denied -> C records `interest(denied)` on `a.txt`.
    assert!(c.pre_edit(&app.join("a.txt")).denied());

    // 3. User reverts `a.txt` clean on disk and switches workspace to `strict` mode.
    git(&app, &["checkout", "--", "a.txt"]);
    assert!(t.cmd(None, &["workspace", "set", "mode", "strict"]).current_dir(&app).output().unwrap().status.success());

    // 4. C tries `pre_edit("a.txt")` without holding a lease:
    // Inside `SAVEPOINT strict_edit`, `d.housekeeping` releases the clean orphan
    // and pushes to `env.freed`, then `strict` rolls back the savepoint.
    let strict_deny = c.pre_edit(&app.join("a.txt"));
    assert!(strict_deny.denied() && strict_deny.reason().contains("strict mode"), "{}", strict_deny.v);

    // 5. Now `tcas status` cleans the clean orphan for real; C's `interest` must
    // still exist so C receives `lease.freed`!
    assert!(t.cmd(None, &["status"]).current_dir(&app).output().unwrap().status.success());
    let c_ctx = c.post_other().context();
    assert!(
        c_ctx.contains("tcas: a.txt is now free"),
        "C's interest was wiped by rolled-back env.freed! got: {c_ctx}"
    );
}

/// P1-4:
/// `/clear` leaves clean and directory leases `active` briefly for the new
/// session in the same process to take over, and `liveness::check` reclaims
/// them once the handoff window expires while keeping dirty leases `orphaned`.
#[test]
fn clear_handoff_timeout_reclaims_active_leases() {
    let t = T::new();
    std::fs::write(
        t.home.join("config.toml"),
        "[exempt]\nbuiltin = false\n[daemon]\nliveness_interval_secs = 1\n",
    )
    .unwrap();
    let app = app(&t);
    let (a, b) = (S::at(&t, A, &app), S::at(&t, B, &app));
    a.start("startup");
    b.start("startup");

    assert_eq!(a.tcas(&["lease", "acquire", "src/auth/", "b.txt", "--brief", "pre-clear"]).code, 0);
    let _ = b.post_other();
    assert!(!a.edit(&app.join("a.txt"), "dirty before clear\n").denied());

    // `/clear` ends A without a replacement `SessionStart`.
    a.end("clear");
    let before = leases(&t);
    assert!(before.iter().any(|l| l.1 == "a.txt" && l.3 == "orphaned"), "{before:?}");
    assert!(before.iter().any(|l| l.1 == "b.txt" && l.3 == "active"), "{before:?}");
    assert!(before.iter().any(|l| l.1 == "src/auth/" && l.3 == "active"), "{before:?}");

    // Backdate `ended_at` past the 60s handoff window so the next 1s liveness tick reclaims them.
    {
        let conn = tcasd::store::open(&t.home.join("tcas.db")).unwrap();
        conn.execute(
            "UPDATE session SET ended_at = ended_at - 65000 WHERE id = ?1",
            [a.sid()],
        )
        .unwrap();
    }

    t.until("expired /clear active leases reclaimed", || {
        let cur = leases(&t);
        !cur.iter().any(|l| l.1 == "b.txt" || l.1 == "src/auth/")
    });

    // Dirty `a.txt` stays protected as `orphaned`, while `b.txt` and `src/auth/x.ts` are free for B.
    let after = leases(&t);
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!((after[0].1.as_str(), after[0].3.as_str()), ("a.txt", "orphaned"));
    assert!(!b.edit(&app.join("b.txt"), "B takes clean\n").denied());
    assert!(!b.edit(&app.join("src/auth/x.ts"), "B takes dir child\n").denied());
}

/// P1-1:
/// 1. A queued wait whose target becomes `Outcome::Refused` (e.g. `max_dir_files`
///    lowered) exits immediately as a terminal state instead of polling to timeout.
/// 2. Half-closing the client socket (`SHUT_WR`) does NOT falsely cancel a live wait.
/// 3. Dropping the client socket cancels the wait without leaking a `Source::Wait` lease.
#[test]
fn waits_refused_is_terminal_and_disconnect_compensates_grant() {
    let t = T::new();
    let app = app(&t);
    std::fs::write(app.join(".tcas.toml"), "[lease]\nmax_dir_files = 10\n").unwrap();

    let (a, b) = (S::at(&t, A, &app), S::at(&t, B, &app));
    a.start("startup");
    b.start("startup");

    // 1. Queue B waiting on `src/` (3 tracked files <= 10), blocked by A's dirty `src/auth/x.ts`.
    assert!(!a.edit(&app.join("src/auth/x.ts"), "A holds\n").denied());
    let waiter = b.spawn_tcas(&["--json", "lease", "wait", "src/", "--timeout", "30"]);
    t.until("B wait registered", || t.daemon_waits() == 1);

    // Lower `max_dir_files = 1` and trigger re-evaluation via a quick lease op.
    std::fs::write(app.join(".tcas.toml"), "[lease]\nmax_dir_files = 1\n").unwrap();
    assert_eq!(a.tcas(&["lease", "acquire", "b.txt"]).code, 0);

    let wr = finish(waiter);
    assert_eq!(wr.code, 1, "Outcome::Refused must exit immediately with code 1:\n{}\n{}", wr.out, wr.err);
    assert_eq!(wr.json()["outcome"], "refused");
    assert_eq!(t.daemon_waits(), 0);
    assert_eq!(a.tcas(&["lease", "release", "b.txt"]).code, 0);
    git(&app, &["checkout", "--", "src/auth/x.ts"]);
    assert_eq!(a.tcas(&["lease", "release", "src/auth/x.ts"]).code, 0);

    // 2. Half-closed client socket (`shutdown(Write)`) must NOT cancel the wait;
    //    when A releases `a.txt`, the half-closed client still receives its Granted JSON!
    assert!(!a.edit(&app.join("a.txt"), "hold a\n").denied());
    let sock = t.home.join("tcasd.sock");
    let mut stream = UnixStream::connect(&sock).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = json!({
        "v": tcas_core::proto::VERSION,
        "op": "lease.wait",
        "session": "manual_halfclose",
        "cwd": app,
        "ancestors": [],
        "args": { "paths": ["a.txt"], "timeout": 30 }
    });
    writeln!(stream, "{req}").unwrap();
    stream.flush().unwrap();
    stream.shutdown(Shutdown::Write).unwrap();

    t.until("half-closed wait registered", || t.daemon_waits() == 1);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(t.daemon_waits(), 1, "SHUT_WR half-closed client must not be killed as disconnected");

    git(&app, &["checkout", "--", "a.txt"]);
    assert_eq!(a.tcas(&["lease", "release", "a.txt"]).code, 0);

    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).unwrap();
    let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["ok"], true, "{resp}");
    assert_eq!(resp["result"]["outcome"], "granted", "{resp}");
    assert!(
        t.cmd(None, &["lease", "release", "--force", "a.txt"]).current_dir(&app).output().unwrap().status.success()
    );

    // 3. Disconnected client socket cancels cleanly and leaves zero leaked leases.
    assert!(!a.edit(&app.join("a.txt"), "hold a again\n").denied());
    let mut stream2 = UnixStream::connect(&sock).unwrap();
    let req2 = json!({
        "v": tcas_core::proto::VERSION,
        "op": "lease.wait",
        "session": "manual_drop",
        "cwd": app,
        "ancestors": [],
        "args": { "paths": ["a.txt"], "timeout": 30 }
    });
    writeln!(stream2, "{req2}").unwrap();
    stream2.flush().unwrap();
    t.until("drop wait registered", || t.daemon_waits() == 1);
    drop(stream2);
    t.until("dropped client wait cleaned up", || t.daemon_waits() == 0);

    git(&app, &["checkout", "--", "a.txt"]);
    assert_eq!(a.tcas(&["lease", "release", "a.txt"]).code, 0);
    assert!(
        leases(&t).iter().all(|l| l.0 != "manual_drop"),
        "cancelled wait must not hold any lease: {:?}",
        leases(&t)
    );
}

/// P1-7 & P1-11:
/// - `reconcile::open` reconciles Bash commands launched from an `exempt` `cwd`
///   when `cd` or `git -C` enters a managed workspace.
/// - Huge `u64` configuration values saturate cleanly without overflow panic.
#[test]
fn reconcile_opens_window_from_exempt_cwd_and_handles_saturated_config() {
    let t = T::new();
    let ex_dir = t.root.join("exempt_scratch");
    std::fs::create_dir_all(&ex_dir).unwrap();
    std::fs::write(
        t.home.join("config.toml"),
        format!(
            "[exempt]\nbuiltin = false\npaths = [{:?}]\n[daemon]\nevent_retention_days = 999999999999\n",
            ex_dir.to_string_lossy()
        ),
    )
    .unwrap();
    let app = app(&t);
    std::fs::write(
        app.join(".tcas.toml"),
        "[lease]\nexplicit_idle_secs = 9223372036854775807\nwaited_grace_secs = 9223372036854775807\nstalled_after_secs = 9223372036854775807\n[bash]\nbackground_window_secs = 9223372036854775807\n[wait]\nmax_timeout_secs = 9223372036854775807\n",
    )
    .unwrap();

    let b = S::at(&t, B, &app);
    b.start("startup");
    assert!(!b.edit(&app.join("a.txt"), "B owns\n").denied());

    // Register A in `app`, then move the SAME session's `cwd` into `ex_dir` (exempt!).
    let mut a = S::at(&t, A, &app);
    a.start("startup");
    a.cwd = ex_dir.clone();

    // 1. Overreach into B's `a.txt` via `cd <app>` from exempt cwd:
    let cmd1 = format!("cd {} && echo over > a.txt", app.display());
    let r1 = a.bash(&cmd1);
    assert!(
        r1.context().contains("changed files that other sessions hold"),
        "reconcile from exempt cwd must detect overreach: {}",
        r1.context()
    );
    let b_notice = b.post_other().context();
    assert!(b_notice.contains("untrusted data"), "{b_notice}");

    // 2. Unheld file written via `cd <app>` from exempt cwd is attributed to A:
    let cmd2 = format!("cd {} && echo new > exempt_hop.txt", app.display());
    let r2 = a.bash(&cmd2);
    assert!(!r2.denied());
    assert!(
        leases(&t).iter().any(|l| l.0 == a.sid() && l.1 == "exempt_hop.txt" && l.2 == "bash"),
        "file modified across cd from exempt dir must get Bash lease: {:?}",
        leases(&t)
    );

    // Confirm `status` works without overflow under saturated `u64` config values.
    a.cwd = app.clone();
    assert_eq!(a.tcas(&["status"]).code, 0);
}
