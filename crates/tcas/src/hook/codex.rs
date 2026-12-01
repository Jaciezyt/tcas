//! OpenAI Codex CLI's side of `tcas hook` (harness.md section 11; input and
//! output formats as measured in tests/probe/RESULTS.md).
//!
//! Key Codex 0.166.0 semantics enforced here:
//! - Codex ignores `onFailure: "block"` and fails OPEN on exit 1, invalid JSON,
//!   or timeout on `PreToolUse`. Every error path on `PreToolUse` must output
//!   an explicit `permissionDecision: "deny"` JSON (or exit code 2) within a
//!   strict internal deadline below `hooks.json` `timeout`.
//! - File edits arrive via `tool_name == "apply_patch"` with `tool_input.command`
//!   containing `*** Begin Patch ... *** End Patch` (`Update File`, `Add File`,
//!   `Move to` source + destination, `Delete File`). All paths are parsed with
//!   `tcas_core::patch::parse_paths`, resolved against `cwd`, and requested
//!   all-or-nothing.
//! - Failed `apply_patch` hunks and yielded `unified_exec` Bash calls skip
//!   `PostToolUse`, so `Stop` / `SubagentStop` close all remaining open calls
//!   and foreground/background reconcile windows.
//! - Codex does not auto-wake idle sessions when background commands complete,
//!   so `tcas lease wait` is never offered in denial reasons and foreground
//!   `tcas lease wait` calls are explicitly refused to prevent hanging turns.
//! - Under `-a on-request`, `PermissionRequest` returns `decision.behavior = "allow"`
//!   for approved non-wait `tcas` commands.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tcas_core::abspath;
use tcas_core::exempt::ExemptDir;
use tcas_core::proto::{HookRequest, HookTool};
use tcas_core::{guard, patch, shell};
use tcas_sys::fsys;

use super::{
    Local, PreBashDecision, PreBashParams, abs, approved, check_pre_bash, contact,
    denial_text_no_wait, harness_pid, unavailable,
};

const FALLBACK_EDIT_TOOLS: &[&str] = &["Edit", "Write", "NotebookEdit", "MultiEdit"];

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty())
}

/// The timeout configured for the hook in `plugins/codex/hooks/hooks.json`, in seconds.
/// Note: Codex clamps `SessionEnd` (and `Interrupt`) to 3 seconds.
fn configured_timeout(event: &str, tool: &str) -> u64 {
    match (event, tool) {
        ("SessionStart", _) => 5,
        ("UserPromptSubmit", _) => 3,
        ("PreToolUse", "Bash") => 10,
        ("PreToolUse", _) => 8,
        ("PermissionRequest", _) => 5,
        ("PostToolUse", "Bash") => 10,
        ("PostToolUse", "apply_patch") => 5,
        ("PostToolUse", _) => 3,
        ("Stop" | "SubagentStop", _) => 5,
        ("SessionEnd", _) => 3,
        _ => 5,
    }
}

fn print(v: Value) {
    println!("{v}");
}

fn context(event: &str, text: Option<String>) {
    if let Some(t) = text.filter(|t| !t.is_empty()) {
        print(json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": t } }));
    }
}

fn decision(decision: &str, reason: &str, updated: Option<Value>) {
    let mut o = json!({
        "hookEventName": "PreToolUse",
        "permissionDecision": decision,
        "permissionDecisionReason": reason,
    });
    if let Some(u) = updated {
        o["updatedInput"] = u;
    }
    print(json!({ "hookSpecificOutput": o }));
}

fn permission_allow() {
    print(json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": { "behavior": "allow" }
        }
    }));
}

