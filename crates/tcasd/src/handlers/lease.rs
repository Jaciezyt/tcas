//! `lease.*` (daemon-and-cli.md section 5, "租约").

use std::collections::{BTreeMap, HashSet};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::Duration;

use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};

use tcas_core::lease::{LeaseState, Source};
use tcas_core::proto::{AcquireResult, LeaseView, Outcome, ReleaseResult, Request, WhoEntry};
use tcas_core::{relpath, wait as wg};

use super::{args, notify_freed, with_tx_inner_freed};
use crate::daemon::{Caller, Daemon, Fail, R};
use crate::engine::{self, AcqReq, Ctx, Env};
use crate::store::{self, LeaseRow};
use crate::waits::{self, WaitCompensation, WaitEntry};

#[derive(Deserialize, Default)]
#[serde(default)]
struct AcquireArgs {
    paths: Vec<String>,
    brief: Option<String>,
}

fn require_brief(env: &Env, inputs: &[String], brief: &Option<String>) -> R<()> {
    let has = brief.as_deref().is_some_and(|b| !b.trim().is_empty());
    if has {
        return Ok(());
    }
    for i in inputs {
        if let Some(m) = env.resolve(i).managed
            && let Some(ws) = env.world.ws(&m.ws)
            && ws.cfg.brief.require
        {
            return Err(Fail::refused(
                "this workspace requires a brief:  --brief \"<one line: what you are changing and why>\"",
            ));
        }
    }
    Ok(())
}

