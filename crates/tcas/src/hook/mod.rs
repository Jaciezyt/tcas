//! `tcas hook <harness>`: translates a harness hook into the `hook`
//! operation and back (daemon-and-cli.md section 4, harness.md sections 3
//! and 7). What does not concern any workspace is decided here, from
//! `workspaces.json`, without connecting to tcasd.

mod agy;
mod claude;
mod codex;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tcas_core::abspath;
use tcas_core::config::WorkspaceConfig;
use tcas_core::exempt;
use tcas_core::guard;
use tcas_core::protect::{self, ProtectedHit};
use tcas_core::proto::{HookRequest, HookResponse, HookTool};
use tcas_core::shell;
use tcas_sys::fsys;
use tcas_sys::home::Home;
use tcasd::wsjson::{RootEntry, WsEntry, WsJson};

use crate::client::Client;

/// How long `tcas hook` waits for tcasd to start (harness.md section 7).
const START_WAIT: Duration = Duration::from_secs(2);

pub fn run(harness: &str) -> i32 {
    if std::env::var_os("TCAS_DISABLE").is_some_and(|v| !v.is_empty()) {
        let mut buf = Vec::new();
        let _ = std::io::stdin().take(16 << 20).read_to_end(&mut buf);
        if harness == "agy" {
            let input = String::from_utf8_lossy(&buf);
            return agy::disabled(&input);
        }
        return 0;
    }
    let mut buf = Vec::new();
    if std::io::stdin().take(16 << 20).read_to_end(&mut buf).is_err() {
        eprintln!("tcas hook: cannot read the hook input");
        if harness == "codex" && Local::load().has_workspaces() {
            return 2;
        }
        return 1;
    }
    let input = String::from_utf8_lossy(&buf);
    match harness {
        "claude" => claude::run(&input),
        "agy" => agy::run(&input),
        "codex" => codex::run(&input),
        other => {
            eprintln!("tcas hook: unknown harness {other:?} (known: claude, agy, codex)");
            1
        }
    }
}

/// What `tcas hook` knows without tcasd.
pub struct Local {
    pub home: Home,
    /// `home` with symlinks resolved.
    pub home_real: String,
    /// `home` is on a case-insensitive volume.
    pub home_ci: bool,
    pub wss: Vec<WsEntry>,
    pub exempt: Vec<exempt::ExemptDir>,
}

impl Local {
    pub fn load() -> Local {
        let home = Home::from_env();
        let home_real_path = std::fs::canonicalize(&home.dir).unwrap_or_else(|_| home.dir.clone());
        let probe = if home_real_path.exists() {
            home_real_path.as_path()
        } else {
            home.dir.parent().unwrap_or(Path::new("/"))
        };
        let home_ci = fsys::case_insensitive(probe);
        let home_real = fsys::to_str(&home_real_path);
        let parsed: Option<WsJson> =
            std::fs::read_to_string(home.workspaces_json()).ok().and_then(|t| serde_json::from_str(&t).ok());
        let (wss, exempt) = match parsed {
            Some(j) => (j.workspaces, j.exempt),
            None => (vec![], vec![]),
        };
        Local { home, home_real, home_ci, wss, exempt }
    }

    pub fn has_workspaces(&self) -> bool {
        !self.wss.is_empty()
    }

    pub fn root_of(&self, abs: &str) -> Option<(&WsEntry, &RootEntry)> {
        self.wss.iter().find_map(|w| {
            w.roots.iter().find(|r| abspath::contains(&r.path, abs, r.case_insensitive)).map(|r| (w, r))
        })
    }

    pub fn is_exempt(&self, abs: &str) -> bool {
        exempt::find(&self.exempt, abs).is_some()
            || self.root_of(abs).is_some_and(|(w, _)| exempt::find(&w.exempt, abs).is_some())
    }

    /// In a workspace root and not exempt: tcasd decides about it.
    pub fn managed(&self, abs: &str) -> bool {
        self.root_of(abs).is_some() && !self.is_exempt(abs)
    }

    /// `path` lies inside an extra harness-attached directory (`--add-dir`,
    /// `DirectoryAdded`, or `workspacePaths`) while `cwd` is in a managed workspace,
    /// before `workspaces.json` has been updated with the new root.
    pub fn in_extra_ws_dir(&self, cwd: &str, ws_dirs: &[String], path: &str) -> bool {
        self.managed(cwd)
            && ws_dirs.iter().any(|d| {
                self.root_of(d).is_none()
                    && !self.is_exempt(d)
                    && abspath::contains(d, path, fsys::case_insensitive(Path::new(d)))
            })
    }

