//! Bash reconcile windows (harness.md sections 5.2 and 5.3): every checkout
//! is snapshotted before a Bash call and again after it; what changed in
//! between is attributed to the session that ran the call. Windows live in
//! memory only; a restarted tcasd loses the open ones (section 7).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, params};
use serde_json::json;
use tcas_core::exempt::{self, ExemptDir};
use tcas_core::lease::{self, Source};
use tcas_core::proto::Outcome;
use tcas_core::{abspath, guard, relpath, shell};
use tcas_sys::fsys;

use crate::daemon::{Daemon, R};
use crate::engine::{self, AcqReq, Env};
use crate::git::Git;
use crate::store::{self, LeaseRow};
use crate::text::{self, Viewer};
use crate::world::Ws;

/// Checkouts are discovered again when a window opens, at most this often
/// per workspace (a new worktree forces it sooner).
const DISCOVER_EVERY_MS: i64 = 30_000;
/// Changed paths handled per checkout and window.
const MAX_PATHS: usize = 300;
/// How long closed windows and edit calls are remembered for attribution.
const REMEMBER_MS: i64 = 3_600_000;
/// How long an in-flight edit call stays active without a matching PostToolUse
/// or turn/session end before timing out.
pub const IN_FLIGHT_EDIT_TTL_MS: i64 = 60_000;
/// How long an in-flight `tcas commit` window stays active without
/// `commit.done` or `commit.abort` before timing out.
pub const IN_FLIGHT_COMMIT_TTL_MS: i64 = 60_000;

