//! Waits, the wait graph and deadlock detection (leases.md section 7).
//! Waits live in memory; `tcas lease wait` re-registers after a restart.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use rusqlite::params;
use serde_json::json;
use tcas_core::lease::Source;
use tcas_core::proto::{AcquireResult, CycleStep, Outcome, PathRef};
use tcas_core::relpath;
use tcas_core::wait::{self, Graph};

use crate::daemon::{Caller, Daemon, R, log};
use crate::engine::{self, AcqReq, Env, Freed};
use crate::handlers;
use crate::world::World;

/// Result delivered from the wait evaluator to a waiting connection handler,
/// carrying exact grant metadata so client disconnect can roll back cleanly.
pub struct WaitMessage {
    pub result: AcquireResult,
    pub granted_at: Option<i64>,
    pub notice_id: Option<i64>,
    pub event_seq: Option<i64>,
}

impl WaitMessage {
    pub fn non_grant(result: AcquireResult) -> WaitMessage {
        WaitMessage { result, granted_at: None, notice_id: None, event_seq: None }
    }
}

/// Exact metadata needed to roll back a wait grant if the waiting client
/// disconnects before receiving the response on its Unix socket.
#[derive(Debug, Clone)]
pub struct WaitCompensation {
    pub ws_id: String,
    pub session: String,
    pub newly_granted: Vec<(String, String, bool)>,
    pub granted_at: Option<i64>,
    pub notice_id: Option<i64>,
    pub event_seq: Option<i64>,
    pub wanted: Vec<String>,
    pub started_at: i64,
}

pub struct WaitEntry {
    pub id: u64,
    pub session: String,
    pub ws: String,
    pub cwd: PathBuf,
    pub inputs: Vec<String>,
    /// Display forms of the managed paths, for status.
    pub wanted: Vec<String>,
    /// The managed paths, for the result when the wait ends without a grant.
    pub wanted_refs: Vec<PathRef>,
    pub brief: Option<String>,
    pub started_at: i64,
    pub deadline: i64,
    /// (holder, wanted path, held path), from the latest evaluation.
    pub edges: Vec<(String, PathRef, PathRef)>,
    pub next_change: Option<i64>,
    /// Last commit touching each wanted file when the wait started.
    pub snapshot: Vec<(PathRef, Option<String>)>,
    pub tx: mpsc::Sender<WaitMessage>,
}

#[derive(Default)]
pub struct Waits {
    pub next_id: u64,
    pub list: Vec<WaitEntry>,
}

impl Waits {
    pub fn graph(&self) -> Graph {
        let mut g = Graph::new();
        for w in &self.list {
            for (h, _, _) in &w.edges {
                g.entry(w.session.clone()).or_default().insert(h.clone());
            }
        }
        g
    }

    pub fn sessions(&self) -> BTreeSet<String> {
        self.list.iter().map(|w| w.session.clone()).collect()
    }

    pub fn summary(&self) -> HashMap<String, Vec<String>> {
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        for w in &self.list {
            out.entry(w.session.clone()).or_default().extend(w.wanted.iter().cloned());
        }
        out
    }

    pub fn active_snapshot(&self) -> Vec<(String, String, Vec<String>)> {
        self.list.iter().map(|w| (w.ws.clone(), w.session.clone(), w.wanted.clone())).collect()
    }

    pub fn remove(&mut self, id: u64) -> Option<WaitEntry> {
        let i = self.list.iter().position(|w| w.id == id)?;
        Some(self.list.remove(i))
    }
}

/// Edges of all waits plus a prospective one, as a graph.
pub fn graph_with(waits: &Waits, session: &str, edges: &[(String, PathRef, PathRef)]) -> Graph {
    let mut g = waits.graph();
    for (h, _, _) in edges {
        g.entry(session.to_string()).or_default().insert(h.clone());
    }
    g
}

/// (holder, wanted path, held path): one edge of the wait graph.
pub type Edge = (String, PathRef, PathRef);

/// A waiting session and its edges not yet in [`Waits`].
pub type Pending<'a> = Option<(&'a str, &'a [Edge])>;

fn edge<'a>(waits: &'a Waits, extra: Pending<'a>, from: &str, to: &str) -> Option<&'a Edge> {
    if let Some((s, edges)) = extra
        && s == from
        && let Some(e) = edges.iter().find(|e| e.0 == to)
    {
        return Some(e);
    }
    waits.list.iter().filter(|w| w.session == from).flat_map(|w| w.edges.iter()).find(|e| e.0 == to)
}

/// Describes a cycle through `me`: each other session, what it holds that the
/// previous one wants, and what it waits for.
pub fn describe(waits: &Waits, me: &str, extra: Pending<'_>, cycle: &[String]) -> Vec<CycleStep> {
    // cycle = [n1, n2, ..., me]; edges me→n1→...→me.
    let mut nodes = vec![me.to_string()];
    nodes.extend(cycle.iter().cloned());
    let mut out = Vec::new();
    for i in 1..nodes.len() - 1 {
        let prev = &nodes[i - 1];
        let cur = &nodes[i];
        let next = &nodes[i + 1];
        let (Some(inb), Some(outb)) = (edge(waits, extra, prev, cur), edge(waits, extra, cur, next)) else { continue };
        out.push(CycleStep {
            session: cur.clone(),
            holds: inb.2.clone(),
            waits_for: outb.1.clone(),
            next: if next == me { String::new() } else { next.clone() },
        });
    }
    out
}

