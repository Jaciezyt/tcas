//! Session liveness and cleanup (daemon-and-cli.md section 2).

use std::collections::HashMap;
use std::time::Duration;

use rusqlite::params;
use tcas_core::lease::{LeaseState, SessionState};
use tcas_core::proto::Request;

pub use tcas_core::lease::CLEAR_HANDOFF_MS;

use crate::daemon::{Daemon, log};
use crate::engine;
use crate::handlers;
use crate::store;

const ENDED_RETENTION_MS: i64 = 7 * 24 * 3600 * 1000;

/// Ends sessions whose process is gone, and reclaims active leases left behind
/// by `/clear`-ended sessions that never received a replacement start.
/// Sessions without a recorded process (set by hand with `TCAS_SESSION`) are skipped.
pub fn check(d: &'static Daemon) {
    check_with_handoff_ms(d, CLEAR_HANDOFF_MS);
}

pub fn check_with_handoff_ms(d: &'static Daemon, clear_handoff_ms: i64) {
    let scan_now = tcas_sys::clock::now_ms();
    let (dead, expired_clear): (Vec<String>, Vec<String>) = {
        let conn = d.db();
        let Ok(all) = store::sessions(&conn) else { return };
        let active_holders: std::collections::HashSet<String> = store::leases_all(&conn)
            .unwrap_or_default()
            .into_iter()
            .filter(|l| l.state == LeaseState::Active)
            .map(|l| l.session)
            .collect();
        let mut dead = Vec::new();
        let mut expired_clear = Vec::new();
        for s in all {
            if s.state.is_live() {
                if let (Some(pid), Some(st)) = (s.pid, s.pid_started_at)
                    && !tcas_sys::proc::alive(pid, st)
                {
                    dead.push(s.id);
                }
            } else if s.state.clear_handoff_expired(s.ended_at, scan_now, clear_handoff_ms)
                && active_holders.contains(&s.id)
            {
                expired_clear.push(s.id);
            }
        }
        (dead, expired_clear)
    };
    for sid in dead {
        let req = Request {
            v: tcas_core::proto::VERSION,
            op: "internal.end".into(),
            session: None,
            cwd: "/".into(),
            ancestors: vec![],
            args: serde_json::Value::Null,
        };
        let r = handlers::with_tx_inner_freed(d, &req, HashMap::new(), |env| {
            // Re-verify inside the transaction to prevent TOCTOU killing a session
            // that resumed under a new PID or already ended since the snapshot.
            let Some(s) = store::session(env.c, &sid)? else { return Ok(false) };
            if s.state.is_ended() {
                return Ok(false);
            }
            let still_dead = match (s.pid, s.pid_started_at) {
                (Some(pid), Some(st)) => !tcas_sys::proc::alive(pid, st),
                _ => false,
            };
            if !still_dead {
                return Ok(false);
            }
            engine::end_session(env, &sid, "process_gone")?;
            Ok(true)
        });
        match r {
            Err(e) => log(format!("ending {sid}: {}", e.message)),
            Ok((true, freed)) => {
                log(format!("session {sid} ended: process gone"));
                handlers::notify_freed(d, freed);
            }
            Ok((false, _)) => {}
        }
    }
    for sid in expired_clear {
        let req = Request {
            v: tcas_core::proto::VERSION,
            op: "internal.clear_expire".into(),
            session: None,
            cwd: "/".into(),
            ancestors: vec![],
            args: serde_json::Value::Null,
        };
        let r = handlers::with_tx_inner_freed(d, &req, HashMap::new(), |env| {
            let Some(s) = store::session(env.c, &sid)? else { return Ok(false) };
            if !s.state.clear_handoff_expired(s.ended_at, env.now, clear_handoff_ms) {
                return Ok(false);
            }
            engine::expire_ended_session_active_leases(env, &sid)
        });
        match r {
            Err(e) => log(format!("expiring clear handoff {sid}: {}", e.message)),
            Ok((true, freed)) => {
                log(format!("session {sid}: reclaimed active leases after /clear handoff timeout"));
                handlers::notify_freed(d, freed);
            }
            Ok((false, _)) => {}
        }
    }
    let waiting = d.waits().summary();
    let req = Request { v: tcas_core::proto::VERSION, op: "internal.stalled".into(), session: None, cwd: "/".into(), ancestors: vec![], args: serde_json::Value::Null };
    if let Ok(((), freed)) = handlers::with_tx_inner_freed(d, &req, waiting, |env| {
        for ws in env.world.wss.clone() {
            engine::sync_stalled(env, &ws)?;
        }
        Ok(())
    }) {
        handlers::notify_freed(d, freed);
    }
    let now = tcas_sys::clock::now_ms();
    crate::reconcile::prune(d, now);
    let retention = tcas_sys::clock::days_to_ms(d.global().cfg.daemon.event_retention_days);
    let conn = d.db();
    let handoff_cutoff = now.saturating_sub(clear_handoff_ms);
    let ended = SessionState::Ended.as_str();
    let _ = conn.execute(
        "DELETE FROM session_ws WHERE session IN (SELECT id FROM session WHERE state=?1 AND (ended_at IS NULL OR ended_at <= ?2))",
        params![ended, handoff_cutoff],
    );
    let _ = conn.execute(
        "DELETE FROM read_hint WHERE session IN (SELECT id FROM session WHERE state=?1 AND (ended_at IS NULL OR ended_at <= ?2)) \
         OR holder IN (SELECT id FROM session WHERE state=?1 AND (ended_at IS NULL OR ended_at <= ?2) \
                        AND id NOT IN (SELECT session FROM lease))",
        params![ended, handoff_cutoff],
    );
    let _ = conn.execute(
        "DELETE FROM wait_notified WHERE waiter IN (SELECT id FROM session WHERE state=?1 AND (ended_at IS NULL OR ended_at <= ?2)) \
         OR holder IN (SELECT id FROM session WHERE state=?1 AND (ended_at IS NULL OR ended_at <= ?2) \
                        AND id NOT IN (SELECT session FROM lease))",
        params![ended, handoff_cutoff],
    );
    let old: Vec<String> = conn
        .prepare("SELECT id FROM session WHERE state=?1 AND ended_at < ?2 AND id NOT IN (SELECT session FROM lease)")
        .and_then(|mut st| st.query_map(params![ended, now.saturating_sub(ENDED_RETENTION_MS)], |r| r.get(0))?.collect())
        .unwrap_or_default();
    for id in &old {
        if conn.execute("DELETE FROM session WHERE id=?1", [id]).is_ok() {
            crate::daemon::unmark(&d.home, id);
        }
    }
    let _ = conn.execute("DELETE FROM notice WHERE session NOT IN (SELECT id FROM session)", []);
    let _ = conn.execute("DELETE FROM outside_edit WHERE session NOT IN (SELECT id FROM session)", []);
    let _ = conn.execute("DELETE FROM interest WHERE session NOT IN (SELECT id FROM session)", []);
    let _ = conn.execute("DELETE FROM session_ws WHERE session NOT IN (SELECT id FROM session)", []);
    let _ = conn.execute(
        "DELETE FROM read_hint WHERE session NOT IN (SELECT id FROM session) OR holder NOT IN (SELECT id FROM session)",
        [],
    );
    let _ = conn.execute(
        "DELETE FROM wait_notified WHERE waiter NOT IN (SELECT id FROM session) OR holder NOT IN (SELECT id FROM session)",
        [],
    );
    let _ = conn.execute("DELETE FROM session_alias WHERE parent NOT IN (SELECT id FROM session)", []);
    if retention > 0 {
        let _ = conn.execute("DELETE FROM event WHERE at < ?1", [now.saturating_sub(retention)]);
    }
}

pub fn run(d: &'static Daemon) {
    loop {
        let secs = d.global().cfg.daemon.liveness_interval_secs.max(1);
        std::thread::sleep(Duration::from_secs(secs));
        if d.stopping.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        check(d);
        d.kick();
    }
}