/// One checkout's state at one moment.
#[derive(Debug, Clone)]
pub struct RepoSnap {
    pub ws: String,
    pub root: String,
    /// Relative to the root.
    pub dir: String,
    pub abs: PathBuf,
    pub ci: bool,
    pub common_dir: Option<String>,
    /// Nested checkouts and exempt directories, relative to this checkout.
    /// Directories whose changes belong to another snapshot (nested checkouts,
    /// exempt directories). With `false` the path itself still counts: a
    /// submodule's recorded commit is a path of the outer repository.
    skip: Vec<(String, bool)>,
    /// `git status` ran.
    pub ok: bool,
    pub head: Option<String>,
    pub branch: Option<String>,
    /// Changed paths relative to the checkout: (XY, size, modification time).
    pub entries: HashMap<String, (String, u64, i64)>,
    /// Linked worktrees registered in the repository.
    pub worktrees: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub struct Window {
    pub agent: Option<String>,
    pub opened_at: i64,
    pub command: String,
    /// A background command (re-keyed by its task ID).
    pub background: bool,
    /// When `repos` was taken; background windows roll forward.
    pub snap_at: i64,
    /// Monotonic sequence number at which `repos` was taken.
    pub snap_seq: u64,
    pub repos: Vec<RepoSnap>,
}

/// An edit tool call between `pre_edit` and `post_tool("edit")`.
#[derive(Debug, Clone)]
pub struct InFlightEdit {
    pub agent: Option<String>,
    pub paths: Vec<String>,
    pub opened_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitActivity {
    Staged,
    Committed,
}

/// A `tcas commit` checkout between `commit.prepare` and `commit.done`/`commit.abort`.
#[derive(Debug, Clone)]
pub struct InFlightCommit {
    pub sid: String,
    pub repo: String,
    pub ci: bool,
    pub paths: Vec<String>,
    pub opened_at: i64,
    pub token: Option<String>,
}

/// Completed staging or commit activity remembered for concurrent Bash windows.
#[derive(Debug, Clone)]
pub struct RecentCommit {
    pub sid: String,
    pub repo: String,
    pub ci: bool,
    pub paths: Vec<String>,
    pub kind: CommitActivity,
    pub at: i64,
    pub seq: u64,
}

/// An edit tool call recorded for attribution against concurrent Bash windows.
#[derive(Debug, Clone)]
struct RecordedEdit {
    sid: String,
    call_id: Option<String>,
    path: String,
    at: i64,
    seq: u64,
}

#[derive(Debug, Default)]
pub struct Windows {
    /// Monotonic sequence counter ordering snapshots, edits, and commits.
    seq: u64,
    /// (session, call ID or `bg:<task id>`).
    open: HashMap<(String, String), Window>,
    /// Closed windows: (session, snapshot time, closed at).
    recent: Vec<(String, i64, i64)>,
    /// Edit calls recorded at `pre_edit` and `post_tool("edit")`.
    edits: Vec<RecordedEdit>,
    /// Active edits between `pre_edit` and `post_tool("edit")`: (session, call ID).
    in_flight_edits: HashMap<(String, String), InFlightEdit>,
    /// Active `tcas commit` windows between `commit.prepare` and `commit.done`/`commit.abort`.
    in_flight_commits: Vec<InFlightCommit>,
    /// Completed staging/commit activity for concurrent window attribution.
    recent_commits: Vec<RecentCommit>,
    /// Workspace ID to the last discovery.
    discovered: HashMap<String, i64>,
}

/// Staged mutation of [`Windows`], applied only after the enclosing SQLite
/// transaction commits successfully.
#[derive(Debug, Clone)]
pub enum WinOp {
    Discovered(String, i64),
    InvalidateDiscovered(String),
    Open { key: (String, String), win: Window, now: i64 },
    ToBackground { sid: String, call_id: String, task: String },
    PromoteForeground { sid: String },
    Update { key: (String, String), win: Window },
    Close { key: (String, String), recent: (String, i64, i64) },
    Edited { sid: String, call_id: Option<String>, paths: Vec<String>, now: i64 },
    EditStart { key: (String, String), edit: InFlightEdit, now: i64 },
    EditEnd { key: (String, String), failed: bool },
    ClearEdits { sid: String, agent: Option<String> },
    CommitStart { commit: InFlightCommit, now: i64 },
    CommitDone {
        sid: String,
        repo: String,
        ci: bool,
        paths: Vec<String>,
        token: Option<String>,
        record_recent: bool,
        now: i64,
    },
    CommitAbort {
        sid: String,
        repo: String,
        ci: bool,
        paths: Vec<String>,
        token: Option<String>,
        staged: bool,
        now: i64,
    },
    DropSession { sid: String },
}

fn path_eq(a: &str, b: &str, ci: bool) -> bool {
    if ci { a.eq_ignore_ascii_case(b) } else { a == b }
}

fn covers_all(planned: &[String], subset: &[String], ci: bool) -> bool {
    !subset.is_empty() && subset.iter().all(|p| planned.iter().any(|cp| path_eq(cp, p, ci)))
}

pub fn commit_ops(d: &Daemon, ops: Vec<WinOp>) {
    if ops.is_empty() {
        return;
    }
    let mut w = d.windows();
    for op in ops {
        match op {
            WinOp::Discovered(id, now) => {
                w.discovered.insert(id, now);
            }
            WinOp::InvalidateDiscovered(id) => {
                w.discovered.remove(&id);
            }
            WinOp::Open { key, mut win, now } => {
                w.prune(now);
                win.snap_seq = w.next_seq();
                w.open.insert(key, win);
            }
            WinOp::ToBackground { sid, call_id, task } => {
                if let Some(mut win) = w.open.remove(&(sid.clone(), call_id)) {
                    win.background = true;
                    w.open.insert((sid, format!("bg:{task}")), win);
                }
            }
            WinOp::PromoteForeground { sid } => {
                let keys: Vec<String> = w
                    .open
                    .iter()
                    .filter(|((s, k), win)| *s == sid && !k.starts_with("bg:") && win.agent.is_none())
                    .map(|((_, k), _)| k.clone())
                    .collect();
                for k in keys {
                    if let Some(mut win) = w.open.remove(&(sid.clone(), k.clone())) {
                        win.background = true;
                        w.open.insert((sid.clone(), format!("bg:{k}")), win);
                    }
                }
            }
            WinOp::Update { key, mut win } => {
                if w.open.contains_key(&key) {
                    win.snap_seq = w.next_seq();
                    w.open.insert(key, win);
                }
            }
            WinOp::Close { key, recent } => {
                if w.open.remove(&key).is_some() {
                    w.recent.push(recent);
                }
            }
            WinOp::Edited { sid, call_id, paths, now } => {
                w.prune(now);
                let seq = w.next_seq();
                for path in paths {
                    w.edits.push(RecordedEdit { sid: sid.clone(), call_id: call_id.clone(), path, at: now, seq });
                }
            }
            WinOp::EditStart { key, edit, now } => {
                w.prune(now);
                let seq = w.next_seq();
                let call_id = (!key.1.is_empty()).then(|| key.1.clone());
                for path in &edit.paths {
                    w.edits.push(RecordedEdit {
                        sid: key.0.clone(),
                        call_id: call_id.clone(),
                        path: path.clone(),
                        at: now,
                        seq,
                    });
                }
                w.in_flight_edits.insert(key, edit);
            }
            WinOp::EditEnd { key, failed } => {
                w.in_flight_edits.remove(&key);
                if failed && !key.1.is_empty() {
                    w.edits.retain(|e| !(e.sid == key.0 && e.call_id.as_deref() == Some(key.1.as_str())));
                }
            }
            WinOp::ClearEdits { sid, agent } => {
                w.in_flight_edits.retain(|(s, _), e| !(*s == sid && e.agent == agent));
            }
            WinOp::CommitStart { commit, now } => {
                w.prune(now);
                w.in_flight_commits.push(commit);
            }
            WinOp::CommitDone { sid, repo, ci, paths, token, record_recent, now } => {
                w.prune(now);
                let removed = w.remove_in_flight_commit(&sid, &repo, ci, &paths, token.as_deref());
                let effective = if paths.is_empty() { removed.clone() } else { paths };
                if (record_recent || !removed.is_empty()) && !effective.is_empty() {
                    let seq = w.next_seq();
                    w.recent_commits.push(RecentCommit {
                        sid,
                        repo,
                        ci,
                        paths: effective,
                        kind: CommitActivity::Committed,
                        at: now,
                        seq,
                    });
                }
            }
            WinOp::CommitAbort { sid, repo, ci, paths, token, staged, now } => {
                w.prune(now);
                let removed = w.remove_in_flight_commit(&sid, &repo, ci, &paths, token.as_deref());
                let effective = if paths.is_empty() { removed } else { paths };
                if staged && !effective.is_empty() {
                    let seq = w.next_seq();
                    w.recent_commits.push(RecentCommit {
                        sid,
                        repo,
                        ci,
                        paths: effective,
                        kind: CommitActivity::Staged,
                        at: now,
                        seq,
                    });
                }
            }
            WinOp::DropSession { sid } => {
                w.open.retain(|(s, _), _| *s != sid);
                w.in_flight_edits.retain(|(s, _), _| *s != sid);
                w.in_flight_commits.retain(|c| c.sid != sid);
            }
        }
    }
}

pub fn prune(d: &Daemon, now: i64) {
    d.windows().prune(now);
}

fn is_closing(ops: &[WinOp], target: &(String, String)) -> bool {
    ops.iter().any(|op| match op {
        WinOp::Close { key, .. } => key == target,
        WinOp::DropSession { sid } => *sid == target.0,
        _ => false,
    })
}

impl Windows {
    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    fn prune(&mut self, now: i64) {
        self.recent.retain(|r| now.saturating_sub(r.2) < REMEMBER_MS);
        self.edits.retain(|e| now.saturating_sub(e.at) < REMEMBER_MS);
        self.in_flight_edits.retain(|_, e| now.saturating_sub(e.opened_at) < IN_FLIGHT_EDIT_TTL_MS);
        self.in_flight_commits.retain(|c| now.saturating_sub(c.opened_at) < IN_FLIGHT_COMMIT_TTL_MS);
        self.recent_commits.retain(|c| now.saturating_sub(c.at) < REMEMBER_MS);
    }

    fn remove_in_flight_commit(
        &mut self,
        sid: &str,
        repo: &str,
        ci: bool,
        paths: &[String],
        token: Option<&str>,
    ) -> Vec<String> {
        if let Some(tok) = token {
            let mut removed = Vec::new();
            let mut kept = Vec::with_capacity(self.in_flight_commits.len());
            for c in self.in_flight_commits.drain(..) {
                if c.sid == sid && path_eq(&c.repo, repo, ci || c.ci) && c.token.as_deref() == Some(tok) {
                    removed.extend(c.paths);
                } else {
                    kept.push(c);
                }
            }
            self.in_flight_commits = kept;
            return removed;
        }
        if let Some(idx) = self.in_flight_commits.iter().position(|c| {
            c.sid == sid
                && path_eq(&c.repo, repo, ci || c.ci)
                && (paths.is_empty() || covers_all(&c.paths, paths, ci || c.ci))
        }) {
            return self.in_flight_commits.remove(idx).paths;
        }
        Vec::new()
    }