#[derive(Clone)]
struct WaitSnap {
    id: u64,
    session: String,
    ws: String,
    cwd: PathBuf,
    inputs: Vec<String>,
    brief: Option<String>,
}

/// Newly granted `(root, path, is_dir)` triples from an `AcquireResult`
/// (excluding leases that were merely renewed).
pub fn newly_granted_from(r: &AcquireResult) -> Vec<(String, String, bool)> {
    r.granted
        .iter()
        .filter(|g| !g.renewed)
        .map(|g| (g.path.root.clone(), g.path.path.clone(), g.path.is_dir))
        .collect()
}

/// Releases `Source::Wait` leases granted in `comp`, deletes only the specific
/// rolled-back `wait.granted` notice/event (never touching unrelated notices of
/// the same session), and optionally records `wait.cancelled`. Returns freed
/// leases so callers inside `evaluate` can pass them through without recursion.
fn compensate_wait_grant_db(d: &Daemon, comp: &WaitCompensation, emit_cancelled: bool) -> Vec<Freed> {
    if comp.newly_granted.is_empty()
        && comp.notice_id.is_none()
        && comp.event_seq.is_none()
        && !emit_cancelled
    {
        return Vec::new();
    }
    let res: R<Vec<Freed>> = (|| {
        let mut conn = d.db();
        let tx = conn.transaction()?;
        let now = tcas_sys::clock::now_ms();
        let world = World::load(&tx)?;
        let g = d.global();
        let env = Env {
            d,
            c: &tx,
            world,
            g,
            now,
            caller: Caller::Session(comp.session.clone()),
            agent: None,
            cwd: PathBuf::from("/"),
            waiting: HashMap::new(),
            freed: Default::default(),
            win_ops: Default::default(),
        };
        if !comp.newly_granted.is_empty() {
            for l in crate::store::leases_session(&tx, &comp.session)? {
                let matches_path = comp.newly_granted.iter().any(|(r, p, is_dir)| {
                    let ci = env.world.ws(&l.workspace).is_some_and(|w| w.ci(r));
                    l.root == *r && l.path_key == relpath::key(p, ci) && l.is_prefix == *is_dir
                });
                if l.workspace == comp.ws_id
                    && l.source == Source::Wait
                    && l.edited_at.is_none()
                    && comp.granted_at.is_none_or(|at| l.acquired_at == at)
                    && matches_path
                {
                    engine::release(&env, &l, "released", None)?;
                }
            }
        }
        if let Some(nid) = comp.notice_id {
            let _ = tx.execute(
                "DELETE FROM notice WHERE id=?1 AND session=?2 AND kind='wait.granted' AND delivered_at IS NULL",
                params![nid, comp.session],
            );
        }
        if let Some(seq) = comp.event_seq {
            let _ = tx.execute(
                "DELETE FROM event WHERE seq=?1 AND session=?2 AND type='wait.granted'",
                params![seq, comp.session],
            );
        }
        if emit_cancelled {
            let _ = crate::store::event(
                &tx,
                now,
                Some(&comp.ws_id),
                Some(&comp.session),
                "wait.cancelled",
                json!({ "paths": comp.wanted, "waited_ms": (now - comp.started_at).max(0) }),
            );
        }
        let freed = std::mem::take(&mut *env.freed.borrow_mut());
        let win_ops = std::mem::take(&mut *env.win_ops.borrow_mut());
        drop(env);
        tx.commit()?;
        crate::reconcile::commit_ops(d, win_ops);
        Ok(freed)
    })();
    match res {
        Ok(freed) => freed,
        Err(e) => {
            log(format!("compensate_wait_grant {}: {}", comp.session, e.message));
            Vec::new()
        }
    }
}

/// Releases `Source::Wait` leases that were just granted in a commit window
/// when the waiting client already cancelled/disconnected before receiving them,
/// then synchronously wakes subsequent waiters and notifies interested sessions.
pub fn compensate_wait_grant(d: &Daemon, comp: &WaitCompensation, emit_cancelled: bool) {
    let freed = compensate_wait_grant_db(d, comp, emit_cancelled);
    handlers::notify_freed(d, freed);
    d.kick();
}