/// Ensures `~/.codex` and any custom `$CODEX_HOME` are treated as exempt on the
/// `Local` fast path even if `tcasd` started earlier without `$CODEX_HOME` set,
/// while never overriding `$TCAS_HOME` or an explicitly opened workspace root.
fn register_codex_exempt(local: &mut Local) {
    let uhome = tcas_sys::home::user_home();
    let mut candidates = Vec::new();
    if let Some(ch) = crate::plugin::codex_home_dir(uhome.as_deref()) {
        candidates.push((ch, "$CODEX_HOME"));
    }
    if let Some(h) = &uhome {
        candidates.push((h.join(".codex"), "~/.codex"));
    }

    let tcas_home = fsys::to_str(&local.home.dir);
    for (dir, label) in candidates {
        let clean = fsys::absolute(Path::new("/"), &dir);
        let mut forms = vec![clean.clone()];
        if let Ok(real) = std::fs::canonicalize(&clean) {
            forms.push(real);
        } else {
            forms.push(fsys::normalize(&clean));
        }
        for f in forms {
            let p_str = fsys::to_str(&f);
            let ci = fsys::case_insensitive(&f) || f.parent().is_some_and(fsys::case_insensitive);
            // Never exempt `$TCAS_HOME`, and never swallow an open workspace root.
            if abspath::contains(&p_str, &tcas_home, ci) || abspath::contains(&tcas_home, &p_str, local.home_ci) {
                continue;
            }
            if abspath::contains(&p_str, &local.home_real, ci)
                || abspath::contains(&local.home_real, &p_str, local.home_ci)
            {
                continue;
            }
            if local
                .wss
                .iter()
                .any(|w| w.roots.iter().any(|r| abspath::contains(&p_str, &r.path, ci)))
            {
                continue;
            }
            if !local.exempt.iter().any(|e| e.path == p_str) {
                local.exempt.push(ExemptDir {
                    path: p_str,
                    written: label.into(),
                    source: "built-in: harness directory".into(),
                    case_insensitive: ci,
                });
            }
        }
    }
}