    fn bg_keys(&self, sid: &str) -> Vec<String> {
        self.open.keys().filter(|(s, k)| s == sid && k.starts_with("bg:")).map(|(_, k)| k.clone()).collect()
    }
}

// ---------------------------------------------------------------------------
// Snapshots

struct Job {
    ws: String,
    root: String,
    dir: String,
    abs: PathBuf,
    ci: bool,
    common_dir: Option<String>,
    /// Directories whose changes belong to another snapshot (nested checkouts,
    /// exempt directories). With `false` the path itself still counts: a
    /// submodule's recorded commit is a path of the outer repository.
    skip: Vec<(String, bool)>,
}

fn under_skip(skip: &[(String, bool)], p: &str, ci: bool) -> bool {
    let k = relpath::key(p.trim_end_matches('/'), ci);
    skip.iter().any(|(s, itself)| relpath::contains(s, &k) && (*itself || *s != k))
}

fn take(git: &Git, j: Job) -> RepoSnap {
    let mut s = RepoSnap {
        ws: j.ws,
        root: j.root,
        dir: j.dir,
        abs: j.abs,
        ci: j.ci,
        common_dir: j.common_dir,
        skip: j.skip,
        ok: false,
        head: None,
        branch: None,
        entries: HashMap::new(),
        worktrees: BTreeSet::new(),
    };
    if let Some(st) = git.status_full(&s.abs) {
        s.ok = true;
        s.head = st.head;
        s.branch = st.branch;
        for (xy, p) in st.entries {
            if p.ends_with('/') || under_skip(&s.skip, &p, s.ci) {
                continue;
            }
            let (size, mtime) = match std::fs::symlink_metadata(s.abs.join(&p)) {
                Ok(m) => (
                    m.len(),
                    m.modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos() as i64)
                        .unwrap_or(0),
                ),
                Err(_) => (0, 0),
            };
            s.entries.insert(p, (xy, size, mtime));
        }
    }
    if let Some(c) = &s.common_dir
        && let Ok(rd) = std::fs::read_dir(Path::new(c).join("worktrees"))
    {
        s.worktrees = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    }
    s
}

fn run_jobs(git: &Git, jobs: Vec<Job>) -> Vec<RepoSnap> {
    let mut out = Vec::with_capacity(jobs.len());
    let mut jobs = jobs.into_iter().peekable();
    while jobs.peek().is_some() {
        let chunk: Vec<Job> = jobs.by_ref().take(16).collect();
        std::thread::scope(|sc| {
            let hs: Vec<_> = chunk.into_iter().map(|j| sc.spawn(move || take(git, j))).collect();
            out.extend(hs.into_iter().filter_map(|h| h.join().ok()));
        });
    }
    out
}

fn jobs_for(global_exempt: &[ExemptDir], ws: &Ws) -> Vec<Job> {
    let mut out = Vec::new();
    for r in &ws.repos {
        let ci = ws.ci(&r.root);
        let abs = ws.repo_abs(&r.root, &r.dir);
        let abs_s = fsys::to_str(&abs);
        if exempt::find(global_exempt, &abs_s).is_some() || exempt::find(&ws.exempt, &abs_s).is_some() {
            continue;
        }
        let dk = relpath::key(&r.dir, ci);
        // Nested checkouts snapshot their own files (harness.md section 5.2);
        // a submodule's path itself stays, as its recorded commit.
        let mut skip: Vec<(String, bool)> = ws
            .repos
            .iter()
            .filter(|o| o.root == r.root && o.dir != r.dir && relpath::contains(&dk, &relpath::key(&o.dir, ci)))
            .map(|o| (relpath::key(&relpath::strip(&r.dir, &o.dir), ci), o.kind != "submodule"))
            .collect();
        for e in global_exempt.iter().chain(ws.exempt.iter()) {
            if abspath::contains(&abs_s, &e.path, ci) && e.path.len() > abs_s.len() {
                skip.push((relpath::key(&abspath::relative(&abs_s, &e.path), ci), true));
            }
        }
        out.push(Job { ws: ws.row.id.clone(), root: r.root.clone(), dir: r.dir.clone(), abs, ci, common_dir: r.common_dir.clone(), skip });
    }
    out
}

fn resnap(git: &Git, before: &[RepoSnap]) -> Vec<RepoSnap> {
    let jobs = before
        .iter()
        .map(|b| Job {
            ws: b.ws.clone(),
            root: b.root.clone(),
            dir: b.dir.clone(),
            abs: b.abs.clone(),
            ci: b.ci,
            common_dir: b.common_dir.clone(),
            skip: b.skip.clone(),
        })
        .collect();
    run_jobs(git, jobs)
}

// ---------------------------------------------------------------------------
// Opening

/// The workspaces a Bash call may touch (harness.md section 5.2): the one
/// of its directory, those its `cd` and `-C` lead to, and those where the
/// session holds leases.
fn targets(env: &Env, sid: &str, command: &str) -> R<BTreeSet<String>> {
    let cwd = crate::bashguard::real_dir(&fsys::to_str(&env.cwd));
    let cwd_exempt = exempt::find(&env.g.exempt, &cwd).is_some()
        || env.world.root_of(&cwd).is_some_and(|(ws, _)| exempt::find(&ws.exempt, &cwd).is_some());
    let mut ids = BTreeSet::new();
    if !cwd_exempt
        && let Some((ws, _)) = env.world.root_of(&cwd)
    {
        ids.insert(ws.row.id.clone());
    }
    let home = tcas_sys::home::user_home().map(|h| fsys::to_str(&h));
    let parsed = shell::parse(command, &cwd, home.as_deref());
    for s in &parsed.commands {
        let mut dirs = vec![(s.dir.clone(), s.dir_known)];
        if let Some(c) = guard::git_call(s) {
            dirs.push((c.work_dir(), c.dir_known));
        }
        for (d, known) in dirs {
            let rd = crate::bashguard::real_dir(&d);
            if known
                && exempt::find(&env.g.exempt, &rd).is_none()
                && let Some((ws, _)) = env.world.root_of(&rd)
                && exempt::find(&ws.exempt, &rd).is_none()
            {
                ids.insert(ws.row.id.clone());
            }
        }
    }
    for l in store::leases_session(env.c, sid)? {
        ids.insert(l.workspace);
    }
    ids.retain(|id| env.world.ws(id).is_some_and(|w| w.cfg.bash.reconcile));
    Ok(ids)
}

/// Finds the checkouts of these workspaces again, when it is due.
fn rediscover(env: &mut Env, ids: &BTreeSet<String>) -> R<()> {
    let now = env.now;
    let due: Vec<String> = {
        let w = env.d.windows();
        ids.iter().filter(|id| w.discovered.get(*id).is_none_or(|t| now - t >= DISCOVER_EVERY_MS)).cloned().collect()
    };
    if due.is_empty() {
        return Ok(());
    }
    for id in &due {
        let Some(ws) = env.world.ws(id).cloned() else { continue };
        for r in &ws.roots {
            let d = crate::handlers::workspace::discover(env, Path::new(&r.path), r.ci, ws.cfg.repos.scan_depth, &ws.exempt, &[]);
            crate::handlers::workspace::store_repos(env, id, &r.name, &d.found, false)?;
        }
        env.win_ops.borrow_mut().push(WinOp::Discovered(id.clone(), now));
    }
    env.reload()
}

/// The branch last recorded for a checkout.
fn last_branch(env: &Env, ws: &str, root: &str, dir: &str) -> R<Option<String>> {
    Ok(env
        .c
        .query_row(
            "SELECT last_branch FROM repo WHERE workspace=?1 AND root=?2 AND dir=?3",
            params![ws, root, dir],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// Opens a window for a Bash call (`PreToolUse`, after the guard).
pub fn open(env: &mut Env, sid: &str, agent: Option<&str>, call_id: &str, command: &str) -> R<()> {
    let ids = targets(env, sid, command)?;
    if ids.is_empty() {
        return Ok(());
    }
    rediscover(env, &ids)?;
    let jobs: Vec<Job> = ids.iter().filter_map(|id| env.world.ws(id)).flat_map(|ws| jobs_for(&env.g.exempt, ws)).collect();
    let snaps = run_jobs(&env.d.git, jobs);
    // A branch that changed outside every window, probably by the user.
    for s in &snaps {
        if !s.ok || s.branch.is_none() {
            continue;
        }
        let last = last_branch(env, &s.ws, &s.root, &s.dir)?;
        if last != s.branch
            && let Some(ws) = env.world.ws(&s.ws)
        {
            if last.is_some() {
                branch_changed(env, ws, &s.root, &s.dir, last.as_deref(), s.branch.as_deref(), None)?;
            } else {
                set_branch(env, &s.ws, &s.root, &s.dir, s.branch.as_deref(), None)?;
            }
        }
    }
    let one: String = command.chars().take(1000).collect();
    env.win_ops.borrow_mut().push(WinOp::Open {
        key: (sid.to_string(), call_id.to_string()),
        win: Window {
            agent: agent.map(str::to_string),
            opened_at: env.now,
            command: one,
            background: false,
            snap_at: env.now,
            snap_seq: 0,
            repos: snaps,
        },
        now: env.now,
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Closing

/// What one request has already reported, so a change seen by several
/// windows of the same session is reported once.
#[derive(Default)]
pub struct Reported {
    seen: HashSet<(String, String)>,
}

/// Closes a foreground or completed background window (`PostToolUse`) and
/// reconciles it. Returns texts for the session.
pub fn close(env: &Env, sid: &str, call_id: &str, rep: &mut Reported) -> R<Vec<String>> {
    let found = {
        let windows = env.d.windows();
        let candidates = [
            (sid.to_string(), call_id.to_string()),
            (sid.to_string(), format!("bg:{call_id}")),
            (sid.to_string(), format!("bg:daemon:{call_id}")),
        ];
        let ops = env.win_ops.borrow();
        candidates
            .into_iter()
            .find(|k| !is_closing(&ops, k) && windows.open.contains_key(k))
            .and_then(|k| windows.open.get(&k).cloned().map(|w| (k, w)))
    };
    let Some((key, w)) = found else { return Ok(vec![]) };
    let after = resnap(&env.d.git, &w.repos);
    let texts = reconcile(env, sid, &w, &after, rep)?;
    env.win_ops.borrow_mut().push(WinOp::Close { key, recent: (sid.to_string(), w.snap_at, env.now) });
    Ok(texts)
}

/// Promotes open main-agent foreground windows of `sid` into background windows
/// keyed by `bg:<call_id>` (for harnesses like AGY where `Stop(fullyIdle=false)`
/// fires while async commands are still running and `PostToolUse` fires on exit).
pub fn promote_foreground_bash(env: &Env, sid: &str) {
    env.win_ops.borrow_mut().push(WinOp::PromoteForeground { sid: sid.to_string() });
}

/// A background call started: its window stays open under the task ID
/// (harness.md section 5.3).
pub fn to_background(env: &Env, sid: &str, call_id: &str, task: &str) {
    env.win_ops.borrow_mut().push(WinOp::ToBackground {
        sid: sid.to_string(),
        call_id: call_id.to_string(),
        task: task.to_string(),
    });
}

/// Reconciles the session's background windows and rolls them forward
/// (at the end of each of its Bash calls).
pub fn roll_background(env: &Env, sid: &str, rep: &mut Reported) -> R<Vec<String>> {
    let keys = env.d.windows().bg_keys(sid);
    let mut texts = Vec::new();
    for k in keys {
        let key = (sid.to_string(), k);
        if is_closing(&env.win_ops.borrow(), &key) {
            continue;
        }
        let Some(mut win) = env.d.windows().open.get(&key).cloned() else { continue };
        let after = resnap(&env.d.git, &win.repos);
        let r = reconcile(env, sid, &win, &after, rep)?;
        win.repos = after;
        win.snap_at = env.now;
        env.win_ops.borrow_mut().push(WinOp::Update { key, win });
        texts.extend(r);
    }
    Ok(texts)
}

/// Closes the background windows whose commands are no longer running
/// (`Stop`; `running` is `None` when the harness does not say, keeping all
/// background windows open). Daemon windows (`daemon:<call_id>`) stay open
/// across `Stop` until their own `PostToolUse` or session end.
pub fn close_background(env: &Env, sid: &str, running: Option<&[String]>, rep: &mut Reported) -> R<Vec<String>> {
    let Some(running) = running else { return Ok(vec![]) };
    let still = |id: &str| id.starts_with("daemon:") || running.iter().any(|x| x == id);
    let keys = env.d.windows().bg_keys(sid);
    let mut texts = Vec::new();
    for k in keys {
        let id = k.trim_start_matches("bg:").to_string();
        if still(&id) {
            continue;
        }
        let key = (sid.to_string(), k);
        if is_closing(&env.win_ops.borrow(), &key) {
            continue;
        }
        let Some(win) = env.d.windows().open.get(&key).cloned() else { continue };
        let after = resnap(&env.d.git, &win.repos);
        texts.extend(reconcile(env, sid, &win, &after, rep)?);
        env.win_ops.borrow_mut().push(WinOp::Close { key, recent: (sid.to_string(), win.snap_at, env.now) });
    }
    let ids: Vec<String> = {
        let mut st = env.c.prepare("SELECT background_id FROM open_call WHERE session=?1 AND background_id IS NOT NULL")?;
        st.query_map([sid], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    for id in ids {
        if !still(&id) {
            env.c.execute("DELETE FROM open_call WHERE session=?1 AND background_id=?2", params![sid, id])?;
        }
    }
    Ok(texts)
}

/// Closes the session's foreground windows of `agent` (the main agent with
/// `None`) whose calls never reported back.
pub fn close_foreground(env: &Env, sid: &str, agent: Option<&str>, rep: &mut Reported) -> R<Vec<String>> {
    let keys: Vec<String> = env
        .d
        .windows()
        .open
        .iter()
        .filter(|((s, k), w)| s == sid && !k.starts_with("bg:") && w.agent.as_deref() == agent)
        .map(|((_, k), _)| k.clone())
        .collect();
    let mut texts = Vec::new();
    for k in keys {
        texts.extend(close(env, sid, &k, rep)?);
    }
    Ok(texts)
}

/// Forgets a session's windows (it ended).
pub fn drop_session(env: &Env, sid: &str) {
    env.win_ops.borrow_mut().push(WinOp::DropSession { sid: sid.to_string() });
}

/// An edit call by `sid` on these paths: a change to them in another
/// session's window is the editor's own (harness.md section 5.2).
pub fn edited(env: &Env, sid: &str, paths: &[String], now: i64) {
    env.win_ops.borrow_mut().push(WinOp::Edited { sid: sid.to_string(), call_id: None, paths: paths.to_vec(), now });
}

/// Starts tracking an in-flight edit call for `(sid, call_id)` until
/// `end_edit`, turn/session end, or timeout. Also records the `pre_edit`
/// edit timestamp tagged with `call_id`.
pub fn start_edit(env: &Env, sid: &str, agent: Option<&str>, call_id: &str, paths: &[String], now: i64) {
    env.win_ops.borrow_mut().push(WinOp::EditStart {
        key: (sid.to_string(), call_id.to_string()),
        edit: InFlightEdit { agent: agent.map(str::to_string), paths: paths.to_vec(), opened_at: now },
        now,
    });
}

/// Finishes tracking an in-flight edit call for `(sid, call_id)`.
/// When `failed` is true, also discards the `pre_edit` edit record for this call.
pub fn end_edit(env: &Env, sid: &str, call_id: &str, failed: bool) {
    env.win_ops.borrow_mut().push(WinOp::EditEnd { key: (sid.to_string(), call_id.to_string()), failed });
}

/// Clears all in-flight edit calls of `sid` for `agent` (`None` for the main agent).
pub fn clear_edits(env: &Env, sid: &str, agent: Option<&str>) {
    env.win_ops.borrow_mut().push(WinOp::ClearEdits { sid: sid.to_string(), agent: agent.map(str::to_string) });
}

/// Returns the resolved paths recorded when `(sid, call_id)` started editing.
pub fn in_flight_edit_paths(env: &Env, sid: &str, call_id: &str) -> Vec<String> {
    let key = (sid.to_string(), call_id.to_string());
    let mut paths = env.d.windows().in_flight_edits.get(&key).map(|e| e.paths.clone()).unwrap_or_default();
    for op in env.win_ops.borrow().iter() {
        match op {
            WinOp::EditStart { key: k, edit, .. } if *k == key => {
                paths = edit.paths.clone();
            }
            WinOp::EditEnd { key: k, .. } if *k == key => {
                paths.clear();
            }
            WinOp::ClearEdits { sid: s, .. } | WinOp::DropSession { sid: s } if s == sid => {
                paths.clear();
            }
            _ => {}
        }
    }
    paths
}

/// Starts tracking an in-flight `tcas commit` window for `sid` on `repo`.
pub fn start_commit(
    env: &Env,
    sid: &str,
    repo: &str,
    ci: bool,
    paths: &[String],
    token: Option<&str>,
    now: i64,
) {
    if paths.is_empty() {
        return;
    }
    env.win_ops.borrow_mut().push(WinOp::CommitStart {
        commit: InFlightCommit {
            sid: sid.to_string(),
            repo: repo.to_string(),
            ci,
            paths: paths.to_vec(),
            opened_at: now,
            token: token.map(str::to_string),
        },
        now,
    });
}

/// Marks a `tcas commit` (or hook-reported commit) finished for `sid` on `repo`.
#[allow(clippy::too_many_arguments)]
pub fn finish_commit(
    env: &Env,
    sid: &str,
    repo: &str,
    ci: bool,
    paths: &[String],
    token: Option<&str>,
    record_recent: bool,
    now: i64,
) {
    env.win_ops.borrow_mut().push(WinOp::CommitDone {
        sid: sid.to_string(),
        repo: repo.to_string(),
        ci,
        paths: paths.to_vec(),
        token: token.map(str::to_string),
        record_recent,
        now,
    });
}

/// Cleans up an aborted or failed `tcas commit` window for `sid` on `repo`.
#[allow(clippy::too_many_arguments)]
pub fn abort_commit(
    env: &Env,
    sid: &str,
    repo: &str,
    ci: bool,
    paths: &[String],
    token: Option<&str>,
    staged: bool,
    now: i64,
) {
    env.win_ops.borrow_mut().push(WinOp::CommitAbort {
        sid: sid.to_string(),
        repo: repo.to_string(),
        ci,
        paths: paths.to_vec(),
        token: token.map(str::to_string),
        staged,
        now,
    });
}

/// Sessions other than `sid` whose Bash windows overlapped the time since
/// `since` (background ones only for their first `window_ms`).
fn others_running(d: &Daemon, sid: &str, since: i64, now: i64, window_ms: i64) -> HashSet<String> {
    let w = d.windows();
    let mut out = HashSet::new();
    for ((s, _), win) in &w.open {
        if s != sid && (!win.background || now - win.opened_at < window_ms) {
            out.insert(s.clone());
        }
    }
    for (s, _, closed) in &w.recent {
        if s != sid && *closed >= since {
            out.insert(s.clone());
        }
    }
    out
}

fn edits_for_window(d: &Daemon, snap_seq: u64, now: i64) -> Vec<(String, String)> {
    let w = d.windows();
    let mut out: Vec<(String, String)> =
        w.edits.iter().filter(|e| e.seq > snap_seq).map(|e| (e.sid.clone(), e.path.clone())).collect();
    for ((sid, _), e) in &w.in_flight_edits {
        if now.saturating_sub(e.opened_at) < IN_FLIGHT_EDIT_TTL_MS {
            for p in &e.paths {
                out.push((sid.clone(), p.clone()));
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, Default)]
struct CommitCoverage {
    staging: bool,
    landing: bool,
}

fn commit_coverage(
    d: &Daemon,
    holder: &str,
    repo_abs: &str,
    file_abs: &str,
    ci: bool,
    snap_seq: u64,
    now: i64,
) -> CommitCoverage {
    let w = d.windows();
    let mut cov = CommitCoverage::default();
    for c in &w.in_flight_commits {
        let cmp_ci = ci || c.ci;
        if c.sid == holder
            && now.saturating_sub(c.opened_at) < IN_FLIGHT_COMMIT_TTL_MS
            && path_eq(&c.repo, repo_abs, cmp_ci)
            && c.paths.iter().any(|p| path_eq(p, file_abs, cmp_ci))
        {
            cov.staging = true;
            cov.landing = true;
            return cov;
        }
    }
    for c in &w.recent_commits {
        let cmp_ci = ci || c.ci;
        if c.sid == holder
            && c.seq > snap_seq
            && path_eq(&c.repo, repo_abs, cmp_ci)
            && c.paths.iter().any(|p| path_eq(p, file_abs, cmp_ci))
        {
            cov.staging = true;
            if c.kind == CommitActivity::Committed {
                cov.landing = true;
            }
        }
    }
    cov
}

/// Whether `paths` (relative to checkout `b`) match an active `tcas commit`
/// window belonging to a session other than `sid`.
fn matches_other_in_flight_commit(env: &Env, sid: &str, ws: &Ws, b: &RepoSnap, paths: &[String]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let repo_abs = fsys::to_str(&b.abs);
    let abs_paths: Vec<String> = paths.iter().map(|p| ws.abs(&b.root, &relpath::join(&b.dir, p))).collect();
    let w = env.d.windows();
    w.in_flight_commits.iter().any(|c| {
        let cmp_ci = b.ci || c.ci;
        c.sid != sid
            && env.now.saturating_sub(c.opened_at) < IN_FLIGHT_COMMIT_TTL_MS
            && path_eq(&c.repo, &repo_abs, cmp_ci)
            && covers_all(&c.paths, &abs_paths, cmp_ci)
    })
}

/// True when the observed diff is solely `git add -- <path>` flipping the
/// index staging bit (`XY` becomes `X.` in porcelain v2) without altering the
/// worktree file's size or modification time.
fn is_staging_only_change(b_entry: Option<&(String, u64, i64)>, a_entry: Option<&(String, u64, i64)>) -> bool {
    match (b_entry, a_entry) {
        (Some((b_xy, b_size, b_mtime)), Some((a_xy, a_size, a_mtime))) => {
            b_size == a_size
                && b_mtime == a_mtime
                && b_xy != a_xy
                && matches!(a_xy.as_bytes(), [x, b'.'] if *x != b'.' && *x != b'?')
        }
        (Some((b_xy, 0, 0)), None) if b_xy == "AD" => true,
        _ => false,
    }
}

/// True when a previously dirty file disappeared from `git status` as `HEAD`
/// advanced via another session's commit.
fn is_commit_landing_change(
    b_entry: Option<&(String, u64, i64)>,
    a_entry: Option<&(String, u64, i64)>,
    b_head: &Option<String>,
    a_head: &Option<String>,
) -> bool {
    a_entry.is_none() && b_entry.is_some() && b_head != a_head
}

/// The paths a moved `HEAD` brought: each new commit's own paths, except
/// commits another session reported or currently has in flight; a reset or
/// switch gives the whole difference. New commits nobody reported are
/// processed as this session's (no git hooks).
fn head_paths(
    env: &Env,
    sid: &str,
    ws: &Ws,
    b: &RepoSnap,
    a: &RepoSnap,
    out: &mut BTreeSet<String>,
    other_committed: &mut BTreeSet<String>,
) -> R<()> {
    let git = &env.d.git;
    let commit = |c: &str, out: &mut BTreeSet<String>, other_committed: &mut BTreeSet<String>| -> R<()> {
        let seen: Option<Option<String>> = env
            .c
            .query_row(
                "SELECT by FROM commit_seen WHERE workspace=?1 AND root=?2 AND repo=?3 AND hash=?4",
                params![ws.row.id, b.root, b.dir, c],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?;
        let paths = git.commit_paths(&a.abs, c);
        match seen {
            Some(by) if by.as_deref() != Some(sid) => {
                other_committed.extend(paths);
                return Ok(());
            }
            Some(_) => {}
            None => {
                if matches_other_in_flight_commit(env, sid, ws, b, &paths) {
                    other_committed.extend(paths);
                    return Ok(());
                }
                crate::handlers::git::process_commit(env, ws, &b.root, &b.dir, c, &paths, Some(sid))?;
            }
        }
        out.extend(paths);
        Ok(())
    };
    match (&b.head, &a.head) {
        (Some(o), Some(n)) if o != n => {
            if git.rev_list(&a.abs, n, o).is_empty() {
                for c in git.rev_list(&a.abs, o, n) {
                    commit(&c, out, other_committed)?;
                }
            } else {
                out.extend(git.diff_names(&a.abs, o, n));
            }
        }
        (None, Some(n)) => commit(n, out, other_committed)?,
        _ => {}
    }
    Ok(())
}

/// The directory of a linked worktree registered as `name`.
fn worktree_dir(common_dir: &str, name: &str) -> Option<String> {
    let gitdir = std::fs::read_to_string(Path::new(common_dir).join("worktrees").join(name).join("gitdir")).ok()?;
    let p = PathBuf::from(gitdir.trim());
    let dir = p.parent()?.to_path_buf();
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    Some(fsys::to_str(&dir))
}

/// What one window saw, handled (harness.md section 5.2, "关闭窗口").
fn reconcile(env: &Env, sid: &str, w: &Window, after: &[RepoSnap], rep: &mut Reported) -> R<Vec<String>> {
    let since = w.snap_at;
    let window_ms = env
        .world
        .by_cwd(&env.cwd)
        .or_else(|| w.repos.first().and_then(|r| env.world.ws(&r.ws)))
        .map(|ws| tcas_sys::clock::secs_to_ms(ws.cfg.bash.background_window_secs))
        .unwrap_or(60_000);
    let running = others_running(env.d, sid, since, env.now, window_ms);
    let mut edits = edits_for_window(env.d, w.snap_seq, env.now);
    for op in env.win_ops.borrow().iter() {
        match op {
            WinOp::Edited { sid: es, paths, .. } => {
                for p in paths {
                    edits.push((es.clone(), p.clone()));
                }
            }
            WinOp::EditStart { key: (es, _), edit, .. }
                if env.now.saturating_sub(edit.opened_at) < IN_FLIGHT_EDIT_TTL_MS =>
            {
                for p in &edit.paths {
                    edits.push((es.clone(), p.clone()));
                }
            }
            _ => {}
        }
    }
    let v = Viewer::new(&env.cwd, env.now);

    let mut acquire: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // (workspace, holder) to the paths.
    let mut overreach: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let mut uncertain: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let mut unattributed: BTreeMap<String, Vec<(String, String, String)>> = BTreeMap::new();
    let mut outside_worktrees: Vec<String> = Vec::new();
    let mut texts: Vec<String> = Vec::new();

    for b in &w.repos {
        let Some(a) = after.iter().find(|a| a.ws == b.ws && a.root == b.root && a.dir == b.dir) else { continue };
        if !(a.ok && b.ok) {
            continue;
        }
        let Some(ws) = env.world.ws(&b.ws) else { continue };
        let mut changed: BTreeSet<String> = BTreeSet::new();
        let mut other_committed: BTreeSet<String> = BTreeSet::new();
        for (p, e) in &a.entries {
            if b.entries.get(p) != Some(e) {
                changed.insert(p.clone());
            }
        }
        for p in b.entries.keys() {
            if !a.entries.contains_key(p) {
                changed.insert(p.clone());
            }
        }
        if a.head != b.head {
            head_paths(env, sid, ws, b, a, &mut changed, &mut other_committed)?;
        }
        // The branch, against what was last recorded: a change another
        // window already reported is not reported again.
        if a.branch.is_some() {
            let last = last_branch(env, &b.ws, &b.root, &b.dir)?.or_else(|| b.branch.clone());
            if last != a.branch {
                branch_changed(env, ws, &b.root, &b.dir, last.as_deref(), a.branch.as_deref(), Some(sid))?;
            }
        }
        if let Some(c) = &a.common_dir {
            let new: Vec<&String> = a.worktrees.difference(&b.worktrees).collect();
            if !new.is_empty() {
                env.win_ops.borrow_mut().push(WinOp::InvalidateDiscovered(b.ws.clone()));
            }
            for n in new {
                if let Some(dir) = worktree_dir(c, n)
                    && env.world.root_of(&dir).is_none()
                    && exempt::find(&env.g.exempt, &dir).is_none()
                    && !outside_worktrees.contains(&dir)
                {
                    outside_worktrees.push(dir);
                }
            }
        }
        changed.retain(|p| !under_skip(&a.skip, p, a.ci));
        if changed.is_empty() {
            continue;
        }
        if changed.len() > MAX_PATHS {
            env.event(Some(&b.ws), Some(sid), "bash.truncated", json!({ "repo": b.dir, "paths": changed.len() }))?;
        }
        let repo_abs = fsys::to_str(&b.abs);
        let leases: Vec<LeaseRow> = store::leases_ws(env.c, &b.ws)?.into_iter().filter(|l| l.root == b.root).collect();
        for p in changed.iter().take(MAX_PATHS) {
            let rel = relpath::join(&b.dir, p);
            let key = relpath::key(&rel, b.ci);
            let abs = ws.abs(&b.root, &rel);
            if exempt::find(&env.g.exempt, &abs).is_some()
                || exempt::find(&ws.exempt, &abs).is_some()
                || ws.find_unmanaged(&b.root, &rel).is_some()
            {
                continue;
            }
            let dirty = a.entries.contains_key(p);
            let covering: Vec<&LeaseRow> =
                leases.iter().filter(|l| lease::covers(&l.path_key, l.is_prefix, &key, false)).collect();
            let shown = ws.display(&b.root, &rel, false);
            if covering.iter().any(|l| l.session == sid) {
                if dirty {
                    acquire.entry(b.ws.clone()).or_default().push(abs);
                }
            } else if let Some(t) = covering.first().map(|l| l.session.clone()) {
                if edits.iter().any(|(s, e)| *s == t && path_eq(e, &abs, b.ci)) {
                    continue;
                }
                let b_entry = b.entries.get(p);
                let a_entry = a.entries.get(p);
                let mut cov = commit_coverage(env.d, &t, &repo_abs, &abs, b.ci, w.snap_seq, env.now);
                if other_committed.contains(p) {
                    cov.landing = true;
                }
                if (cov.staging && is_staging_only_change(b_entry, a_entry))
                    || (cov.landing && is_commit_landing_change(b_entry, a_entry, &b.head, &a.head))
                {
                    continue;
                }
                if !rep.seen.insert((t.clone(), abs.clone())) {
                    continue;
                }
                let into = if running.contains(&t) { &mut uncertain } else { &mut overreach };
                into.entry((b.ws.clone(), t)).or_default().push(shown);
            } else if dirty {
                if running.is_empty() {
                    acquire.entry(b.ws.clone()).or_default().push(abs);
                } else {
                    unattributed.entry(b.ws.clone()).or_default().push((b.root.clone(), rel, shown));
                }
            }
        }
    }

    // Grants: the session changed these paths (harness.md section 5.2).
    for (wid, inputs) in &acquire {
        let Some(ws) = env.world.ws(wid) else { continue };
        let acq = engine::acquire(env, &bash_req(sid, inputs))?;
        let mut granted = Vec::new();
        if acq.result.outcome == Outcome::Granted {
            granted = acq.result.granted;
        } else {
            for i in inputs {
                let one = [i.clone()];
                let r = engine::acquire(env, &bash_req(sid, &one))?;
                if r.result.outcome == Outcome::Granted {
                    granted.extend(r.result.granted);
                }
            }
        }
        for g in &granted {
            env.c.execute(
                "DELETE FROM unattributed WHERE workspace=?1 AND root=?2 AND path=?3",
                params![wid, g.path.root, g.path.path],
            )?;
        }
        let new: Vec<String> = granted.iter().filter(|g| !g.renewed).map(|g| g.path.display.clone()).collect();
        if !new.is_empty() && ws.mode(env.g.cfg.defaults.mode) == tcas_core::config::Mode::Strict {
            texts.push(text::bash_strict(&new));
        }
    }

    let command = &w.command;
    if !overreach.is_empty() {
        let mut rows: Vec<(String, String)> = Vec::new();
        for ((wid, t), paths) in &overreach {
            env.event(Some(wid), Some(sid), "bash.overreach", json!({ "holder": t, "paths": paths, "command": command }))?;
            env.notice(t, "bash.overreach", json!({ "workspace": wid, "by": sid, "paths": paths, "command": command }))?;
            let b = holder_brief(env, t, wid)?;
            for p in paths {
                rows.push((p.clone(), format!("{}{b}", tcas_core::human::short_session(t))));
            }
        }
        texts.push(text::overreach_self(&rows));
    }
    if !uncertain.is_empty() {
        let mut rows: Vec<(String, String)> = Vec::new();
        for ((wid, t), paths) in &uncertain {
            env.event(Some(wid), Some(sid), "bash.unattributed", json!({ "holder": t, "paths": paths, "command": command }))?;
            env.notice(t, "bash.uncertain", json!({ "workspace": wid, "by": sid, "paths": paths, "command": command }))?;
            for p in paths {
                rows.push((p.clone(), tcas_core::human::short_session(t)));
            }
        }
        texts.push(text::uncertain_self(&rows));
    }
    if !unattributed.is_empty() {
        let mut shown = Vec::new();
        for (wid, items) in &unattributed {
            for (root, rel, s) in items {
                env.c.execute(
                    "INSERT OR REPLACE INTO unattributed(workspace, root, path, seen_at) VALUES(?1,?2,?3,?4)",
                    params![wid, root, rel, env.now],
                )?;
                shown.push(s.clone());
            }
            env.event(
                Some(wid),
                Some(sid),
                "bash.unattributed",
                json!({ "paths": items.iter().map(|i| &i.2).collect::<Vec<_>>(), "command": command }),
            )?;
        }
        texts.push(text::unattributed_self(&shown));
    }
    for d in outside_worktrees {
        env.event(env.world.by_cwd(&env.cwd).map(|w| w.row.id.as_str()), Some(sid), "worktree.outside", json!({ "path": d }))?;
        texts.push(text::worktree_outside(&v.path(&d, true)));
    }
    Ok(texts)
}

fn bash_req<'a>(sid: &'a str, inputs: &'a [String]) -> AcqReq<'a> {
    AcqReq { session: sid, inputs, source: Source::Bash, brief: None, check_size: false, record_denial: false }
}

/// ` "brief"` of a holder: its latest brief, for the overreach text.
fn holder_brief(env: &Env, holder: &str, _ws: &str) -> R<String> {
    let b: Option<String> = env
        .c
        .query_row("SELECT brief FROM session WHERE id=?1", [holder], |r| r.get(0))
        .optional()?
        .flatten();
    Ok(b.map(|b| format!(" {}", tcas_core::brief::quoted(&b))).unwrap_or_default())
}

fn set_branch(env: &Env, ws: &str, root: &str, dir: &str, branch: Option<&str>, changed_at: Option<i64>) -> R<()> {
    if let Some(at) = changed_at {
        env.c.execute(
            "UPDATE repo SET last_branch=?4, branch_changed_at=?5 WHERE workspace=?1 AND root=?2 AND dir=?3",
            params![ws, root, dir, branch, at],
        )?;
    } else {
        env.c.execute(
            "UPDATE repo SET last_branch=?4 WHERE workspace=?1 AND root=?2 AND dir=?3",
            params![ws, root, dir, branch],
        )?;
    }
    Ok(())
}

/// A checkout's branch changed (harness.md section 5.2, "分支变了"): an
/// event, and a notice to every other session holding leases in it.
pub fn branch_changed(
    env: &Env,
    ws: &Ws,
    root: &str,
    dir: &str,
    from: Option<&str>,
    to: Option<&str>,
    by: Option<&str>,
) -> R<()> {
    set_branch(env, &ws.row.id, root, dir, to, Some(env.now))?;
    let repo = repo_shown(ws, root, dir);
    env.event(
        Some(&ws.row.id),
        by,
        "branch.changed",
        json!({ "root": root, "dir": dir, "repo": repo, "from": from, "to": to, "by": by }),
    )?;
    for h in holders_in(env, ws, root, dir)? {
        if Some(h.as_str()) != by {
            env.notice(&h, "branch.changed", json!({ "workspace": ws.row.id, "repo": repo, "from": from, "to": to, "by": by }))?;
        }
    }
    Ok(())
}

/// How a checkout is named in texts: `web/`, or `.` for a lone root.
pub fn repo_shown(ws: &Ws, root: &str, dir: &str) -> String {
    if dir.is_empty() && !ws.multi_root() { ".".into() } else { ws.display(root, dir, true) }
}

/// Sessions holding leases in a checkout (directory leases spanning it count).
pub fn holders_in(env: &Env, ws: &Ws, root: &str, dir: &str) -> R<BTreeSet<String>> {
    let ci = ws.ci(root);
    let dk = relpath::key(dir, ci);
    Ok(store::leases_ws(env.c, &ws.row.id)?
        .into_iter()
        .filter(|l| engine::lease_in_checkout(l, root, &dk, ci))
        .map(|l| l.session)
        .collect())
}