    /// tcasd has a record of this session.
    pub fn marked(&self, sid: &str) -> bool {
        self.home.session_marker(sid).exists()
    }

    fn all_roots(&self, cwd: &str, ws_dirs: &[String]) -> Vec<(String, bool)> {
        let mut out: Vec<(String, bool)> = self
            .wss
            .iter()
            .flat_map(|w| w.roots.iter().map(|r| (r.path.clone(), r.case_insensitive)))
            .collect();
        if self.managed(cwd) {
            for d in ws_dirs {
                if self.root_of(d).is_none() && !self.is_exempt(d) {
                    let ci = fsys::case_insensitive(Path::new(d));
                    if !out.iter().any(|(p, _)| p == d) {
                        out.push((d.clone(), ci));
                    }
                }
            }
        }
        out
    }

    fn format_protected(hit: ProtectedHit) -> String {
        match hit {
            ProtectedHit::Home { path } => format!(
                "tcas: {path} is part of tcas's own configuration and data. Only the user can change it; tell the \
                 user what you need."
            ),
            ProtectedHit::WorkspaceConfig { path, .. } => format!(
                "tcas: {path} is tcas's configuration for this workspace. Only the user can change it; tell the \
                 user what you need."
            ),
        }
    }

    /// Paths only the user may change (harness.md section 4 step 1).
    pub fn protected(&self, cwd: &str, ws_dirs: &[String], raw_or_abs: &str) -> Option<String> {
        let resolved = abs(cwd, raw_or_abs);
        let home = fsys::to_str(&self.home.dir);
        let home_paths = [(home.as_str(), self.home_ci), (self.home_real.as_str(), self.home_ci)];
        let roots = self.all_roots(cwd, ws_dirs);
        let root_refs: Vec<(&str, bool)> = roots.iter().map(|(p, ci)| (p.as_str(), *ci)).collect();
        protect::check_path(&resolved, &home_paths, &root_refs).map(Self::format_protected)
    }

    /// The `.tcas.toml` of the workspace holding `dir`.
    pub fn ws_config(&self, dir: &str) -> Option<WorkspaceConfig> {
        let (w, _) = self.root_of(dir)?;
        let first = w.roots.first()?;
        let text = std::fs::read_to_string(Path::new(&first.path).join(".tcas.toml")).ok()?;
        tcas_core::config::parse_workspace(&text).ok()
    }
}

/// The subcommands a session's `tcas` command is approved for (harness.md
/// section 5.5).
const APPROVED: &[&[&str]] = &[
    &["lease", "acquire"],
    &["lease", "release"],
    &["lease", "list"],
    &["lease", "who"],
    &["lease", "wait"],
    &["status"],
    &["workspace", "list"],
    &["session", "list"],
    &["exempt", "list"],
    &["log"],
    &["stats"],
    &["doctor"],
    &["whoami"],
];

/// A session's `tcas` command (its words, without `--json`) is one hooks
/// approve: a listed subcommand, and not the user-only `--force` of
/// `lease release` (daemon-and-cli.md section 5).
pub fn approved(words: &[&str]) -> bool {
    APPROVED.iter().any(|sub| words.len() >= sub.len() && words[..sub.len()] == **sub)
        && !words.iter().any(|w| *w == "--force" || *w == "-f")
}

/// Arguments or redirect targets naming tcas's home or a workspace's
/// `.tcas.toml` (harness.md section 5.1). Read-only programs may name them.
pub fn protected_in(
    local: &Local,
    cwd: &str,
    ws_dirs: &[String],
    parsed: &shell::Parsed,
    user_home: Option<&str>,
) -> Option<String> {
    let home = fsys::to_str(&local.home.dir);
    let home_paths = [(home.as_str(), local.home_ci), (local.home_real.as_str(), local.home_ci)];
    let roots = local.all_roots(cwd, ws_dirs);
    let root_refs: Vec<(&str, bool)> = roots.iter().map(|(p, ci)| (p.as_str(), *ci)).collect();
    let resolve = |p: &str| abs("/", p);
    protect::check_parsed(parsed, user_home, resolve, &home_paths, &root_refs).map(Local::format_protected)
}