pub fn acquire(env: &mut Env, req: &Request) -> R<Value> {
    let a: AcquireArgs = args(req)?;
    let sid = env.caller.require_session("tcas lease acquire")?.to_string();
    if store::session(env.c, &sid)?.is_some_and(|s| s.state.is_ended()) {
        return Err(Fail::refused(format!("session {sid} has ended")));
    }
    if a.paths.is_empty() {
        return Err(Fail::bad("give the paths to acquire"));
    }
    require_brief(env, &a.paths, &a.brief)?;
    let prev_broadcast = store::session(env.c, &sid)?.and_then(|s| s.broadcast_brief);
    let acq = engine::acquire(
        env,
        &AcqReq { session: &sid, inputs: &a.paths, source: Source::Cli, brief: a.brief, check_size: true, record_denial: true },
    )?;
    if acq.result.outcome == Outcome::Granted
        && !acq.result.granted.is_empty()
        && let Some(b) = acq.result.brief.clone()
        && Some(b.as_str()) != prev_broadcast.as_deref()
        && let Some(ws_id) = &acq.ws
        && let Some(ws) = env.world.ws(ws_id)
        && ws.cfg.brief.broadcast
    {
        let paths: Vec<String> = acq.result.granted.iter().map(|g| g.path.display.clone()).collect();
        for (member, state) in super::workspace::members(env, ws)? {
            if member != sid && state.is_live() {
                env.notice(
                    &member,
                    "lease.started",
                    json!({ "workspace": ws_id, "by": sid, "paths": paths, "brief": b }),
                )?;
            }
        }
        env.c.execute("UPDATE session SET broadcast_brief=?2 WHERE id=?1", params![sid, b])?;
    }
    Ok(serde_json::to_value(acq.result).unwrap())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WaitArgs {
    paths: Vec<String>,
    brief: Option<String>,
    timeout: Option<u64>,
    /// Set when re-registering after tcasd restarted.
    started_at: Option<i64>,
}

/// Checks whether the client socket was hung up or erred (`POLLHUP|POLLERR`),
/// polling `POLLOUT` (whether the server can still send the wait reply) so
/// macOS XNU and Linux both report `POLLHUP` on full disconnect while keeping
/// a `SHUT_WR` half-closed client (still waiting to read its reply) alive.
fn peer_closed(stream: &UnixStream) -> bool {
    let mut pfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid single pollfd struct and timeout 0 does not block.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
}

/// `lease.wait`: the response is sent when the wait ends (leases.md section 7).
/// `d.waits()` is never held across database transactions or `git` subprocesses.
/// When granting, returns an optional [`WaitCompensation`] so the socket layer
/// can also roll back the grant if writing the reply fails with broken pipe.
pub fn wait(d: &'static Daemon, req: &Request, stream: &UnixStream) -> R<(Value, Option<WaitCompensation>)> {
    let a: WaitArgs = args(req)?;
    if peer_closed(stream) {
        return Err(Fail::new("cancelled", "the client went away"));
    }
    let summary = d.waits().summary();
    let ((sid, acq, deadline, started_at, granted_at, granted_event_seq, cwd, brief_sanitized, holder_keys, turn), freed) =
        with_tx_inner_freed(d, req, summary, |env| {
            let sid = env.caller.require_session("tcas lease wait")?.to_string();
            if store::session(env.c, &sid)?.is_some_and(|s| s.state.is_ended()) {
                return Err(Fail::refused(format!("session {sid} has ended")));
            }
            let turn = engine::session_turn(env.c, &sid);
            if a.paths.is_empty() {
                return Err(Fail::bad("give the paths to wait for"));
            }
            let acq = engine::acquire(
                env,
                &AcqReq {
                    session: &sid,
                    inputs: &a.paths,
                    source: Source::Wait,
                    brief: a.brief.clone(),
                    check_size: true,
                    record_denial: false,
                },
            )?;
            let ws = acq.ws.as_ref().and_then(|w| env.world.ws(w));
            let (def, max) = ws.map(|w| (w.cfg.wait.default_timeout_secs, w.cfg.wait.max_timeout_secs)).unwrap_or((1800, 14400));
            let max_chars = ws.map(|w| w.cfg.brief.max_chars).unwrap_or(200);
            let brief_sanitized = a.brief.as_deref().and_then(|b| tcas_core::brief::sanitize(b, max_chars));
            let timeout_ms = tcas_sys::clock::secs_to_ms(a.timeout.unwrap_or(def).min(max));
            let started_at = a.started_at.filter(|s| *s <= env.now).unwrap_or(env.now);
            let deadline = started_at.saturating_add(timeout_ms);
            let granted_event_seq = if acq.result.outcome == Outcome::Granted && !acq.result.wanted.is_empty() {
                Some(store::event_id(
                    env.c,
                    env.now,
                    acq.ws.as_deref(),
                    Some(&sid),
                    "wait.granted",
                    json!({ "paths": acq.result.wanted.iter().map(|p| p.display.clone()).collect::<Vec<_>>(), "waited_ms": (env.now - started_at).max(0), "turn": turn }),
                )?)
            } else {
                None
            };
            let holder_keys: Vec<(String, tcas_core::proto::PathRef, String)> = acq
                .holders
                .iter()
                .map(|(h, _, held)| {
                    let ci = ws.is_some_and(|w| w.ci(&held.root));
                    let k = relpath::key(&held.path, ci);
                    (h.clone(), held.clone(), k)
                })
                .collect();
            Ok((sid, acq, deadline, started_at, env.now, granted_event_seq, env.cwd.clone(), brief_sanitized, holder_keys, turn))
        })?;
    notify_freed(d, freed);

    let now = tcas_sys::clock::now_ms();
    let ws_id = acq.ws.clone().unwrap_or_default();
    let mut result = acq.result;
    if result.outcome != Outcome::Denied {
        if result.outcome == Outcome::Granted {
            let wanted: Vec<String> = result.wanted.iter().map(|p| p.display.clone()).collect();
            let comp = WaitCompensation {
                ws_id: ws_id.clone(),
                session: sid.clone(),
                newly_granted: waits::newly_granted_from(&result),
                granted_at: Some(granted_at),
                notice_id: None,
                event_seq: granted_event_seq,
                wanted,
                started_at,
            };
            if peer_closed(stream) {
                waits::compensate_wait_grant(d, &comp, true);
                return Err(Fail::new("cancelled", "the client went away"));
            }
            result.waited_ms = Some((now - started_at).max(0));
            return Ok((serde_json::to_value(result).unwrap(), Some(comp)));
        }
        return Ok((serde_json::to_value(result).unwrap(), None));
    }

    if now >= deadline {
        result.outcome = Outcome::Timeout;
        result.waited_ms = Some((now - started_at).max(0));
        let conn = d.db();
        let _ = store::event(
            &conn,
            now,
            Some(&ws_id),
            Some(&sid),
            "wait.timeout",
            json!({ "paths": result.wanted.iter().map(|p| p.display.clone()).collect::<Vec<_>>(), "waited_ms": (now - started_at).max(0), "turn": turn }),
        );
        let _ = store::notice(&conn, now, &sid, "wait.timeout", json!({ "workspace": ws_id, "result": result }));
        return Ok((serde_json::to_value(result).unwrap(), None));
    }

    // Snapshot HEAD commit hashes without holding `d.waits()` or `d.db()`.
    let snapshot: Vec<_> = result
        .wanted
        .iter()
        .filter(|p| !p.is_dir)
        .map(|p| (p.clone(), waits::last_commit(d, &p.abs)))
        .collect();

    // Deadlock check and registration under `d.waits()` (pure in-memory).
    let (tx, rx) = mpsc::channel();
    let wanted_displays: Vec<String> = result.wanted.iter().map(|p| p.display.clone()).collect();
    let reg = {
        let mut list = d.waits();
        let g = waits::graph_with(&list, &sid, &acq.holders);
        if let Some(cycle) = wg::cycle_through(&g, &sid) {
            Err(waits::describe(&list, &sid, Some((&sid, &acq.holders)), &cycle))
        } else {
            list.next_id += 1;
            let id = list.next_id;
            list.list.push(WaitEntry {
                id,
                session: sid.clone(),
                ws: ws_id.clone(),
                cwd,
                inputs: a.paths.clone(),
                wanted: wanted_displays.clone(),
                wanted_refs: result.wanted.clone(),
                brief: a.brief.clone(),
                started_at,
                deadline,
                edges: acq.holders,
                next_change: acq.next_change,
                snapshot,
                tx,
            });
            Ok(id)
        }
    };

    let id = match reg {
        Err(cycle) => {
            let mut r = AcquireResult::new(Outcome::Deadlock);
            r.session = sid.clone();
            r.wanted = result.wanted.clone();
            r.blockers = result.blockers.clone();
            r.cycle = cycle;
            let conn = d.db();
            store::event(
                &conn,
                now,
                Some(&ws_id),
                Some(&sid),
                "wait.deadlock",
                json!({ "paths": r.wanted.iter().map(|p| p.display.clone()).collect::<Vec<_>>(), "waited_ms": 0, "cycle": r.cycle, "at": "registration", "turn": turn }),
            )?;
            let _ = store::notice(&conn, now, &sid, "wait.deadlock", json!({ "workspace": ws_id, "result": r }));
            return Ok((serde_json::to_value(r).unwrap(), None));
        }
        Ok(id) => id,
    };

    let db_reg: R<()> = (|| {
        let conn = d.db();
        store::event(
            &conn,
            now,
            Some(&ws_id),
            Some(&sid),
            if a.started_at.is_some() { "wait.resumed" } else { "wait.started" },
            json!({ "paths": wanted_displays, "brief": a.brief, "turn": turn }),
        )?;
        let mut by_holder: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (holder, held, held_key) in &holder_keys {
            if store::session(&conn, holder)?.is_none_or(|s| s.state.is_ended()) {
                continue;
            }
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO wait_notified(waiter, holder, workspace, root, path_key) VALUES(?1,?2,?3,?4,?5)",
                params![sid, holder, ws_id, held.root, held_key],
            )?;
            if inserted > 0 {
                let paths = by_holder.entry(holder.clone()).or_default();
                if !paths.contains(&held.display) {
                    paths.push(held.display.clone());
                }
            }
        }
        for (holder, paths) in by_holder {
            store::notice(
                &conn,
                now,
                &holder,
                "wait.waiting",
                json!({ "workspace": ws_id, "by": sid, "paths": paths, "brief": brief_sanitized }),
            )?;
        }
        Ok(())
    })();
    if let Err(e) = db_reg {
        let _ = d.waits().remove(id);
        return Err(e);
    }
    d.kick();

    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(msg) => {
                if msg.result.outcome == Outcome::Granted {
                    let comp = WaitCompensation {
                        ws_id: ws_id.clone(),
                        session: sid.clone(),
                        newly_granted: waits::newly_granted_from(&msg.result),
                        granted_at: msg.granted_at,
                        notice_id: msg.notice_id,
                        event_seq: msg.event_seq,
                        wanted: wanted_displays.clone(),
                        started_at,
                    };
                    if peer_closed(stream) {
                        waits::compensate_wait_grant(d, &comp, true);
                        return Err(Fail::new("cancelled", "the client went away"));
                    }
                    return Ok((serde_json::to_value(msg.result).unwrap(), Some(comp)));
                }
                return Ok((serde_json::to_value(msg.result).unwrap(), None));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Fail::new("retry", "the wait was dropped; register it again")),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if peer_closed(stream) {
                    let removed = d.waits().remove(id);
                    let now = tcas_sys::clock::now_ms();
                    if let Some(w) = removed {
                        let conn = d.db();
                        let _ = store::event(
                            &conn,
                            now,
                            Some(&w.ws),
                            Some(&w.session),
                            "wait.cancelled",
                            json!({ "paths": w.wanted, "waited_ms": (now - w.started_at).max(0) }),
                        );
                    } else if let Ok(msg) = rx.try_recv()
                        && msg.result.outcome == Outcome::Granted
                    {
                        let comp = WaitCompensation {
                            ws_id: ws_id.clone(),
                            session: sid.clone(),
                            newly_granted: waits::newly_granted_from(&msg.result),
                            granted_at: msg.granted_at,
                            notice_id: msg.notice_id,
                            event_seq: msg.event_seq,
                            wanted: wanted_displays.clone(),
                            started_at,
                        };
                        waits::compensate_wait_grant(d, &comp, true);
                    }
                    return Err(Fail::new("cancelled", "the client went away"));
                }
            }
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReleaseArgs {
    paths: Vec<String>,
    all: bool,
    force: bool,
}