/// One evaluation of every wait, in the order they started.
/// `d.waits()` is held only for brief in-memory snapshots/updates, never
/// across SQLite transactions or `git` subprocesses.
pub fn evaluate(d: &Daemon) {
    let mut deferred_freed: Vec<Freed> = Vec::new();
    let mut compensated_any = false;
    let mut passes = 0usize;

    loop {
        passes += 1;
        let snaps: Vec<WaitSnap> = {
            let mut waits = d.waits();
            if waits.list.is_empty() {
                break;
            }
            waits.list.sort_by_key(|w| (w.started_at, w.id));
            waits
                .list
                .iter()
                .map(|w| WaitSnap {
                    id: w.id,
                    session: w.session.clone(),
                    ws: w.ws.clone(),
                    cwd: w.cwd.clone(),
                    inputs: w.inputs.clone(),
                    brief: w.brief.clone(),
                })
                .collect()
        };

        let mut pass_compensated = false;
        for snap in snaps {
            // Sessions that are waiting are not stalled (leases.md section 6).
            let waiting = {
                let waits = d.waits();
                if !waits.list.iter().any(|w| w.id == snap.id) {
                    continue;
                }
                waits.summary()
            };
            let now = tcas_sys::clock::now_ms();
            let res = attempt(d, &snap, now, waiting);
            match res {
                Ok(Attempt::Granted(mut r, newly_granted, granted_at, freed)) => {
                    deferred_freed.extend(freed);
                    let removed = d.waits().remove(snap.id);
                    let Some(w) = removed else {
                        // Waiter cancelled while `attempt` was committing.
                        let comp = WaitCompensation {
                            ws_id: snap.ws.clone(),
                            session: snap.session.clone(),
                            newly_granted,
                            granted_at: Some(granted_at),
                            notice_id: None,
                            event_seq: None,
                            wanted: vec![],
                            started_at: now,
                        };
                        deferred_freed.extend(compensate_wait_grant_db(d, &comp, false));
                        pass_compensated = true;
                        compensated_any = true;
                        continue;
                    };
                    r.waited_ms = Some((now - w.started_at).max(0));
                    changed_while_waiting(d, &w, &mut r);
                    if let Some(comp_freed) = finish_granted(d, &w, r, newly_granted, granted_at) {
                        deferred_freed.extend(comp_freed);
                        pass_compensated = true;
                        compensated_any = true;
                    }
                }
                Ok(Attempt::Refused(mut r, freed)) => {
                    deferred_freed.extend(freed);
                    if let Some(w) = d.waits().remove(snap.id) {
                        r.waited_ms = Some((now - w.started_at).max(0));
                        finish(d, &w, r, "wait.refused");
                    }
                }
                Ok(Attempt::Gone) => {
                    if let Some(w) = d.waits().remove(snap.id) {
                        let mut r = AcquireResult::new(Outcome::Cancelled);
                        r.refusal = Some("the waiting session has ended".into());
                        finish(d, &w, r, "wait.cancelled");
                    }
                }
                Ok(Attempt::Denied(mut r, edges, next, freed)) => {
                    deferred_freed.extend(freed);
                    let timed_out = {
                        let mut waits = d.waits();
                        if let Some(idx) = waits.list.iter().position(|w| w.id == snap.id) {
                            if now >= waits.list[idx].deadline {
                                Some(waits.list.remove(idx))
                            } else {
                                let w = &mut waits.list[idx];
                                w.edges = edges;
                                w.next_change = next;
                                None
                            }
                        } else {
                            None
                        }
                    };
                    if let Some(w) = timed_out {
                        r.outcome = Outcome::Timeout;
                        r.waited_ms = Some((now - w.started_at).max(0));
                        finish(d, &w, r, "wait.timeout");
                    }
                }
                Err(e) => {
                    log(format!("wait {}: {}", snap.id, e.message));
                    let timed_out = {
                        let mut waits = d.waits();
                        if waits.list.iter().any(|w| w.id == snap.id && now >= w.deadline) {
                            waits.remove(snap.id)
                        } else {
                            None
                        }
                    };
                    if let Some(w) = timed_out {
                        let mut r = AcquireResult::new(Outcome::Timeout);
                        r.session = w.session.clone();
                        r.wanted = w.wanted_refs.clone();
                        r.waited_ms = Some((now - w.started_at).max(0));
                        finish(d, &w, r, "wait.timeout");
                    }
                }
            }
        }
        if !pass_compensated || passes >= 64 {
            break;
        }
    }

    handlers::notify_freed_db_only(d, deferred_freed);
    if compensated_any {
        d.kick();
    }

    // A cycle that formed after registration: end the latest wait in it.
    let now = tcas_sys::clock::now_ms();
    let deadlocked: Vec<(WaitEntry, AcquireResult)> = {
        let mut waits = d.waits();
        let mut victims = Vec::new();
        while let Some(cycle) = wait::any_cycle(&waits.graph()) {
            let Some(victim) = waits
                .list
                .iter()
                .filter(|w| cycle.contains(&w.session))
                .max_by_key(|w| (w.started_at, w.id))
                .map(|w| w.id)
            else {
                break;
            };
            let w = waits.remove(victim).expect("present");
            let g = waits.graph();
            let mut r = AcquireResult::new(Outcome::Deadlock);
            r.session = w.session.clone();
            r.wanted = w.wanted_refs.clone();
            let mut g2 = g.clone();
            for (h, _, _) in &w.edges {
                g2.entry(w.session.clone()).or_default().insert(h.clone());
            }
            if let Some(c) = wait::cycle_through(&g2, &w.session) {
                r.cycle = describe(&waits, &w.session, Some((&w.session, &w.edges)), &c);
            }
            r.waited_ms = Some((now - w.started_at).max(0));
            victims.push((w, r));
        }
        victims
    };
    for (w, r) in deadlocked {
        finish(d, &w, r, "wait.deadlock");
    }
}