pub fn run(input: &str) -> i32 {
    let started = Instant::now();
    let mut local = Local::load();
    register_codex_exempt(&mut local);

    let v: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => {
            if local.has_workspaces() {
                decision(
                    "deny",
                    &format!("tcas: could not parse Codex hook input ({e}); refusing tool call to stay safe."),
                    None,
                );
                return 0;
            }
            eprintln!("tcas hook codex: the input is not JSON: {e}");
            return 1;
        }
    };

    let event = s(&v, "hook_event_name").unwrap_or("").to_string();
    let Some(session) = s(&v, "session_id").map(str::to_string) else {
        if event == "PreToolUse" && local.has_workspaces() {
            decision("deny", "tcas: PreToolUse hook input has no session_id; refusing tool call.", None);
            return 0;
        }
        eprintln!("tcas hook codex: no session_id in the input");
        return 1;
    };

    let sid = format!("codex:{session}");
    let cwd_raw = s(&v, "cwd").map(str::to_string).unwrap_or_else(|| {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".into())
    });
    let cwd = abs("/", &cwd_raw);
    let tool_name = s(&v, "tool_name").unwrap_or("").to_string();
    let deadline =
        started + Duration::from_secs(configured_timeout(&event, &tool_name)).saturating_sub(Duration::from_secs(1));
    let (pid, pid_started_at) = harness_pid();
    let known = local.marked(&sid) || local.managed(&cwd);
    let workspace_dirs = if event == "SessionStart"
        || matches!(event.as_str(), "PreToolUse" | "PostToolUse") && local.managed(&cwd)
    {
        startup_workspace_dirs(&v, pid, &cwd)
    } else {
        Vec::new()
    };

    let base = HookRequest {
        harness: "codex".into(),
        event: String::new(),
        session: session.clone(),
        agent: s(&v, "agent_id").map(str::to_string),
        cwd: cwd.clone(),
        pid,
        pid_started_at,
        workspace_dirs: workspace_dirs.clone(),
        ..HookRequest::default()
    };

    match event.as_str() {
        "SessionStart" => {
            let source = s(&v, "source").map(str::to_string);
            let clear = source.as_deref() == Some("clear") && local.has_workspaces();
            if !(known || clear) {
                return 0;
            }
            let h = HookRequest { event: "session_start".into(), source, ..base };
            if let Ok(r) = contact(&local, &h, deadline) {
                context("SessionStart", r.context);
            }
            0
        }
        "UserPromptSubmit" => {
            if !known {
                return 0;
            }
            let h = HookRequest { event: "prompt".into(), prompt: s(&v, "prompt").map(str::to_string), ..base };
            if let Ok(r) = contact(&local, &h, deadline) {
                context("UserPromptSubmit", r.context);
            }
            0
        }
        "PermissionRequest" => {
            if tool_name == "Bash" {
                handle_permission_request(&local, &v, &cwd);
            }
            0
        }
        "PreToolUse" if tool_name == "apply_patch" => {
            let paths = match apply_patch_paths(&v, &cwd) {
                Ok(p) => p,
                Err(msg) => {
                    if known || local.has_workspaces() {
                        decision("deny", &msg, None);
                    }
                    return 0;
                }
            };
            pre_edit(&local, &v, &cwd, &workspace_dirs, &tool_name, paths, known, base, deadline);
            0
        }
        "PreToolUse" if FALLBACK_EDIT_TOOLS.contains(&tool_name.as_str()) => {
            let paths = fallback_edit_paths(&v, &cwd);
            pre_edit(&local, &v, &cwd, &workspace_dirs, &tool_name, paths, known, base, deadline);
            0
        }
        "PreToolUse" if tool_name == "Bash" => {
            pre_bash(&local, &v, &cwd, &sid, known, base, deadline);
            0
        }
        "PostToolUse" => {
            let call_id = s(&v, "tool_use_id").unwrap_or("").to_string();
            let tool = match tool_name.as_str() {
                "apply_patch" => {
                    let Ok(all_paths) = apply_patch_paths(&v, &cwd) else {
                        return 0;
                    };
                    let paths: Vec<String> = all_paths.into_iter().filter(|p| !local.is_exempt(p)).collect();
                    if paths.is_empty() && !known {
                        return 0;
                    }
                    let extra = paths.iter().any(|p| local.in_extra_ws_dir(&cwd, &workspace_dirs, p));
                    let outside =
                        local.managed(&cwd) && paths.iter().any(|p| local.root_of(p).is_none() && !local.is_exempt(p));
                    if !(known || paths.iter().any(|p| local.managed(p)) || extra || outside) {
                        return 0;
                    }
                    let failed = v
                        .get("tool_response")
                        .and_then(Value::as_str)
                        .is_some_and(|r| r.starts_with("apply_patch verification failed"));
                    HookTool {
                        kind: "edit".into(),
                        call_id,
                        name: Some(tool_name.clone()),
                        paths,
                        failed,
                        ..HookTool::default()
                    }
                }
                t if FALLBACK_EDIT_TOOLS.contains(&t) => {
                    let paths: Vec<String> =
                        fallback_edit_paths(&v, &cwd).into_iter().filter(|p| !local.is_exempt(p)).collect();
                    let extra = paths.iter().any(|p| local.in_extra_ws_dir(&cwd, &workspace_dirs, p));
                    let outside =
                        local.managed(&cwd) && paths.iter().any(|p| local.root_of(p).is_none() && !local.is_exempt(p));
                    if !(known || paths.iter().any(|p| local.managed(p)) || extra || outside) {
                        return 0;
                    }
                    HookTool {
                        kind: "edit".into(),
                        call_id,
                        name: Some(tool_name.clone()),
                        paths,
                        failed: false,
                        ..HookTool::default()
                    }
                }
                "Bash" => {
                    if !known {
                        return 0;
                    }
                    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
                    HookTool {
                        kind: "bash".into(),
                        call_id,
                        name: Some(tool_name.clone()),
                        command: s(&input, "command").map(str::to_string),
                        background: false,
                        background_id: None,
                        failed: false,
                        ..HookTool::default()
                    }
                }
                "Read" | "Grep" | "read_file" | "view_file" => {
                    let paths: Vec<String> = read_paths(&v, &cwd).into_iter().filter(|p| !local.is_exempt(p)).collect();
                    let extra = paths.iter().any(|p| local.in_extra_ws_dir(&cwd, &workspace_dirs, p));
                    if !(known || paths.iter().any(|p| local.managed(p)) || extra) {
                        return 0;
                    }
                    HookTool {
                        kind: "read".into(),
                        call_id,
                        name: Some(tool_name.clone()),
                        paths,
                        failed: false,
                        ..HookTool::default()
                    }
                }
                _ => {
                    if !local.marked(&sid) {
                        return 0;
                    }
                    HookTool {
                        kind: "other".into(),
                        call_id,
                        name: Some(tool_name.clone()),
                        failed: false,
                        ..HookTool::default()
                    }
                }
            };
            let h = HookRequest { event: "post_tool".into(), tool: Some(tool), ..base };
            if let Ok(r) = contact(&local, &h, deadline) {
                context("PostToolUse", r.context);
            }
            0
        }
        "Stop" | "SubagentStop" | "SessionEnd" => {
            if !local.marked(&sid) {
                return 0;
            }
            let h = match event.as_str() {
                "Stop" => HookRequest {
                    event: "stop".into(),
                    // Reconcile and close any yielded `unified_exec` Bash windows
                    // as well as any failed `apply_patch` open_call entries.
                    background_running: Some(Vec::new()),
                    keep_background: false,
                    ..base
                },
                "SubagentStop" => HookRequest { event: "agent_stop".into(), ..base },
                _ => HookRequest {
                    event: "session_end".into(),
                    source: s(&v, "reason").map(str::to_string),
                    ..base
                },
            };
            let _ = contact(&local, &h, deadline);
            0
        }
        _ => 0,
    }
}