fn select_by_kind<'a>(
    candidates: Vec<&'a LeaseRow>,
    r_is_dir: bool,
    input: &str,
) -> Vec<&'a LeaseRow> {
    if input.ends_with('/') && candidates.iter().any(|l| l.is_prefix) {
        candidates.into_iter().filter(|l| l.is_prefix).collect()
    } else if candidates.iter().any(|l| l.is_prefix == r_is_dir) {
        candidates.into_iter().filter(|l| l.is_prefix == r_is_dir).collect()
    } else if input.ends_with('/') {
        candidates.into_iter().filter(|l| l.is_prefix).collect()
    } else {
        candidates
    }
}

pub fn release(env: &mut Env, req: &Request) -> R<Value> {
    let a: ReleaseArgs = args(req)?;
    if a.force {
        return force_release(env, &a.paths);
    }
    let sid = env.caller.require_session("tcas lease release")?.to_string();
    if a.paths.is_empty() && !a.all {
        return Err(Fail::bad("give the paths to release, or --all"));
    }
    let mut res = ReleaseResult { released: vec![], kept: vec![], released_dirty: vec![], not_held: vec![], unmanaged: vec![] };
    let mine = store::leases_session(env.c, &sid)?;
    let mut by_ws: BTreeMap<String, Vec<&LeaseRow>> = BTreeMap::new();
    for l in &mine {
        by_ws.entry(l.workspace.clone()).or_default().push(l);
    }
    let mut dirty: HashSet<(String, String, String)> = HashSet::new();
    for (wid, ls) in &by_ws {
        if let Some(ws) = env.world.ws(wid) {
            for (r, k) in engine::dirty_of(env, ws, ls) {
                dirty.insert((wid.clone(), r, k));
            }
        }
    }
    let is_dirty = |l: &LeaseRow| !l.is_prefix && dirty.contains(&(l.workspace.clone(), l.root.clone(), l.path_key.clone()));
    let mut gone: HashSet<(String, String, String, bool)> = HashSet::new();
    let drop_lease = |env: &Env, l: &LeaseRow, gone: &mut HashSet<(String, String, String, bool)>| -> R<bool> {
        if gone.insert((l.workspace.clone(), l.root.clone(), l.path_key.clone(), l.is_prefix)) {
            engine::release(env, l, "released", None)?;
            return Ok(true);
        }
        Ok(false)
    };

    if a.all {
        for l in &mine {
            let Some(ws) = env.world.ws(&l.workspace) else { continue };
            let pr = ws.path_ref(&l.root, &l.path, l.is_prefix);
            if !l.is_prefix && is_dirty(l) {
                res.kept.push(pr);
            } else if drop_lease(env, l, &mut gone)? {
                res.released.push(pr);
            }
        }
    }
    for input in &a.paths {
        let r = env.resolve(input);
        let Some(m) = r.managed.clone() else {
            res.unmanaged.extend(r.unmanaged_view());
            continue;
        };
        let ws = env.world.ws(&m.ws).cloned().ok_or_else(|| Fail::bad("workspace vanished"))?;
        let candidates: Vec<&LeaseRow> =
            mine.iter().filter(|l| l.workspace == m.ws && l.root == m.root && l.path_key == m.key).collect();
        let exact = select_by_kind(candidates, r.is_dir, input);
        if exact.is_empty() {
            if !a.all {
                res.not_held.push(ws.display(&m.root, &m.rel, r.is_dir));
            }
            continue;
        }
        for l in exact {
            let pr = ws.path_ref(&l.root, &l.path, l.is_prefix);
            if l.is_prefix {
                if drop_lease(env, l, &mut gone)? {
                    res.released.push(pr);
                }
                // Own file leases below: clean ones go, dirty ones stay.
                for f in mine.iter().filter(|f| {
                    !f.is_prefix && f.workspace == l.workspace && f.root == l.root && relpath::contains(&l.path_key, &f.path_key)
                }) {
                    let fp = ws.path_ref(&f.root, &f.path, false);
                    if f.repo.is_some() && is_dirty(f) {
                        if !res.kept.contains(&fp) {
                            res.kept.push(fp);
                        }
                    } else if drop_lease(env, f, &mut gone)? {
                        res.released.push(fp);
                    }
                }
            } else {
                let was_dirty = l.repo.is_some() && is_dirty(l);
                if drop_lease(env, l, &mut gone)? {
                    res.kept.retain(|k| k != &pr);
                    if was_dirty { res.released_dirty.push(pr) } else { res.released.push(pr) }
                }
            }
        }
    }
    Ok(serde_json::to_value(res).unwrap())
}

