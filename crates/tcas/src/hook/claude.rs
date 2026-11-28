//! Claude Code's side of `tcas hook` (harness.md sections 3 to 7; input and
//! output formats as measured in tests/probe/RESULTS.md).

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tcas_core::proto::{HookRequest, HookTool};

use super::{
    Local, PreBashDecision, PreBashParams, abs, check_pre_bash, contact, denial_text, harness_pid,
    unavailable,
};

const EDIT_TOOLS: &[&str] = &["Edit", "Write", "NotebookEdit", "MultiEdit"];
const BG_HOW: &str = "Bash tool, run_in_background";

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty())
}

/// The timeout configured for the hook in hooks.json, in seconds.
fn configured_timeout(event: &str, tool: &str) -> u64 {
    match (event, tool) {
        ("SessionStart", _) => 5,
        ("UserPromptSubmit", _) => 3,
        ("DirectoryAdded", _) => 5,
        ("PreToolUse", "Bash") => 10,
        ("PreToolUse", _) => 8,
        ("PostToolUse", "Bash") => 10,
        ("PostToolUse", _) => 3,
        ("PostToolUseFailure", _) => 10,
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

pub fn run(input: &str) -> i32 {
    let started = Instant::now();
    let local = Local::load();
    let v: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => {
            if input.contains("\"PreToolUse\"") && local.has_workspaces() {
                decision(
                    "deny",
                    &format!("tcas: could not parse PreToolUse hook input ({e}); refusing tool call to stay safe."),
                    None,
                );
                return 0;
            }
            eprintln!("tcas hook claude: the input is not JSON: {e}");
            return 1;
        }
    };
    let event = s(&v, "hook_event_name").unwrap_or("").to_string();
    let Some(session) = s(&v, "session_id").map(str::to_string) else {
        if event == "PreToolUse" && local.has_workspaces() {
            decision("deny", "tcas: PreToolUse hook input has no session_id; refusing tool call.", None);
            return 0;
        }
        eprintln!("tcas hook claude: no session_id in the input");
        return 1;
    };
    let sid = format!("claude:{session}");
    let cwd_raw = s(&v, "cwd").map(str::to_string).unwrap_or_else(|| {
        std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into())
    });
    let cwd = abs("/", &cwd_raw);
    let tool_name = s(&v, "tool_name").unwrap_or("").to_string();
    let deadline =
        started + Duration::from_secs(configured_timeout(&event, &tool_name)).saturating_sub(Duration::from_secs(1));
    let (pid, pid_started_at) = harness_pid();
    let known = local.marked(&sid) || local.managed(&cwd);
    let workspace_dirs = if event == "SessionStart"
        || matches!(event.as_str(), "PreToolUse" | "PostToolUse" | "PostToolUseFailure") && local.managed(&cwd)
    {
        startup_workspace_dirs(&v, pid, &cwd)
    } else {
        Vec::new()
    };
    let base = HookRequest {
        harness: "claude".into(),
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
            write_env(&sid);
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
        "DirectoryAdded" => {
            if !known {
                return 0;
            }
            let Some(dir) = s(&v, "directory") else {
                return 0;
            };
            let h = HookRequest { event: "dir_added".into(), workspace_dirs: vec![abs(&cwd, dir)], ..base };
            let _ = contact(&local, &h, deadline);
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
        "PreToolUse" if EDIT_TOOLS.contains(&tool_name.as_str()) => {
            let paths = edit_paths(&v, &cwd);
            if paths.is_empty() {
                if known || local.has_workspaces() {
                    decision(
                        "deny",
                        &format!("tcas: {tool_name} hook input has no target file path; refusing edit to stay safe."),
                        None,
                    );
                }
                return 0;
            }
            for p in &paths {
                if let Some(reason) = local.protected(&cwd, &workspace_dirs, p) {
                    decision("deny", &reason, None);
                    return 0;
                }
            }
            if !paths
                .iter()
                .any(|p| local.managed(p) || local.in_extra_ws_dir(&cwd, &workspace_dirs, p))
            {
                return 0;
            }
            let tool = HookTool {
                kind: "edit".into(),
                call_id: s(&v, "tool_use_id").unwrap_or("").to_string(),
                name: Some(tool_name.clone()),
                paths,
                ..HookTool::default()
            };
            let h = HookRequest { event: "pre_tool".into(), tool: Some(tool), ..base };
            match contact(&local, &h, deadline) {
                Ok(r) if r.decision.as_deref() == Some("deny") => decision("deny", &denial_text(&r, BG_HOW), None),
                Ok(_) => {}
                Err(e) => decision("deny", &unavailable(&e), None),
            }
            0
        }
        "PreToolUse" if tool_name == "Bash" => {
            pre_bash(&local, &v, &cwd, &sid, known, base, deadline);
            0
        }
        "PostToolUse" | "PostToolUseFailure" => {
            let failed = event == "PostToolUseFailure";
            let call_id = s(&v, "tool_use_id").unwrap_or("").to_string();
            let tool = match tool_name.as_str() {
                t if EDIT_TOOLS.contains(&t) => {
                    let paths = edit_paths(&v, &cwd);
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
                        failed,
                        ..HookTool::default()
                    }
                }
                "Bash" => {
                    if !known {
                        return 0;
                    }
                    let resp = v.get("tool_response").cloned().unwrap_or(Value::Null);
                    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
                    HookTool {
                        kind: "bash".into(),
                        call_id,
                        name: Some(tool_name.clone()),
                        command: s(&input, "command").map(str::to_string),
                        background: input.get("run_in_background").and_then(Value::as_bool).unwrap_or(false),
                        background_id: s(&resp, "backgroundTaskId").map(str::to_string),
                        failed,
                        ..HookTool::default()
                    }
                }
                "Read" | "Grep" => {
                    let paths = read_paths(&v, &cwd);
                    let extra = paths.iter().any(|p| local.in_extra_ws_dir(&cwd, &workspace_dirs, p));
                    if !(known || paths.iter().any(|p| local.managed(p)) || extra) {
                        return 0;
                    }
                    HookTool {
                        kind: "read".into(),
                        call_id,
                        name: Some(tool_name.clone()),
                        paths,
                        failed,
                        ..HookTool::default()
                    }
                }
                _ => {
                    if !local.marked(&sid) {
                        return 0;
                    }
                    HookTool { kind: "other".into(), call_id, name: Some(tool_name.clone()), failed, ..HookTool::default() }
                }
            };
            let h = HookRequest { event: "post_tool".into(), tool: Some(tool), ..base };
            if let Ok(r) = contact(&local, &h, deadline) {
                context(&event, r.context);
            }
            0
        }
        "Stop" | "SubagentStop" | "SessionEnd" => {
            if !local.marked(&sid) {
                return 0;
            }
            let h = match event.as_str() {
                "Stop" => {
                    let running: Option<Vec<String>> =
                        v.get("background_tasks").and_then(Value::as_array).map(|arr| {
                            arr.iter()
                                .filter(|t| s(t, "status").is_none_or(|st| st == "running"))
                                .filter_map(|t| s(t, "id").map(str::to_string))
                                .collect()
                        });
                    HookRequest { event: "stop".into(), background_running: running, ..base }
                }
                "SubagentStop" => HookRequest { event: "agent_stop".into(), ..base },
                _ => HookRequest { event: "session_end".into(), source: s(&v, "reason").map(str::to_string), ..base },
            };
            let _ = contact(&local, &h, deadline);
            0
        }
        _ => 0,
    }
}