/// Directories a Bash command acts in, symlinks (including leaf symlinks)
/// resolved: its own, every `cd`, and every `git -C`, `--work-tree` or
/// `--git-dir` (harness.md section 5.1).
pub fn bash_dirs(cwd: &str, parsed: &shell::Parsed) -> Vec<String> {
    let mut dirs: Vec<String> = vec![abs("/", cwd)];
    for c in &parsed.commands {
        dirs.push(abs(cwd, &c.dir));
        if let Some(g) = guard::git_call(c) {
            dirs.push(abs(cwd, &g.dir));
            dirs.push(abs(cwd, &g.work_dir()));
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

/// An absolute, symlink-resolved form of a path from the harness.
pub fn abs(cwd: &str, p: &str) -> String {
    fsys::to_str(&fsys::resolve_symlinks(&fsys::absolute(Path::new(cwd), Path::new(p))))
}

/// The denial as the model reads it: tcasd's reason, then how to wait with
/// the harness's background command mechanism (`bg_how`).
pub fn denial_text(r: &HookResponse, bg_how: &str) -> String {
    let mut t = r.reason.clone().unwrap_or_else(|| "tcas: refused.".into());
    if let Some(w) = &r.wait_command {
        let (it, file) = if r.wait_many { ("them", "these files") } else { ("it", "this file") };
        if r.needs_user {
            t.push_str(&format!(
                "\nTo be told when {it} {} free, run this as a background command ({bg_how}):\n  \
                 {w}\nIt returns only after the user has dealt with {it}.",
                if r.wait_many { "are" } else { "is" }
            ));
        } else {
            t.push_str(&format!(
                "\nTo wait for {it}, run this as a background command ({bg_how}):\n  {w}\nThen \
                 keep working on something that does not depend on {file}, or end your turn. You will\nbe \
                 told when the lease is yours. Otherwise tell the user."
            ));
        }
    }
    t
}

pub fn wait_in_background(command: &str, bg_how: &str) -> String {
    let one: String = command.lines().next().unwrap_or("").chars().take(200).collect();
    format!(
        "tcas: tcas lease wait can run for a long time and must not hold up this turn. Run it on its own, as a \
         background command ({bg_how}), not inside a longer command line:\n  {one}"
    )
}

/// Denial text for harnesses without background auto-wakeup (harness.md sections 6 and 11):
/// omits `tcas lease wait` and tells the model it will be notified on a later turn once free.
pub fn denial_text_no_wait(r: &HookResponse) -> String {
    let mut t = r.reason.clone().unwrap_or_else(|| "tcas: refused.".into());
    if r.wait_command.is_some() && !r.needs_user {
        let (it_is, file) = if r.wait_many {
            ("they are", "these files")
        } else {
            ("it is", "this file")
        };
        t.push_str(&format!(
            "\nKeep working on something that does not depend on {file}, or end your turn and tell the user; \
             you will be notified on a later turn when {it_is} free."
        ));
    }
    t
}

pub fn wait_unsupported() -> String {
    "tcas: tcas lease wait is not supported in Codex because Codex does not wake an idle session when a \
     background command finishes, and running it in the foreground would block this turn. Work on unrelated \
     files or end your turn and tell the user; you will be notified on a later turn once the lease is free."
        .into()
}

pub enum PreBashDecision {
    PassThrough,
    AllowTcas,
    RewriteWaitToBackground,
    Deny(String),
}

pub struct PreBashParams<'a> {
    pub command: &'a str,
    pub cwd: &'a str,
    pub tool_name: &'a str,
    pub call_id: &'a str,
    /// Already running asynchronously enough for `tcas lease wait`.
    pub wait_is_bg: bool,
    /// `HookTool.background` sent to `tcasd`.
    pub tool_bg: bool,
    /// `HookTool.background_id` sent to `tcasd`.
    pub tool_bg_id: Option<String>,
    /// Whether this session is already known/marked in TCAS.
    pub known_session: bool,
    pub bg_how: &'a str,
}

/// Shared `PreToolUse` Bash / `run_command` logic across Claude Code and AGY.
pub fn check_pre_bash(
    local: &Local,
    p: PreBashParams<'_>,
    base: HookRequest,
    deadline: Instant,
) -> PreBashDecision {
    let home = tcas_sys::home::user_home().map(|h| h.to_string_lossy().into_owned());
    let parsed = shell::parse(p.command, p.cwd, home.as_deref());
    let approve = local.ws_config(p.cwd).is_none_or(|c| c.bash.approve_tcas);

    if let Some(tcas_args) = guard::tcas_command(&parsed) {
        let words: Vec<&str> = tcas_args.iter().map(String::as_str).filter(|a| *a != "--json").collect();
        let is_wait = words.len() >= 2 && words[0] == "lease" && words[1] == "wait";
        let is_approved = approved(&words);
        if is_wait && p.bg_how.is_empty() {
            return PreBashDecision::Deny(wait_unsupported());
        }
        if is_wait && !p.wait_is_bg {
            if approve {
                return PreBashDecision::RewriteWaitToBackground;
            }
            return PreBashDecision::Deny(wait_in_background(p.command, p.bg_how));
        }
        if is_approved && approve {
            return PreBashDecision::AllowTcas;
        }
        return PreBashDecision::PassThrough;
    }
    if guard::has_tcas_wait(&parsed) {
        if p.bg_how.is_empty() {
            return PreBashDecision::Deny(wait_unsupported());
        }
        if !p.wait_is_bg {
            return PreBashDecision::Deny(wait_in_background(p.command, p.bg_how));
        }
    }
    if let Some(reason) = protected_in(local, p.cwd, &base.workspace_dirs, &parsed, home.as_deref()) {
        return PreBashDecision::Deny(reason);
    }

    let dirs = bash_dirs(p.cwd, &parsed);
    let concerns = dirs
        .iter()
        .any(|d| local.managed(d) || local.in_extra_ws_dir(p.cwd, &base.workspace_dirs, d));
    if !(concerns || p.known_session) {
        return PreBashDecision::PassThrough;
    }

    let tool = HookTool {
        kind: "bash".into(),
        call_id: p.call_id.to_string(),
        name: Some(p.tool_name.to_string()),
        command: Some(p.command.to_string()),
        background: p.tool_bg,
        background_id: p.tool_bg_id,
        ..HookTool::default()
    };
    let h = HookRequest { event: "pre_tool".into(), tool: Some(tool), ..base };
    match contact(local, &h, deadline) {
        Ok(r) if r.decision.as_deref() == Some("deny") => {
            let msg = if p.bg_how.is_empty() {
                denial_text_no_wait(&r)
            } else {
                denial_text(&r, p.bg_how)
            };
            PreBashDecision::Deny(msg)
        }
        Ok(_) => PreBashDecision::PassThrough,
        // Fail-closed whenever the command concerns a workspace OR comes from a known TCAS session.
        Err(e) => PreBashDecision::Deny(unavailable(&e)),
    }
}

/// The harness process: this process's parent (the plugin's forwarder
/// `exec`s, harness.md section 2). `TCAS_HOOK_PID` overrides it, for tests
/// and wrappers.
pub fn harness_pid() -> (i32, i64) {
    let pid = std::env::var("TCAS_HOOK_PID")
        .ok()
        .and_then(|v| v.trim().parse::<i32>().ok())
        .unwrap_or_else(|| unsafe { libc::getppid() });
    match tcas_sys::proc::proc_id(pid) {
        Some(p) => (p.pid, p.started_at),
        None => (0, 0),
    }
}

/// Sends one event to tcasd, starting it if needed, all before `deadline`.
pub fn contact(local: &Local, h: &HookRequest, deadline: Instant) -> Result<HookResponse, String> {
    let client = Client { home: local.home.clone(), cwd: PathBuf::from(&h.cwd), session: None, ancestors: vec![] };
    let left = |d: Instant| d.saturating_duration_since(Instant::now()).max(Duration::from_millis(10));
    let mut s = client.ensure(START_WAIT.min(left(deadline)))?;
    s.set_write_timeout(Some(left(deadline))).ok();
    s.set_read_timeout(Some(left(deadline))).ok();
    let args = serde_json::to_value(h).map_err(|e| e.to_string())?;
    Client::send(&mut s, &client.request("hook", args))?;
    let r = Client::receive(&s)?.ok_or_else(|| "tcasd closed the connection without answering".to_string())?;
    if !r.ok {
        let e = r.error.map(|e| e.message).unwrap_or_else(|| "tcasd gave no reason".into());
        return Err(format!("tcasd: {e}"));
    }
    serde_json::from_value(r.result.unwrap_or_default()).map_err(|e| format!("tcasd sent an unexpected answer: {e}"))
}

/// The reason for refusing an edit or command when tcasd cannot be reached.
pub fn unavailable(why: &str) -> String {
    format!(
        "tcas: tcasd is not available ({why}), so changes to files in this workspace are refused until it is back. \
         Tell the user; they can run: tcas daemon start"
    )
}
