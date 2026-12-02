//! Shared daemon state, errors and caller identity.

use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex, MutexGuard, RwLock};
use std::time::SystemTime;

use rusqlite::Connection;
use serde_json::{Value, json};
use tcas_core::abspath;
use tcas_core::config::GlobalConfig;
use tcas_core::exempt::ExemptDir;
use tcas_core::lease::{LeaseState, SessionState};
use tcas_core::proto::code;
use tcas_sys::fsys;
use tcas_sys::home::Home;

use crate::git::Git;
use crate::store;
use crate::waits::Waits;

#[derive(Debug)]
pub struct Fail {
    pub code: String,
    pub message: String,
    pub detail: Option<Value>,
}

impl Fail {
    pub fn new(code: &str, message: impl Into<String>) -> Fail {
        Fail { code: code.into(), message: message.into(), detail: None }
    }

    pub fn bad(message: impl Into<String>) -> Fail {
        Fail::new(code::BAD_REQUEST, message)
    }

    pub fn refused(message: impl Into<String>) -> Fail {
        Fail::new(code::REFUSED, message)
    }

    /// Beyond what a session may do (exit code 6). `reason` is a sentence.
    pub fn user_only(reason: &str) -> Fail {
        Fail::new(code::USER_ONLY, format!("{reason} This is for the user to do: tell them what you need."))
    }

    pub fn with_detail(mut self, d: Value) -> Fail {
        self.detail = Some(d);
        self
    }
}

impl From<rusqlite::Error> for Fail {
    fn from(e: rusqlite::Error) -> Fail {
        Fail::new(code::INTERNAL, format!("database: {e}"))
    }
}

pub type R<T> = Result<T, Fail>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    User,
    Session(String),
}

impl Caller {
    pub fn session(&self) -> Option<&str> {
        match self {
            Caller::Session(s) => Some(s),
            Caller::User => None,
        }
    }

    pub fn is_user(&self) -> bool {
        matches!(self, Caller::User)
    }

    /// `user` or the session ID, as stored in `opened_by` and `added_by`.
    pub fn label(&self) -> String {
        match self {
            Caller::User => "user".into(),
            Caller::Session(s) => s.clone(),
        }
    }

    pub fn require_user(&self, what: &str) -> R<()> {
        if self.is_user() { Ok(()) } else { Err(Fail::user_only(&format!("{what} is only for the user."))) }
    }