/// `export TCAS_SESSION=…` into the file Claude Code sources before each
/// Bash command (harness.md section 2). Needs no tcasd.
fn write_env(sid: &str) {
    let Some(f) = std::env::var_os("CLAUDE_ENV_FILE").filter(|f| !f.is_empty()) else { return };
    let line = format!("export TCAS_SESSION={}\n", tcas_core::pathfmt::shell_quote(sid));
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn edit_paths(v: &Value, cwd: &str) -> Vec<String> {
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let mut out: Vec<String> = Vec::new();
    for k in ["file_path", "notebook_path"] {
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

/// Extra directories attached at Claude Code launch via `--add-dir <dirs...>`
/// or project `.claude/settings*.json` `permissions.additionalDirectories`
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
        if std::path::Path::new(&resolved).is_dir() && !out.contains(&resolved) {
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

    // Parse `--add-dir <dirs...>` / `--add-dir=<dir>` from the harness process argv.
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
            while i < argv.len() && !argv[i].starts_with('-') {
                push(&argv[i]);
                i += 1;
            }
            continue;
        }
        i += 1;
    }

    // Project-scoped `.claude/settings.json` and `.claude/settings.local.json`.
    let cwd_path = std::path::Path::new(cwd);
    for rel in [".claude/settings.json", ".claude/settings.local.json"] {
        if let Ok(text) = std::fs::read_to_string(cwd_path.join(rel))
            && let Ok(cfg) = serde_json::from_str::<Value>(&text)
            && let Some(arr) =
                cfg.get("permissions").and_then(|p| p.get("additionalDirectories")).and_then(Value::as_array)
        {
            for item in arr.iter().filter_map(Value::as_str) {
                push(item);
            }
        }
    }

    out
}

fn read_paths(v: &Value, cwd: &str) -> Vec<String> {
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let mut out: Vec<String> = Vec::new();
    if let Some(p) = s(&input, "file_path") {
        out.push(abs(cwd, p));
    }
    if let Some(files) = v.get("tool_response").and_then(|r| r.get("filenames")).and_then(Value::as_array) {
        out.extend(files.iter().take(2000).filter_map(Value::as_str).map(|f| abs(cwd, f)));
    }
    out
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
    let background = input.get("run_in_background").and_then(Value::as_bool).unwrap_or(false);
    let params = PreBashParams {
        command,
        cwd,
        tool_name: "Bash",
        call_id: s(v, "tool_use_id").unwrap_or(""),
        wait_is_bg: background,
        tool_bg: background,
        tool_bg_id: None,
        known_session: local.marked(sid),
        bg_how: BG_HOW,
    };
    match check_pre_bash(local, params, base, deadline) {
        PreBashDecision::PassThrough => {}
        PreBashDecision::AllowTcas => decision("allow", "tcas command for sessions (tcas)", None),
        PreBashDecision::RewriteWaitToBackground => {
            let mut updated = input.clone();
            updated["run_in_background"] = json!(true);
            decision("allow", "tcas lease wait runs in the background (tcas)", Some(updated));
        }
        PreBashDecision::Deny(reason) => decision("deny", &reason, None),
    }
}