enum Attempt {
    Granted(AcquireResult, Vec<(String, String, bool)>, i64, Vec<Freed>),
    Refused(AcquireResult, Vec<Freed>),
    Denied(AcquireResult, Vec<(String, PathRef, PathRef)>, Option<i64>, Vec<Freed>),
    Gone,
}

fn attempt(d: &Daemon, w: &WaitSnap, now: i64, waiting: HashMap<String, Vec<String>>) -> R<Attempt> {
    let mut conn = d.db();
    let tx = conn.transaction()?;
    if let Some(s) = crate::store::session(&tx, &w.session)?
        && s.state.is_ended()
    {
        return Ok(Attempt::Gone);
    }
    let env = Env {
        d,
        c: &tx,
        world: World::load(&tx)?,
        g: d.global(),
        now,
        caller: Caller::Session(w.session.clone()),
        agent: None,
        cwd: w.cwd.clone(),
        waiting,
        freed: Default::default(),
        win_ops: Default::default(),
    };
    let acq = engine::acquire(
        &env,
        &AcqReq {
            session: &w.session,
            inputs: &w.inputs,
            source: Source::Wait,
            brief: w.brief.clone(),
            check_size: true,
            record_denial: false,
        },
    )?;
    let freed = std::mem::take(&mut *env.freed.borrow_mut());
    let win_ops = std::mem::take(&mut *env.win_ops.borrow_mut());
    drop(env);
    let out = match acq.result.outcome {
        Outcome::Granted => {
            let newly = newly_granted_from(&acq.result);
            Attempt::Granted(acq.result, newly, now, freed)
        }
        Outcome::Refused => Attempt::Refused(acq.result, freed),
        _ => Attempt::Denied(acq.result, acq.holders, acq.next_change, freed),
    };
    tx.commit()?;
    crate::reconcile::commit_ops(d, win_ops);
    Ok(out)
}

/// Returns `Some(freed)` if sending to the waiter failed and the grant was
/// compensated; returns `None` when the waiter received the grant message.
fn finish_granted(
    d: &Daemon,
    w: &WaitEntry,
    r: AcquireResult,
    newly_granted: Vec<(String, String, bool)>,
    granted_at: i64,
) -> Option<Vec<Freed>> {
    let now = tcas_sys::clock::now_ms();
    let paths: Vec<String> = if r.wanted.is_empty() {
        w.wanted.clone()
    } else {
        r.wanted.iter().map(|p| p.display.clone()).collect()
    };
    let (event_seq, notice_id) = {
        let conn = d.db();
        let ev = crate::store::event_id(
            &conn,
            now,
            Some(&w.ws),
            Some(&w.session),
            "wait.granted",
            json!({ "paths": paths, "waited_ms": (now - w.started_at).max(0) }),
        )
        .ok();
        let nid = crate::store::notice_id(
            &conn,
            now,
            &w.session,
            "wait.granted",
            json!({ "workspace": w.ws, "result": r }),
        )
        .ok();
        (ev, nid)
    };
    let msg = WaitMessage { result: r, granted_at: Some(granted_at), notice_id, event_seq };
    if w.tx.send(msg).is_err() {
        let comp = WaitCompensation {
            ws_id: w.ws.clone(),
            session: w.session.clone(),
            newly_granted,
            granted_at: Some(granted_at),
            notice_id,
            event_seq,
            wanted: w.wanted.clone(),
            started_at: w.started_at,
        };
        return Some(compensate_wait_grant_db(d, &comp, true));
    }
    None
}

fn changed_while_waiting(d: &Daemon, w: &WaitEntry, r: &mut AcquireResult) {
    for (p, before) in &w.snapshot {
        let after = last_commit(d, &p.abs);
        if after.is_some() && after != *before
            && let Some(g) = r.granted.iter_mut().find(|g| g.path.abs == p.abs)
        {
            g.changed_in = after;
        }
    }
}

/// The short hash of the last commit touching a file, if it is in a checkout.
pub fn last_commit(d: &Daemon, abs: &str) -> Option<String> {
    let p = std::path::Path::new(abs);
    let dir = p.parent()?;
    let dir = if dir.exists() { dir } else { return None };
    let o = d.git.cmd(dir).args(["log", "-1", "--format=%h", "--"]).arg(p.file_name()?).output().ok()?;
    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if o.status.success() && !s.is_empty() { Some(s) } else { None }
}

fn finish(d: &Daemon, w: &WaitEntry, r: AcquireResult, kind: &str) {
    let now = tcas_sys::clock::now_ms();
    let paths: Vec<String> = if r.wanted.is_empty() {
        w.wanted.clone()
    } else {
        r.wanted.iter().map(|p| p.display.clone()).collect()
    };
    let mut payload = json!({ "paths": paths, "waited_ms": now - w.started_at });
    if kind == "wait.deadlock" {
        payload["cycle"] = serde_json::to_value(&r.cycle).unwrap_or_default();
    }
    let conn = d.db();
    let _ = crate::store::event(&conn, now, Some(&w.ws), Some(&w.session), kind, payload.clone());
    if kind != "wait.cancelled" {
        let _ = crate::store::notice(&conn, now, &w.session, kind, json!({ "workspace": w.ws, "result": r }));
    }
    drop(conn);
    let _ = w.tx.send(WaitMessage::non_grant(r));
}