fn extract_patch_text(v: &Value) -> Option<&str> {
    let ti = v.get("tool_input")?;
    if let Some(raw) = ti.as_str() {
        return (!raw.trim().is_empty()).then_some(raw);
    }
    for key in ["command", "patch", "input"] {
        if let Some(cmd) = s(ti, key) {
            return Some(cmd);
        }
    }
    None
}

fn apply_patch_paths(v: &Value, cwd: &str) -> Result<Vec<String>, String> {
    let Some(patch_text) = extract_patch_text(v) else {
        return Err("tcas: apply_patch hook input has no patch command; refusing edit to stay safe.".into());
    };
    let raw_paths = patch::parse_paths(patch_text)
        .map_err(|e| format!("tcas: could not parse apply_patch target paths ({e}); refusing edit to stay safe."))?;
    let mut out: Vec<String> = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let resolved = abs(cwd, &raw);
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    if out.is_empty() {
        return Err("tcas: apply_patch hook input resolved no target paths; refusing edit to stay safe.".into());
    }
    Ok(out)
}

fn fallback_edit_paths(v: &Value, cwd: &str) -> Vec<String> {
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let mut out: Vec<String> = Vec::new();
    for k in ["file_path", "notebook_path", "path", "Path"] {
        if let Some(p) = s(&input, k) {
            let a = abs(cwd, p);
            if !out.contains(&a) {
                out.push(a);
            }
        }
    }
    if let Some(edits) = input.get("edits").and_then(Value::as_array) {
        for item in edits {
            if let Some(p) = s(item, "file_path") {
                let a = abs(cwd, p);
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        }
    }
    out
}

fn read_paths(v: &Value, cwd: &str) -> Vec<String> {
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let mut out: Vec<String> = Vec::new();
    for k in ["file_path", "path", "Path"] {
        if let Some(p) = s(&input, k) {
            out.push(abs(cwd, p));
        }
    }
    if let Some(files) = v
        .get("tool_response")
        .and_then(|r| r.get("filenames"))
        .and_then(Value::as_array)
    {
        out.extend(files.iter().take(2000).filter_map(Value::as_str).map(|f| abs(cwd, f)));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn pre_edit(
    local: &Local,
    v: &Value,
    cwd: &str,
    workspace_dirs: &[String],
    tool_name: &str,
    paths: Vec<String>,
    known: bool,
    base: HookRequest,
    deadline: Instant,
) {
    if paths.is_empty() {
        if known || local.has_workspaces() {
            decision(
                "deny",
                &format!("tcas: {tool_name} hook input has no target file path; refusing edit to stay safe."),
                None,
            );
        }
        return;
    }
    for p in &paths {
        if let Some(reason) = local.protected(cwd, workspace_dirs, p) {
            decision("deny", &reason, None);
            return;
        }
    }
    let active_paths: Vec<String> = paths.into_iter().filter(|p| !local.is_exempt(p)).collect();
    if !active_paths
        .iter()
        .any(|p| local.managed(p) || local.in_extra_ws_dir(cwd, workspace_dirs, p))
    {
        return;
    }
    let tool = HookTool {
        kind: "edit".into(),
        call_id: s(v, "tool_use_id").unwrap_or("").to_string(),
        name: Some(tool_name.to_string()),
        paths: active_paths,
        ..HookTool::default()
    };
    let h = HookRequest { event: "pre_tool".into(), tool: Some(tool), ..base };
    match contact(local, &h, deadline) {
        Ok(r) if r.decision.as_deref() == Some("deny") => {
            decision("deny", &denial_text_no_wait(&r), None);
        }
        Ok(r) => {
            context("PreToolUse", r.context);
        }
        Err(e) => decision("deny", &unavailable(&e), None),
    }
}

fn pre_bash(
    local: &Local,
    v: &Value,
    cwd: &str,
    sid: &str,
    known: bool,
    base: HookRequest,
    deadline: Instant,
) {
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let command = match input.get("command").and_then(Value::as_str) {
        Some(c) if c.trim().is_empty() => return,
        Some(c) => c,
        None => {
            if known || local.has_workspaces() {
                decision("deny", "tcas: Bash tool input has no command string; refusing tool call to stay safe.", None);
            }
            return;
        }
    };
    let params = PreBashParams {
        command,
        cwd,
        tool_name: "Bash",
        call_id: s(v, "tool_use_id").unwrap_or(""),
        wait_is_bg: false,
        tool_bg: false,
        tool_bg_id: None,
        known_session: local.marked(sid),
        bg_how: "",
    };
    match check_pre_bash(local, params, base, deadline) {
        PreBashDecision::PassThrough => {}
        PreBashDecision::AllowTcas => decision("allow", "tcas command for sessions (tcas)", None),
        PreBashDecision::RewriteWaitToBackground => {
            decision("deny", &super::wait_unsupported(), None);
        }
        PreBashDecision::Deny(reason) => decision("deny", &reason, None),
    }
}

fn handle_permission_request(local: &Local, v: &Value, cwd: &str) {
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let Some(command) = s(&input, "command") else {
        return;
    };
    let approve = local.ws_config(cwd).is_none_or(|c| c.bash.approve_tcas);
    if !approve {
        return;
    }
    let home = tcas_sys::home::user_home().map(|h| h.to_string_lossy().into_owned());
    let parsed = shell::parse(command, cwd, home.as_deref());
    let Some(tcas_args) = guard::tcas_command(&parsed) else {
        return;
    };
    let words: Vec<&str> = tcas_args.iter().map(String::as_str).filter(|a| *a != "--json").collect();
    let is_wait = words.len() >= 2 && words[0] == "lease" && words[1] == "wait";
    if !is_wait && approved(&words) {
        permission_allow();
    }
}

/// Extra directories attached at Codex launch via `--add-dir <dir>`
/// (plus optional `workspace_dirs` / `added_dirs` in JSON for testing).
fn startup_workspace_dirs(v: &Value, pid: i32, cwd: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let expanded = if let Some(rest) = trimmed.strip_prefix("~/")
            && let Some(home) = tcas_sys::home::user_home()
        {
            home.join(rest).to_string_lossy().into_owned()
        } else {
            trimmed.to_string()
        };
        let resolved = abs(cwd, &expanded);
        if Path::new(&resolved).is_dir() && !out.contains(&resolved) {
            out.push(resolved);
        }
    };

    for key in ["added_dirs", "workspace_dirs"] {
        if let Some(arr) = v.get(key).and_then(Value::as_array) {
            for item in arr.iter().filter_map(Value::as_str) {
                push(item);
            }
        }
    }

    let argv = tcas_sys::proc::args(pid);
    let mut i = 1;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" {
            break;
        }
        if let Some(val) = arg.strip_prefix("--add-dir=") {
            push(val);
            i += 1;
            continue;
        }
        if arg == "--add-dir" {
            i += 1;
            if i < argv.len() && !argv[i].starts_with('-') {
                push(&argv[i]);
                i += 1;
            }
            continue;
        }
        i += 1;
    }

    out
}