fn force_release(env: &mut Env, paths: &[String]) -> R<Value> {
    env.caller.require_user("tcas lease release --force")?;
    if paths.is_empty() {
        return Err(Fail::bad("give the paths to release"));
    }
    let mut res = ReleaseResult { released: vec![], kept: vec![], released_dirty: vec![], not_held: vec![], unmanaged: vec![] };
    for input in paths {
        let r = env.resolve(input);
        let Some(m) = r.managed.clone() else {
            res.unmanaged.extend(r.unmanaged_view());
            continue;
        };
        let ws = env.world.ws(&m.ws).cloned().ok_or_else(|| Fail::bad("workspace vanished"))?;
        let all_ws = store::leases_ws(env.c, &m.ws)?;
        let candidates: Vec<&LeaseRow> =
            all_ws.iter().filter(|l| l.root == m.root && l.path_key == m.key).collect();
        let found = select_by_kind(candidates, r.is_dir, input);
        if found.is_empty() {
            res.not_held.push(ws.display(&m.root, &m.rel, r.is_dir));
        }
        for l in found {
            let dirty = !l.is_prefix && engine::dirty_of(env, &ws, &[l]).contains(&(l.root.clone(), l.path_key.clone()));
            engine::release(env, l, "forced", Some("user"))?;
            env.notice(
                &l.session,
                "lease.revoked",
                json!({ "workspace": ws.row.id, "path": ws.display(&l.root, &l.path, l.is_prefix), "by": "user" }),
            )?;
            let pr = ws.path_ref(&l.root, &l.path, l.is_prefix);
            if dirty { res.released_dirty.push(pr) } else { res.released.push(pr) }
        }
    }
    Ok(serde_json::to_value(res).unwrap())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ListArgs {
    all: bool,
    workspace: Option<String>,
}

/// Views of leases with their git state; one `git status` per checkout.
pub fn views(env: &Env, leases: &[LeaseRow]) -> R<Vec<LeaseView>> {
    let ctx = Ctx::load(env.c)?;
    let mut by_ws: BTreeMap<String, Vec<&LeaseRow>> = BTreeMap::new();
    for l in leases {
        by_ws.entry(l.workspace.clone()).or_default().push(l);
    }
    let mut out = Vec::new();
    for (wid, ls) in by_ws {
        let Some(ws) = env.world.ws(&wid) else { continue };
        let dirty = engine::dirty_of(env, ws, &ls);
        for l in ls {
            let dv = if l.is_prefix || l.repo.is_none() { None } else { Some(dirty.contains(&(l.root.clone(), l.path_key.clone()))) };
            let mut v = engine::lease_view(env, ws, l, &ctx, dv);
            if l.is_prefix {
                v.files = Some(engine::tracked_under(env, ws, &l.root, &l.path).len());
            }
            out.push(v);
        }
    }
    Ok(out)
}

pub fn list(env: &mut Env, req: &Request) -> R<Value> {
    let a: ListArgs = args(req)?;
    let mut leases = match (&env.caller, a.all) {
        (Caller::Session(s), false) => store::leases_session(env.c, s)?,
        _ => store::leases_all(env.c)?,
    };
    if let Some(spec) = &a.workspace {
        let ws = env.ws_for(Some(spec))?.row.id.clone();
        leases.retain(|l| l.workspace == ws);
    }
    Ok(serde_json::to_value(views(env, &leases)?).unwrap())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WhoArgs {
    paths: Vec<String>,
}

pub fn who(env: &mut Env, req: &Request) -> R<Value> {
    let a: WhoArgs = args(req)?;
    if a.paths.is_empty() {
        return Err(Fail::bad("give the paths to look up"));
    }
    let mut out = Vec::new();
    for input in &a.paths {
        let r = env.resolve(input);
        let Some(m) = r.managed.clone() else {
            out.push(WhoEntry { input: input.clone(), path: None, unmanaged: r.unmanaged_view(), leases: vec![] });
            continue;
        };
        let ws = env.world.ws(&m.ws).cloned().ok_or_else(|| Fail::bad("workspace vanished"))?;
        let hits: Vec<LeaseRow> = store::leases_ws(env.c, &m.ws)?
            .into_iter()
            .filter(|l| l.root == m.root && relpath::intersects(&l.path_key, l.is_prefix, &m.key, r.is_dir))
            .collect();
        out.push(WhoEntry {
            input: input.clone(),
            path: Some(ws.path_ref(&m.root, &m.rel, r.is_dir)),
            unmanaged: None,
            leases: views(env, &hits)?,
        });
    }
    Ok(serde_json::to_value(out).unwrap())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GrantArgs {
    session: String,
    paths: Vec<String>,
    brief: Option<String>,
}

pub fn grant(env: &mut Env, req: &Request) -> R<Value> {
    let a: GrantArgs = args(req)?;
    env.caller.require_user("tcas lease grant")?;
    let s = engine::find_session(env.c, &a.session)?;
    if s.state.is_ended() {
        return Err(Fail::refused(format!("session {} has ended", s.id)));
    }
    if a.paths.is_empty() {
        return Err(Fail::bad("give the paths to grant"));
    }
    let brief = a.brief.map(|b| b.trim().to_string()).filter(|b| !b.is_empty());
    let acq = engine::acquire(
        env,
        &AcqReq { session: &s.id, inputs: &a.paths, source: Source::Grant, brief: brief.clone(), check_size: false, record_denial: true },
    )?;
    if acq.result.outcome == Outcome::Granted && !acq.result.granted.is_empty() {
        env.notice(
            &s.id,
            "lease.granted_by_user",
            json!({
                "workspace": acq.ws,
                "paths": acq.result.granted.iter().map(|g| g.path.display.clone()).collect::<Vec<_>>(),
                "brief": brief,
            }),
        )?;
    }
    Ok(serde_json::to_value(acq.result).unwrap())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TransferArgs {
    paths: Vec<String>,
    to: String,
}

pub fn transfer(env: &mut Env, req: &Request) -> R<Value> {
    let a: TransferArgs = args(req)?;
    env.caller.require_user("tcas lease transfer")?;
    let to = engine::find_session(env.c, &a.to)?;
    if to.state.is_ended() {
        return Err(Fail::refused(format!("session {} has ended", to.id)));
    }
    let mut not_held = Vec::new();
    let mut unmanaged = Vec::new();
    let mut plan: Vec<LeaseRow> = Vec::new();
    let mut planned_keys: HashSet<(String, String, String, bool)> = HashSet::new();

    for input in &a.paths {
        let r = env.resolve(input);
        let Some(m) = r.managed.clone() else {
            unmanaged.extend(r.unmanaged_view());
            continue;
        };
        let ws = env.world.ws(&m.ws).cloned().ok_or_else(|| Fail::bad("workspace vanished"))?;
        let all_ws = store::leases_ws(env.c, &m.ws)?;
        let candidates: Vec<&LeaseRow> =
            all_ws.iter().filter(|l| l.root == m.root && l.path_key == m.key).collect();
        let found = select_by_kind(candidates, r.is_dir, input);
        if found.is_empty() {
            not_held.push(ws.display(&m.root, &m.rel, r.is_dir));
            continue;
        }
        for l in found {
            if l.session == to.id {
                continue;
            }
            if planned_keys.insert((l.workspace.clone(), l.root.clone(), l.path_key.clone(), l.is_prefix)) {
                plan.push(l.clone());
            }
            // Moving a directory lease moves the holder's sub-leases under it
            // together so parent and child leases never split across sessions.
            if l.is_prefix {
                for child in &all_ws {
                    if child.session == l.session
                        && child.root == l.root
                        && relpath::contains(&l.path_key, &child.path_key)
                        && planned_keys.insert((
                            child.workspace.clone(),
                            child.root.clone(),
                            child.path_key.clone(),
                            child.is_prefix,
                        ))
                    {
                        plan.push(child.clone());
                    }
                }
            }
        }
    }

    // Verify mutual exclusion invariants before mutating any row:
    // 1. A lease cannot be separated from an enclosing directory lease still
    //    retained by its current holder.
    // 2. After transfer, `to.id` must not overlap with any remaining lease of
    //    another session.
    for l in &plan {
        let ws = env.world.ws(&l.workspace).cloned().ok_or_else(|| Fail::bad("workspace vanished"))?;
        for other in store::leases_ws(env.c, &l.workspace)? {
            if other.root != l.root {
                continue;
            }
            if planned_keys.contains(&(
                other.workspace.clone(),
                other.root.clone(),
                other.path_key.clone(),
                other.is_prefix,
            )) {
                continue;
            }
            if other.session == l.session && other.is_prefix && relpath::contains(&other.path_key, &l.path_key) {
                let child_disp = ws.display(&l.root, &l.path, l.is_prefix);
                let dir_disp = ws.display(&other.root, &other.path, true);
                return Err(Fail::refused(format!(
                    "cannot transfer {child_disp} while {} still holds enclosing directory {dir_disp}; transfer {dir_disp} instead",
                    tcas_core::human::short_session(&l.session)
                )));
            }
            if other.session != to.id
                && relpath::intersects(&other.path_key, other.is_prefix, &l.path_key, l.is_prefix)
            {
                let child_disp = ws.display(&l.root, &l.path, l.is_prefix);
                let other_disp = ws.display(&other.root, &other.path, other.is_prefix);
                return Err(Fail::refused(format!(
                    "cannot transfer {child_disp} to {}: overlaps {other_disp} held by {}",
                    tcas_core::human::short_session(&to.id),
                    tcas_core::human::short_session(&other.session)
                )));
            }
        }
    }

    let mut moved = Vec::new();
    for l in plan {
        let ws = env.world.ws(&l.workspace).cloned().ok_or_else(|| Fail::bad("workspace vanished"))?;
        engine::clear_stalled_mark(env, &l, "transferred")?;
        engine::clear_holder_hints(env.c, &l.workspace, &l.root, &l.path_key, &l.session, l.is_prefix)?;
        env.c.execute(
            "UPDATE lease SET session=?4, state=?7, touched_at=?5, edited_at=NULL, stalled_at=NULL \
             WHERE workspace=?1 AND root=?2 AND path_key=?3 AND is_prefix=?6",
            params![l.workspace, l.root, l.path_key, to.id, env.now, l.is_prefix as i64, LeaseState::Active.as_str()],
        )?;
        let disp = ws.display(&l.root, &l.path, l.is_prefix);
        env.event(
            Some(&l.workspace),
            Some(&to.id),
            "lease.transferred",
            json!({
                "root": l.root,
                "path": l.path,
                "is_prefix": l.is_prefix,
                "from": l.session,
                "to": to.id,
                "was": l.state.as_str(),
            }),
        )?;
        env.notice(&l.session, "lease.transferred_away", json!({ "workspace": ws.row.id, "path": disp, "to": to.id }))?;
        env.notice(&to.id, "lease.transferred_to_you", json!({ "workspace": ws.row.id, "path": disp, "from": l.session }))?;
        moved.push(json!({ "path": ws.path_ref(&l.root, &l.path, l.is_prefix), "from": l.session }));
    }
    Ok(json!({ "to": to.id, "moved": moved, "not_held": not_held, "unmanaged": unmanaged }))
}

#[cfg(test)]
mod tests {
    use super::peer_closed;
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    #[test]
    fn peer_closed_distinguishes_half_close_from_disconnect() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let (client, server) = UnixStream::pair().unwrap();
        assert!(!peer_closed(&server));
        client.shutdown(Shutdown::Write).unwrap();
        assert!(!peer_closed(&server), "half-closed socketpair must not look disconnected");
        drop(client);
        assert!(peer_closed(&server), "dropped socketpair must report POLLHUP");

        // Also verify `UnixListener::accept` sockets (which behave differently from
        // `socketpair` on macOS XNU when `events == 0`).
        let dir = std::path::Path::new("/tmp")
            .join(format!("tcas-poll-test-{}-{}", std::process::id(), tcas_sys::clock::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let mut cli = UnixStream::connect(&sock).unwrap();
        let (mut srv, _) = listener.accept().unwrap();
        cli.write_all(b"ping\n").unwrap();
        let mut buf = [0u8; 5];
        srv.read_exact(&mut buf).unwrap();
        assert!(!peer_closed(&srv));
        cli.shutdown(Shutdown::Write).unwrap();
        assert!(!peer_closed(&srv), "accepted socket with SHUT_WR client must stay open");
        drop(cli);
        assert!(peer_closed(&srv), "accepted socket with closed client must report POLLHUP");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