    pub fn require_session(&self, what: &str) -> R<&str> {
        match self {
            Caller::Session(s) => Ok(s),
            Caller::User => Err(Fail::new(
                code::SESSION_ONLY,
                format!(
                    "{what} is for sessions; the user is not bound by leases. To act as a session, set \
                     TCAS_SESSION."
                ),
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Global {
    pub cfg: GlobalConfig,
    pub exempt: Vec<ExemptDir>,
    pub problems: Vec<String>,
    mtime: Option<SystemTime>,
}

pub struct Daemon {
    pub home: Home,
    pub db: Mutex<Connection>,
    pub git: Git,
    pub global: RwLock<Global>,
    pub waits: Mutex<Waits>,
    pub kick_flag: Mutex<bool>,
    pub kick_cv: Condvar,
    pub stopping: AtomicBool,
    pub started_at: i64,
    pub pid: i32,
    pub socket: PathBuf,
    /// Bash reconcile windows, in memory only (harness.md section 7).
    pub windows: Mutex<crate::reconcile::Windows>,
    /// Last written `workspaces.json` payload, to skip redundant disk writes.
    pub last_wsjson: Mutex<Option<String>>,
}

pub fn load_global(home: &Home) -> Global {
    let path = home.config();
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    let mut problems = Vec::new();
    let cfg = match std::fs::read_to_string(&path) {
        Ok(text) => match tcas_core::config::parse_global(&text) {
            Ok(c) => c,
            Err(e) => {
                problems.push(format!("{}: {e}", path.display()));
                GlobalConfig::default()
            }
        },
        Err(_) => GlobalConfig::default(),
    };
    let (exempt, p) = tcas_sys::exempt::global_list(&cfg, home);
    problems.extend(p);
    Global { cfg, exempt, problems, mtime }
}

impl Daemon {
    pub fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn waits(&self) -> MutexGuard<'_, Waits> {
        self.waits.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Taken after the database lock, never before it.
    pub fn windows(&self) -> MutexGuard<'_, crate::reconcile::Windows> {
        self.windows.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The global configuration, re-read when the file changed. The second
    /// value says it was re-read, so `workspaces.json` needs rewriting.
    pub fn global_checked(&self) -> (Global, bool) {
        let mtime = std::fs::metadata(self.home.config()).and_then(|m| m.modified()).ok();
        {
            let g = self.global.read().unwrap_or_else(|e| e.into_inner());
            if g.mtime == mtime {
                return (g.clone(), false);
            }
        }
        let fresh = load_global(&self.home);
        *self.global.write().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
        (fresh, true)
    }

    pub fn global(&self) -> Global {
        self.global_checked().0
    }

    /// Reads `config.toml` again after tcasd wrote it: a rewrite within the
    /// file system's time granularity keeps the modification time.
    pub fn reload_global(&self) -> Global {
        let fresh = load_global(&self.home);
        *self.global.write().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
        fresh
    }

    /// Wakes the wait evaluator.
    pub fn kick(&self) {
        let mut k = self.kick_flag.lock().unwrap_or_else(|e| e.into_inner());
        *k = true;
        self.kick_cv.notify_all();
    }
}

pub fn log(msg: impl AsRef<str>) {
    eprintln!("{} {}", tcas_sys::clock::stamp(tcas_sys::clock::now_ms()), msg.as_ref());
}

/// Session IDs look like `claude:7958…`; one set by hand may have no prefix.
pub fn harness_of(id: &str) -> String {
    match id.split_once(':') {
        Some((h, _)) if !h.is_empty() => h.to_string(),
        _ => "manual".into(),
    }
}

fn matched_ancestor(
    row: &store::SessionRow,
    ancestors: &[tcas_core::proto::ProcId],
) -> Option<tcas_core::proto::ProcId> {
    let pid = row.pid?;
    match row.pid_started_at {
        Some(st) => ancestors.iter().find(|a| a.pid == pid && (a.started_at - st).abs() <= 1).copied(),
        None => ancestors.iter().find(|a| a.pid == pid).copied(),
    }
}

/// Works out who sent a request (harness.md section 2) and records that the
/// session was seen. A session's own request brings it back to `active` and
/// readopts its orphaned leases (leases.md section 6, invariant 6).
///
/// An explicit `TCAS_SESSION` targeting another process's session is still
/// refused when the caller descends from any other registered session, but is
/// permitted as an external proxy for non-session callers (e.g. an outer
/// orchestrator such as `atcd` or a user terminal) without mutating the
/// target session's lifecycle state or resurrecting an `ended` session.
pub fn identify(
    c: &Connection,
    home: &Home,
    session: Option<&str>,
    ancestors: &[tcas_core::proto::ProcId],
    cwd: &str,
    now: i64,
) -> R<Caller> {
    // A subagent's command (AGY gives it its own ID, harness.md section 10)
    // runs as its live parent, and does not move the parent's directory.
    let mut subagent = false;
    let mut external_proxy = false;
    let mut seen_pid = None;
    let sid = match session.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            let aliased: Option<String> = c
                .query_row(
                    "SELECT a.parent FROM session_alias a JOIN session p ON p.id = a.parent \
                     WHERE a.alias=?1 AND p.state != ?2",
                    rusqlite::params![s, SessionState::Ended.as_str()],
                    |r| r.get(0),
                )
                .ok();
            subagent = aliased.is_some();
            let resolved = aliased.unwrap_or_else(|| s.to_string());
            if let Some(row) = store::session(c, &resolved)? {
                let matched = matched_ancestor(&row, ancestors);
                if matched.is_none() && (row.pid.is_some() || row.state.is_ended()) {
                    let caller_is_other_session = !ancestors.is_empty()
                        && store::sessions(c)?
                            .iter()
                            .any(|other| other.id != resolved && matched_ancestor(other, ancestors).is_some());
                    if caller_is_other_session {
                        return Err(Fail::refused(format!(
                            "session {resolved} belongs to another process; a session may not act as another session"
                        )));
                    }
                    external_proxy = true;
                } else if row.state.is_ended() {
                    seen_pid = matched;
                }
            }
            Some(resolved)
        }
        None => {
            // The newest live session of the nearest registered ancestor,
            // preferring cwd/workspace affinity when one process hosts several
            // sessions (e.g. AGY IDE). Ended sessions are never resurrected
            // through ancestor PID matching.
            let mut found = None;
            if !ancestors.is_empty() {
                let all: Vec<store::SessionRow> = store::sessions(c)?
                    .into_iter()
                    .filter(|s| s.state.is_live())
                    .collect();
                let roots = store::roots(c).unwrap_or_default();
                let ws_of_path = |p: &str| -> Option<String> {
                    roots.iter().find(|r| abspath::contains(&r.path, p, r.ci)).map(|r| r.workspace.clone())
                };
                let cwd_ws = ws_of_path(cwd);
                for a in ancestors {
                    let mut matching: Vec<&store::SessionRow> = all
                        .iter()
                        .filter(|s| {
                            matches!(
                                (s.pid, s.pid_started_at),
                                (Some(pid), Some(st)) if a.pid == pid && (a.started_at - st).abs() <= 1
                            )
                        })
                        .collect();
                    if matching.is_empty() {
                        continue;
                    }
                    let same_cwd = |s: &store::SessionRow| -> bool {
                        cwd != "/"
                            && s.cwd.as_deref().is_some_and(|sc| {
                                sc != "/" && {
                                    let ci = fsys::case_insensitive(Path::new(sc));
                                    abspath::contains(sc, cwd, ci) || abspath::contains(cwd, sc, ci)
                                }
                            })
                    };
                    let same_ws = |s: &store::SessionRow| -> bool {
                        let Some(target_ws) = cwd_ws.as_deref() else { return false };
                        if s.cwd.as_deref().and_then(ws_of_path).as_deref() == Some(target_ws) {
                            return true;
                        }
                        let in_sw: i64 = c
                            .query_row(
                                "SELECT COUNT(*) FROM session_ws WHERE session=?1 AND workspace=?2",
                                rusqlite::params![s.id, target_ws],
                                |r| r.get(0),
                            )
                            .unwrap_or(0);
                        if in_sw > 0 {
                            return true;
                        }
                        store::leases_session(c, &s.id)
                            .map(|ls| ls.iter().any(|l| l.workspace == target_ws))
                            .unwrap_or(false)
                    };
                    matching.sort_by_key(|s| (!same_cwd(s), !same_ws(s), Reverse(s.started_at)));
                    found = matching.first().map(|s| s.id.clone());
                    break;
                }
            }
            found
        }
    };
    let Some(sid) = sid else { return Ok(Caller::User) };
    if !external_proxy {
        let cwd = if subagent { None } else { Some(cwd) };
        seen(c, home, &sid, &Seen { cwd, pid: seen_pid, create: true, activate: true, via: "cli" }, now)?;
    }
    Ok(Caller::Session(sid))
}

/// What a request tells about its session.
pub struct Seen<'a> {
    /// The session's working directory (not updated from subagents).
    pub cwd: Option<&'a str>,
    /// The harness process, from hooks.
    pub pid: Option<tcas_core::proto::ProcId>,
    /// Create the record if there is none.
    pub create: bool,
    /// Bring the session back to `active` (and an ended one back to life).
    /// `false` only updates the time it was last seen.
    pub activate: bool,
    /// `cli` or `hook`, for the event.
    pub via: &'a str,
}

/// Records that a session was seen: creates it, or brings it back to
/// `active` and readopts its orphaned leases (leases.md section 6,
/// invariant 6). Returns the record, or `None` when it does not exist and
/// `create` is false.
pub fn seen(c: &Connection, home: &Home, sid: &str, s: &Seen, now: i64) -> R<Option<store::SessionRow>> {
    if sid.is_empty() || sid.len() > 200 || sid.chars().any(char::is_control) {
        return Err(Fail::bad("the session ID is not valid"));
    }
    let (pid, pid_at) = match s.pid {
        Some(p) => (Some(p.pid), Some(p.started_at)),
        None => (None, None),
    };
    match store::session(c, sid)? {
        None if !s.create => return Ok(None),
        None => {
            c.execute(
                "INSERT INTO session(id, harness, state, pid, pid_started_at, cwd, started_at, last_seen_at) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?7)",
                rusqlite::params![sid, harness_of(sid), SessionState::Active.as_str(), pid, pid_at, s.cwd, now],
            )?;
            store::event(c, now, None, Some(sid), "session.started", json!({ "cwd": s.cwd, "via": s.via }))?;
            mark(home, sid);
        }
        Some(_) if !s.activate => {
            c.execute(
                "UPDATE session SET last_seen_at=?2, pid=COALESCE(?3, pid), pid_started_at=COALESCE(?4, pid_started_at) WHERE id=?1",
                rusqlite::params![sid, now, pid, pid_at],
            )?;
            clear_stalled_for_session(c, sid, now)?;
        }
        Some(row) => {
            let (keep_pid, keep_at) = if row.state.is_ended() && s.pid.is_none() {
                (None, None)
            } else {
                (pid.or(row.pid), pid_at.or(row.pid_started_at))
            };
            c.execute(
                "UPDATE session SET state=?6, ended_at=NULL, last_seen_at=?2, cwd=COALESCE(?3, cwd), \
                 pid=?4, pid_started_at=?5 WHERE id=?1",
                rusqlite::params![sid, now, s.cwd, keep_pid, keep_at, SessionState::Active.as_str()],
            )?;
            clear_stalled_for_session(c, sid, now)?;
            if row.state.is_ended() {
                let _ = c.execute("DELETE FROM session_ws WHERE session=?1", [sid]);
                store::event(c, now, None, Some(sid), "session.resumed", json!({ "cwd": s.cwd, "via": s.via }))?;
                readopt(c, sid, now)?;
                mark(home, sid);
            }
        }
    }
    Ok(store::session(c, sid)?)
}

fn clear_stalled_for_session(c: &Connection, sid: &str, now: i64) -> R<()> {
    for l in store::leases_session(c, sid)? {
        if let Some(since) = l.stalled_at {
            let changed = c.execute(
                "UPDATE lease SET stalled_at=NULL WHERE workspace=?1 AND root=?2 AND path_key=?3 AND is_prefix=?4 AND stalled_at IS NOT NULL",
                rusqlite::params![l.workspace, l.root, l.path_key, l.is_prefix as i64],
            )?;
            if changed > 0 {
                store::event(
                    c,
                    now,
                    Some(&l.workspace),
                    Some(sid),
                    "lease.unstalled",
                    json!({ "root": l.root, "path": l.path, "stalled_ms": (now - since).max(0), "reason": "active" }),
                )?;
            }
        }
    }
    Ok(())
}

/// Orphaned leases of a session that is back become active again.
pub fn readopt(c: &Connection, sid: &str, now: i64) -> R<()> {
    for l in store::leases_session(c, sid)? {
        if l.state == LeaseState::Orphaned {
            c.execute(
                "UPDATE lease SET state=?5, stalled_at=NULL WHERE workspace=?1 AND root=?2 AND path_key=?3 AND is_prefix=?4",
                rusqlite::params![l.workspace, l.root, l.path_key, l.is_prefix as i64, LeaseState::Active.as_str()],
            )?;
            store::event(c, now, Some(&l.workspace), Some(sid), "lease.readopted", json!({ "root": l.root, "path": l.path }))?;
        }
    }
    Ok(())
}

/// The marker `tcas hook` looks for to keep reporting a session whose
/// directory is outside every workspace (harness.md section 3).
pub fn mark(home: &Home, sid: &str) {
    let p = home.session_marker(sid);
    if !p.exists() {
        let _ = std::fs::create_dir_all(home.sessions_dir());
        let _ = std::fs::write(&p, "");
    }
}

pub fn unmark(home: &Home, sid: &str) {
    let _ = std::fs::remove_file(home.session_marker(sid));
}