/// The evaluator thread: runs on every kick, every 5 seconds while waits
/// exist, and when a time-bound hold or a deadline ends.
pub fn run(d: &'static Daemon) {
    loop {
        let timeout = {
            let waits = d.waits();
            if waits.list.is_empty() {
                Duration::from_secs(3600)
            } else {
                let now = tcas_sys::clock::now_ms();
                let mut t = now + 5000;
                for w in &waits.list {
                    t = t.min(w.deadline);
                    if let Some(n) = w.next_change {
                        t = t.min(n);
                    }
                }
                Duration::from_millis((t - now).clamp(10, 5000) as u64)
            }
        };
        {
            let mut k = d.kick_flag.lock().unwrap_or_else(|e| e.into_inner());
            if !*k {
                k = d.kick_cv.wait_timeout(k, timeout).unwrap_or_else(|e| e.into_inner()).0;
            }
            *k = false;
        }
        if d.stopping.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        evaluate(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex, RwLock, atomic::AtomicBool};
    use tcas_sys::home::Home;

    fn make_daemon(base: &std::path::Path) -> Daemon {
        let home_dir = base.join("home");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::write(home_dir.join("config.toml"), "[exempt]\nbuiltin = false\n").unwrap();
        let home = Home { dir: home_dir.clone() };
        let conn = crate::store::open(&home.db()).unwrap();
        let g = crate::daemon::load_global(&home);
        Daemon {
            home,
            db: Mutex::new(conn),
            git: crate::git::Git::new(),
            global: RwLock::new(g),
            waits: Mutex::new(Waits::default()),
            kick_flag: Mutex::new(false),
            kick_cv: Condvar::new(),
            stopping: AtomicBool::new(false),
            started_at: 1,
            pid: 1,
            socket: home_dir.join("tcasd.sock"),
            windows: Mutex::new(Default::default()),
            last_wsjson: Mutex::new(None),
        }
    }

    #[test]
    fn dropped_receiver_in_commit_window_compensates_wait_grant_and_err_checks_deadline() {
        let base = std::path::Path::new("/tmp")
            .join(format!("tcas-waits-test-{}-{}", std::process::id(), tcas_sys::clock::now_ms()));
        let base = {
            std::fs::create_dir_all(&base).unwrap();
            std::fs::canonicalize(&base).unwrap()
        };
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        let d = make_daemon(&base);
        {
            let conn = d.db();
            conn.execute(
                "INSERT INTO workspace(id, name, mode, opened_by, created_at, git_hooks) VALUES('ws1','repo',NULL,'user',1,0)",
                [],
            )
            .unwrap();
            crate::store::insert_root(
                &conn,
                &crate::store::RootRow {
                    workspace: "ws1".into(),
                    name: "repo".into(),
                    ord: 0,
                    path: repo.to_string_lossy().into_owned(),
                    ci: false,
                    added_by: "user".into(),
                    added_at: 1,
                },
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session(id, harness, state, started_at, last_seen_at) VALUES('B','manual','active',1,1)",
                [],
            )
            .unwrap();
        }

        // 1. Waiter's `rx` is already dropped when `evaluate` grants `a.txt`:
        // `finish_granted` must detect `SendError` and compensate-release `Source::Wait`.
        let (tx, rx) = mpsc::channel();
        drop(rx);
        let now = tcas_sys::clock::now_ms();
        let pref = PathRef {
            root: "repo".into(),
            path: "a.txt".into(),
            is_dir: false,
            display: "a.txt".into(),
            abs: repo.join("a.txt").to_string_lossy().into_owned(),
        };
        d.waits().list.push(WaitEntry {
            id: 1,
            session: "B".into(),
            ws: "ws1".into(),
            cwd: repo.clone(),
            inputs: vec!["a.txt".into()],
            wanted: vec!["a.txt".into()],
            wanted_refs: vec![pref.clone()],
            brief: Some("need a".into()),
            started_at: now - 100,
            deadline: now + 60_000,
            edges: vec![],
            next_change: None,
            snapshot: vec![],
            tx,
        });

        evaluate(&d);
        assert!(d.waits().list.is_empty());
        let held = crate::store::leases_ws(&d.db(), "ws1").unwrap();
        assert!(held.is_empty(), "disconnected waiter must not retain Source::Wait lease: {held:?}");

        // 2. `Err(e)` branch (e.g. paths across two workspaces -> Fail::bad) past `deadline`
        // must still expire and remove the wait entry rather than leaking forever.
        let repo2 = base.join("repo2");
        std::fs::create_dir_all(&repo2).unwrap();
        std::fs::write(repo2.join("b.txt"), "world\n").unwrap();
        {
            let conn = d.db();
            conn.execute(
                "INSERT INTO workspace(id, name, mode, opened_by, created_at, git_hooks) VALUES('ws2','repo2',NULL,'user',1,0)",
                [],
            )
            .unwrap();
            crate::store::insert_root(
                &conn,
                &crate::store::RootRow {
                    workspace: "ws2".into(),
                    name: "repo2".into(),
                    ord: 0,
                    path: repo2.to_string_lossy().into_owned(),
                    ci: false,
                    added_by: "user".into(),
                    added_at: 1,
                },
            )
            .unwrap();
        }
        let (tx2, rx2) = mpsc::channel();
        d.waits().list.push(WaitEntry {
            id: 2,
            session: "B".into(),
            ws: "ws1".into(),
            cwd: repo.clone(),
            inputs: vec![
                repo.join("a.txt").to_string_lossy().into_owned(),
                repo2.join("b.txt").to_string_lossy().into_owned(),
            ],
            wanted: vec!["a.txt".into()],
            wanted_refs: vec![pref],
            brief: None,
            started_at: now - 5_000,
            deadline: now - 1,
            edges: vec![],
            next_change: None,
            snapshot: vec![],
            tx: tx2,
        });

        evaluate(&d);
        assert!(d.waits().list.is_empty(), "expired wait hitting Err(e) must be removed");
        let got = rx2.try_recv().expect("timeout result sent");
        assert_eq!(got.result.outcome, Outcome::Timeout);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn disconnected_waiter_rolls_back_only_its_grant_and_unblocks_next_waiter() {
        let base = std::path::Path::new("/tmp")
            .join(format!("tcas-waits-chain-{}-{}", std::process::id(), tcas_sys::clock::now_ms()));
        let base = {
            std::fs::create_dir_all(&base).unwrap();
            std::fs::canonicalize(&base).unwrap()
        };
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        std::fs::write(repo.join("keep.txt"), "keep\n").unwrap();
        let d = make_daemon(&base);
        let now = tcas_sys::clock::now_ms();
        let keep_notice_id: i64 = {
            let conn = d.db();
            conn.execute(
                "INSERT INTO workspace(id, name, mode, opened_by, created_at, git_hooks) VALUES('ws1','repo',NULL,'user',1,0)",
                [],
            )
            .unwrap();
            crate::store::insert_root(
                &conn,
                &crate::store::RootRow {
                    workspace: "ws1".into(),
                    name: "repo".into(),
                    ord: 0,
                    path: repo.to_string_lossy().into_owned(),
                    ci: false,
                    added_by: "user".into(),
                    added_at: 1,
                },
            )
            .unwrap();
            for sid in ["B", "C", "D"] {
                conn.execute(
                    "INSERT INTO session(id, harness, state, started_at, last_seen_at) VALUES(?1,'manual','active',1,1)",
                    [sid],
                )
                .unwrap();
            }
            // Session B already has a pre-existing explicit lease and an unrelated
            // undelivered `wait.granted` notice from an earlier wait.
            crate::store::insert_lease(
                &conn,
                &crate::store::LeaseRow {
                    workspace: "ws1".into(),
                    root: "repo".into(),
                    path: "keep.txt".into(),
                    path_key: "keep.txt".into(),
                    is_prefix: false,
                    repo: None,
                    session: "B".into(),
                    state: tcas_core::lease::LeaseState::Active,
                    source: Source::Cli,
                    brief: None,
                    acquired_at: now - 500,
                    touched_at: now - 500,
                    committed_at: None,
                    edited_at: None,
                    stalled_at: None,
                },
            )
            .unwrap();
            conn.execute(
                "INSERT INTO interest(session, workspace, root, path, kind) VALUES('D','ws1','repo','a.txt','denied')",
                [],
            )
            .unwrap();
            crate::store::notice_id(
                &conn,
                now - 500,
                "B",
                "wait.granted",
                json!({ "workspace": "ws1", "result": AcquireResult::new(Outcome::Granted) }),
            )
            .unwrap()
        };

        let pref = PathRef {
            root: "repo".into(),
            path: "a.txt".into(),
            is_dir: false,
            display: "a.txt".into(),
            abs: repo.join("a.txt").to_string_lossy().into_owned(),
        };
        let (tx_b, rx_b) = mpsc::channel();
        drop(rx_b);
        let (tx_c, rx_c) = mpsc::channel();
        {
            let mut waits = d.waits();
            waits.list.push(WaitEntry {
                id: 1,
                session: "B".into(),
                ws: "ws1".into(),
                cwd: repo.clone(),
                inputs: vec!["a.txt".into()],
                wanted: vec!["a.txt".into()],
                wanted_refs: vec![pref.clone()],
                brief: None,
                started_at: now - 200,
                deadline: now + 60_000,
                edges: vec![],
                next_change: None,
                snapshot: vec![],
                tx: tx_b,
            });
            waits.list.push(WaitEntry {
                id: 2,
                session: "C".into(),
                ws: "ws1".into(),
                cwd: repo.clone(),
                inputs: vec!["a.txt".into()],
                wanted: vec!["a.txt".into()],
                wanted_refs: vec![pref],
                brief: None,
                started_at: now - 100,
                deadline: now + 60_000,
                edges: vec![],
                next_change: None,
                snapshot: vec![],
                tx: tx_c,
            });
        }

        evaluate(&d);

        // Waiter B rolled back cleanly and Waiter C was immediately granted `a.txt`.
        assert!(d.waits().list.is_empty());
        let got_c = rx_c.try_recv().expect("C must receive granted wait immediately");
        assert_eq!(got_c.result.outcome, Outcome::Granted);

        let conn = d.db();
        let held = crate::store::leases_ws(&conn, "ws1").unwrap();
        assert_eq!(held.len(), 2, "expected B keep.txt + C a.txt, got: {held:?}");
        assert!(held.iter().any(|l| l.session == "B" && l.path == "keep.txt" && l.source == Source::Cli));
        assert!(held.iter().any(|l| l.session == "C" && l.path == "a.txt" && l.source == Source::Wait));

        // B's earlier unrelated `wait.granted` notice survived, while the rolled-back one is gone.
        let b_notices: Vec<i64> = {
            let mut st = conn.prepare("SELECT id FROM notice WHERE session='B' AND kind='wait.granted'").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        };
        assert_eq!(b_notices, vec![keep_notice_id], "compensation must delete only its own notice");

        // B has `wait.cancelled` and zero lingering `wait.granted` events.
        let b_events: Vec<String> = {
            let mut st = conn.prepare("SELECT type FROM event WHERE session='B' ORDER BY seq").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        };
        assert!(!b_events.iter().any(|e| e == "wait.granted"), "rolled-back wait.granted event leaked: {b_events:?}");
        assert!(b_events.iter().any(|e| e == "wait.cancelled"), "missing wait.cancelled event: {b_events:?}");

        // Non-waiting interested session D must NOT get a false `lease.freed` because C took `a.txt`.
        let d_freed: i64 = conn
            .query_row("SELECT COUNT(*) FROM notice WHERE session='D' AND kind='lease.freed'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(d_freed, 0, "D must not be told a.txt is free while C holds it");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn compensate_wait_grant_respects_source_edited_and_acquired_at_boundaries() {
        let base = std::path::Path::new("/tmp")
            .join(format!("tcas-waits-bounds-{}-{}", std::process::id(), tcas_sys::clock::now_ms()));
        let base = {
            std::fs::create_dir_all(&base).unwrap();
            std::fs::canonicalize(&base).unwrap()
        };
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let d = make_daemon(&base);
        {
            let conn = d.db();
            conn.execute(
                "INSERT INTO workspace(id, name, mode, opened_by, created_at, git_hooks) VALUES('ws1','repo',NULL,'user',1,0)",
                [],
            )
            .unwrap();
            crate::store::insert_root(
                &conn,
                &crate::store::RootRow {
                    workspace: "ws1".into(),
                    name: "repo".into(),
                    ord: 0,
                    path: repo.to_string_lossy().into_owned(),
                    ci: false,
                    added_by: "user".into(),
                    added_at: 1,
                },
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session(id, harness, state, started_at, last_seen_at) VALUES('B','manual','active',1,1)",
                [],
            )
            .unwrap();
            for (path, source, acquired_at, edited_at) in [
                ("cli.txt", Source::Cli, 1000, None),
                ("edited.txt", Source::Wait, 1000, Some(1005)),
                ("newer.txt", Source::Wait, 2000, None),
                ("exact.txt", Source::Wait, 1000, None),
            ] {
                crate::store::insert_lease(
                    &conn,
                    &crate::store::LeaseRow {
                        workspace: "ws1".into(),
                        root: "repo".into(),
                        path: path.into(),
                        path_key: path.into(),
                        is_prefix: false,
                        repo: None,
                        session: "B".into(),
                        state: tcas_core::lease::LeaseState::Active,
                        source,
                        brief: None,
                        acquired_at,
                        touched_at: acquired_at,
                        committed_at: None,
                        edited_at,
                        stalled_at: None,
                    },
                )
                .unwrap();
            }
        }

        let comp = WaitCompensation {
            ws_id: "ws1".into(),
            session: "B".into(),
            newly_granted: vec![
                ("repo".into(), "cli.txt".into(), false),
                ("repo".into(), "edited.txt".into(), false),
                ("repo".into(), "newer.txt".into(), false),
                ("repo".into(), "exact.txt".into(), false),
            ],
            granted_at: Some(1000),
            notice_id: None,
            event_seq: None,
            wanted: vec!["exact.txt".into()],
            started_at: 900,
        };
        compensate_wait_grant(&d, &comp, false);

        let rem: Vec<String> = crate::store::leases_ws(&d.db(), "ws1")
            .unwrap()
            .into_iter()
            .map(|l| l.path)
            .collect();
        assert_eq!(rem, vec!["cli.txt", "edited.txt", "newer.txt"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unix_socket_disconnect_on_wait_grant_rolls_back_and_wakes_next_waiter() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;

        let base = std::path::Path::new("/tmp")
            .join(format!("tcas-waits-sock-{}-{}", std::process::id(), tcas_sys::clock::now_ms()));
        let base = {
            std::fs::create_dir_all(&base).unwrap();
            std::fs::canonicalize(&base).unwrap()
        };
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        let d: &'static Daemon = Box::leak(Box::new(make_daemon(&base)));
        {
            let conn = d.db();
            conn.execute(
                "INSERT INTO workspace(id, name, mode, opened_by, created_at, git_hooks) VALUES('ws1','repo',NULL,'user',1,0)",
                [],
            )
            .unwrap();
            crate::store::insert_root(
                &conn,
                &crate::store::RootRow {
                    workspace: "ws1".into(),
                    name: "repo".into(),
                    ord: 0,
                    path: repo.to_string_lossy().into_owned(),
                    ci: false,
                    added_by: "user".into(),
                    added_at: 1,
                },
            )
            .unwrap();
            for sid in ["A", "B", "C"] {
                conn.execute(
                    "INSERT INTO session(id, harness, state, started_at, last_seen_at) VALUES(?1,'manual','active',1,1)",
                    [sid],
                )
                .unwrap();
            }
            // Session A initially holds `a.txt` explicitly so both B and C enter the wait queue.
            crate::store::insert_lease(
                &conn,
                &crate::store::LeaseRow {
                    workspace: "ws1".into(),
                    root: "repo".into(),
                    path: "a.txt".into(),
                    path_key: "a.txt".into(),
                    is_prefix: false,
                    repo: None,
                    session: "A".into(),
                    state: tcas_core::lease::LeaseState::Active,
                    source: Source::Cli,
                    brief: None,
                    acquired_at: tcas_sys::clock::now_ms(),
                    touched_at: tcas_sys::clock::now_ms(),
                    committed_at: None,
                    edited_at: None,
                    stalled_at: None,
                },
            )
            .unwrap();
        }

        // 1. Connect Waiter B and Waiter C on real UnixStream pairs.
        let (mut cli_b, srv_b) = UnixStream::pair().unwrap();
        let (mut cli_c, srv_c) = UnixStream::pair().unwrap();
        cli_c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        let req_b = json!({
            "v": tcas_core::proto::VERSION,
            "op": "lease.wait",
            "session": "B",
            "cwd": repo,
            "ancestors": [],
            "args": { "paths": ["a.txt"], "timeout": 30 }
        });
        writeln!(cli_b, "{req_b}").unwrap();
        cli_b.flush().unwrap();
        let h_b = std::thread::spawn(move || crate::server::serve_connection(d, srv_b));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while d.waits().list.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(d.waits().list.len(), 1);

        let req_c = json!({
            "v": tcas_core::proto::VERSION,
            "op": "lease.wait",
            "session": "C",
            "cwd": repo,
            "ancestors": [],
            "args": { "paths": ["a.txt"], "timeout": 30 }
        });
        writeln!(cli_c, "{req_c}").unwrap();
        cli_c.flush().unwrap();
        let h_c = std::thread::spawn(move || crate::server::serve_connection(d, srv_c));
        while d.waits().list.len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(d.waits().list.len(), 2);

        // 2. Disconnect B's Unix socket right as A releases `a.txt` and `evaluate` runs.
        drop(cli_b);
        {
            let conn = d.db();
            conn.execute("DELETE FROM lease WHERE workspace='ws1' AND session='A'", []).unwrap();
        }
        evaluate(d);

        h_b.join().unwrap();
        h_c.join().unwrap();

        let mut line = String::new();
        BufReader::new(&cli_c).read_line(&mut line).unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["result"]["outcome"], "granted", "{resp}");

        let conn = d.db();
        let held = crate::store::leases_ws(&conn, "ws1").unwrap();
        assert_eq!(held.len(), 1, "only C should hold a.txt: {held:?}");
        assert_eq!(held[0].session, "C");
        assert_eq!(held[0].source, Source::Wait);
        let b_notices: i64 = conn
            .query_row("SELECT COUNT(*) FROM notice WHERE session='B' AND kind='wait.granted'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(b_notices, 0, "disconnected waiter B must have zero lingering wait.granted notices");

        // 3. Also verify immediate-grant `write_resp` broken pipe compensation via `serve_connection`:
        // Free `a.txt`, send an immediate `lease.wait`, close client end BEFORE `serve_connection` writes reply.
        conn.execute("DELETE FROM lease WHERE workspace='ws1'", []).unwrap();
        drop(conn);
        let (mut cli_d, srv_d) = UnixStream::pair().unwrap();
        let req_d = json!({
            "v": tcas_core::proto::VERSION,
            "op": "lease.wait",
            "session": "D",
            "cwd": repo,
            "ancestors": [],
            "args": { "paths": ["a.txt"], "timeout": 30 }
        });
        writeln!(cli_d, "{req_d}").unwrap();
        cli_d.flush().unwrap();
        drop(cli_d);
        crate::server::serve_connection(d, srv_d);
        let after = crate::store::leases_ws(&d.db(), "ws1").unwrap();
        assert!(after.is_empty(), "disconnected immediate wait must not leak Source::Wait lease: {after:?}");

        let _ = std::fs::remove_dir_all(&base);
    }
}
