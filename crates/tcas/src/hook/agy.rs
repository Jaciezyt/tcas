//! AGY's (Antigravity CLI / IDE) side of `tcas hook` (harness.md section 10;
//! input and output formats as measured in tests/probe/RESULTS.md).

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tcas_core::proto::{HookRequest, HookTool};

use super::{
    Local, PreBashDecision, PreBashParams, abs, check_pre_bash, contact, denial_text, harness_pid,
    unavailable,
};

const EDIT_TOOLS: &[&str] = &[
    "edit_file",
    "write_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
];

const READ_TOOLS: &[&str] = &[
    "read_file",
    "view_file",
    "view_file_outline",
    "view_code_item",
    "grep_search",
    "find_by_name",
    "list_dir",
];

const BG_HOW: &str = "run_command tool, WaitMsBeforeAsync: 500";

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty())
}

/// The timeout configured for the hook in hooks.json, in seconds.
fn configured_timeout(event: &str, tool: &str) -> u64 {
    match (event, tool) {
        ("SessionStart" | "PreInvocation" | "PostInvocation" | "Stop", _) => 5,
        ("PreToolUse", "run_command") => 10,
        ("PreToolUse", _) => 8,
        ("PostToolUse", "run_command") => 10,
        ("PostToolUse", _) => 5,
        _ => 5,
    }
}

fn print(v: Value) {
    println!("{v}");
}

fn empty_json() {
    print(json!({}));
}

fn inject_context(text: Option<String>) {
    match text.filter(|t| !t.is_empty()) {
        Some(t) => print(json!({
            "injectSteps": [
                {
                    "systemMessage": {
                        "systemMessage": t
                    }
                }
            ]
        })),
        None => empty_json(),
    }
}

fn decision(dec: &str, reason: &str, overwrite: Option<Value>) {
    let mut o = json!({
        "decision": dec,
        "reason": reason,
    });
    if let Some(ov) = overwrite {
        o["overwrite"] = ov;
    }
    print(o);
}

/// `TCAS_DISABLE` is set: `PreToolUse` prints nothing (pass-through); all
/// other lifecycle hooks output `{}`.
pub fn disabled(input: &str) -> i32 {
    let is_pre_tool = serde_json::from_str::<Value>(input)
        .ok()
        .and_then(|v| v.get("hookEventName").and_then(Value::as_str).map(|s| s == "PreToolUse"))
        .unwrap_or_else(|| input.contains("\"PreToolUse\""));
    if !is_pre_tool {
        empty_json();
    }
    0
}

fn any_agy_marked(local: &Local) -> bool {
    std::fs::read_dir(local.home.sessions_dir())
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("agy:"))
}

fn extract_parent_session(v: &Value, session: &str) -> Option<String> {
    for k in [
        "parentConversationId",
        "parentSessionId",
        "parent_conversation_id",
        "parent_session_id",
        "invokerConversationId",
    ] {
        if let Some(p) = s(v, k).map(str::trim).filter(|p| !p.is_empty() && *p != session) {
            return Some(p.to_string());
        }
    }
    std::env::var("ANTIGRAVITY_PARENT_CONVERSATION_ID")
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty() && p != session)
}

pub fn run(input: &str) -> i32 {
    let started = Instant::now();
    let v: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => {
            if input.contains("\"PreToolUse\"") {
                decision(
                    "deny",
                    &format!("tcas: could not parse PreToolUse hook input ({e}); refusing tool call to stay safe."),
                    None,
                );
                return 0;
            }
            eprintln!("tcas hook agy: the input is not JSON: {e}");
            empty_json();
            return 0;
        }
    };
    let event = s(&v, "hookEventName").unwrap_or("").to_string();
    let Some(session) = s(&v, "conversationId").map(str::to_string) else {
        if event == "PreToolUse" {
            decision("deny", "tcas: PreToolUse hook input has no conversationId; refusing tool call.", None);
            return 0;
        }
        empty_json();
        return 0;
    };
    let sid = format!("agy:{session}");
    // Important (harness.md section 10): the hook process's own pwd is the
    // plugin root, NOT the agent's working directory; always read `cwd` from JSON.
    let cwd_raw = s(&v, "cwd")
        .map(str::to_string)
        .or_else(|| {
            v.get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .filter(|x| !x.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "/".into());
    let cwd = abs("/", &cwd_raw);

    let tc = v.get("toolCall").cloned().unwrap_or(Value::Null);
    let tool_name = s(&tc, "name").unwrap_or("").to_string();
    let call_id = s(&tc, "id").unwrap_or("").to_string();
    let args = tc.get("args").cloned().unwrap_or(Value::Null);
    let last_user_input = s(&v, "lastUserInput").map(str::to_string);
    let parent_session = extract_parent_session(&v, &session);
    // In AGY, `invoke_subagent` conversations carry `lastUserInput == ""` on
    // every hook event while sharing the parent's `agy` process, or explicitly
    // name their parent conversation.
    let subagent_candidate = last_user_input.is_none() || parent_session.is_some();

    let deadline =
        started + Duration::from_secs(configured_timeout(&event, &tool_name)).saturating_sub(Duration::from_secs(1));
    let local = Local::load();
    let (pid, pid_started_at) = harness_pid();
    let workspace_dirs = workspace_paths(&v, &cwd);
    let base = HookRequest {
        harness: "agy".into(),
        event: String::new(),
        session: session.clone(),
        cwd: cwd.clone(),
        pid,
        pid_started_at,
        subagent_candidate,
        parent_session,
        workspace_dirs: workspace_dirs.clone(),
        ..HookRequest::default()
    };
    let known = local.marked(&sid) || local.managed(&cwd) || (subagent_candidate && any_agy_marked(&local));

    match event.as_str() {
        "SessionStart" => {
            if !known {
                empty_json();
                return 0;
            }
            let h = HookRequest { event: "session_start".into(), source: Some("startup".into()), ..base };
            match contact(&local, &h, deadline) {
                Ok(r) => inject_context(r.context),
                Err(_) => empty_json(),
            }
            0
        }
        "PreInvocation" => {
            if !known {
                empty_json();
                return 0;
            }
            let h = HookRequest { event: "prompt".into(), prompt: last_user_input, ..base };
            match contact(&local, &h, deadline) {
                Ok(r) => inject_context(r.context),
                Err(_) => empty_json(),
            }
            0
        }
        "PostInvocation" => {
            if !known {
                empty_json();
                return 0;
            }
            let h = HookRequest { event: "post_invocation".into(), ..base };
            match contact(&local, &h, deadline) {
                Ok(r) => inject_context(r.context),
                Err(_) => empty_json(),
            }
            0
        }
        "PreToolUse" if EDIT_TOOLS.contains(&tool_name.as_str()) => {
            let paths = edit_paths(&args, &cwd);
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
                // 0-byte stdout passes through to AGY's own permission flow.
                return 0;
            }
            let tool = HookTool {
                kind: "edit".into(),
                call_id,
                name: Some(tool_name),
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
        "PreToolUse" if tool_name == "run_command" => {
            pre_command(&local, &args, &call_id, &cwd, &sid, known, base, deadline);
            0
        }
        "PreToolUse" => {
            // Any other tool: 0-byte stdout lets AGY proceed normally.
            0
        }
        "PostToolUse" => {
            let failed = s(&v, "error").is_some();
            let tool = match tool_name.as_str() {
                t if EDIT_TOOLS.contains(&t) => {
                    let paths = edit_paths(&args, &cwd);
                    let extra = paths.iter().any(|p| local.in_extra_ws_dir(&cwd, &workspace_dirs, p));
                    let outside =
                        local.managed(&cwd) && paths.iter().any(|p| local.root_of(p).is_none() && !local.is_exempt(p));
                    if !(known || paths.iter().any(|p| local.managed(p)) || extra || outside) {
                        empty_json();
                        return 0;
                    }
                    HookTool {
                        kind: "edit".into(),
                        call_id,
                        name: Some(tool_name),
                        paths,
                        failed,
                        ..HookTool::default()
                    }
                }
                "run_command" => {
                    if !known {
                        empty_json();
                        return 0;
                    }
                    // In AGY, `PostToolUse` for `run_command` fires when the command
                    // actually terminates (even if it transitioned to background or was
                    // `IsDaemon`), so `background_id` is `None`: `post_tool` closes and
                    // reconciles the window (`call_id`, `bg:<call_id>`, or `bg:daemon:<call_id>`).
                    HookTool {
                        kind: "bash".into(),
                        call_id,
                        name: Some(tool_name),
                        command: cmd_str(&args).map(str::to_string),
                        background: false,
                        background_id: None,
                        failed,
                        ..HookTool::default()
                    }
                }
                t if READ_TOOLS.contains(&t) => {
                    let paths = read_paths(&args, &cwd);
                    let extra = paths.iter().any(|p| local.in_extra_ws_dir(&cwd, &workspace_dirs, p));
                    if !(known || paths.iter().any(|p| local.managed(p)) || extra) {
                        empty_json();
                        return 0;
                    }
                    HookTool {
                        kind: "read".into(),
                        call_id,
                        name: Some(tool_name),
                        paths,
                        failed,
                        ..HookTool::default()
                    }
                }
                _ => {
                    if !known {
                        empty_json();
                        return 0;
                    }
                    HookTool { kind: "other".into(), call_id, name: Some(tool_name), failed, ..HookTool::default() }
                }
            };
            let h = HookRequest { event: "post_tool".into(), tool: Some(tool), defer_context: true, ..base };
            let _ = contact(&local, &h, deadline);
            empty_json();
            0
        }
        "Stop" => {
            if !known {
                empty_json();
                return 0;
            }
            let fully_idle = v.get("fullyIdle").and_then(Value::as_bool).unwrap_or(true);
            let h = if fully_idle {
                HookRequest { event: "stop".into(), background_running: Some(vec![]), ..base }
            } else {
                HookRequest { event: "stop".into(), keep_background: true, ..base }
            };
            let _ = contact(&local, &h, deadline);
            empty_json();
            0
        }
        _ => {
            empty_json();
            0
        }
    }
}

fn edit_paths(args: &Value, cwd: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for k in ["Path", "TargetFile", "AbsolutePath", "file_path"] {
        if let Some(p) = s(args, k) {
            let a = abs(cwd, p);
            if !out.contains(&a) {
                out.push(a);
            }
        }
    }
    out
}

fn workspace_paths(v: &Value, cwd: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(arr) = v.get("workspacePaths").and_then(Value::as_array) {
        for raw in arr.iter().filter_map(Value::as_str) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let resolved = abs(cwd, trimmed);
            if !out.contains(&resolved) {
                out.push(resolved);
            }
        }
    }
    out
}

fn read_paths(args: &Value, cwd: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for k in ["Path", "AbsolutePath", "SearchPath", "SearchDirectory", "DirectoryPath", "file_path", "path"] {
        if let Some(p) = s(args, k) {
            let a = abs(cwd, p);
            if !out.contains(&a) {
                out.push(a);
            }
        }
    }
    out
}

fn cmd_str(args: &Value) -> Option<&str> {
    s(args, "CommandLine").or_else(|| s(args, "command"))
}

fn cmd_field(args: &Value) -> Option<&str> {
    args.get("CommandLine")
        .and_then(Value::as_str)
        .or_else(|| args.get("command").and_then(Value::as_str))
}

fn is_wait_bg(args: &Value) -> bool {
    let is_daemon = args.get("IsDaemon").and_then(Value::as_bool).unwrap_or(false);
    let wait_ms = args.get("WaitMsBeforeAsync").and_then(Value::as_i64);
    is_daemon || wait_ms.is_some_and(|w| w <= 500)
}

#[allow(clippy::too_many_arguments)]
fn pre_command(
    local: &Local,
    args: &Value,
    call_id: &str,
    cwd: &str,
    sid: &str,
    known: bool,
    base: HookRequest,
    deadline: Instant,
) {
    let command = match cmd_field(args) {
        Some(c) if c.trim().is_empty() => return,
        Some(c) => c,
        None => {
            if known || local.has_workspaces() {
                decision(
                    "deny",
                    "tcas: run_command hook input has no CommandLine; refusing tool call to stay safe.",
                    None,
                );
            }
            return;
        }
    };
    let is_daemon = args.get("IsDaemon").and_then(Value::as_bool).unwrap_or(false);
    let wait_bg = is_wait_bg(args);
    // In AGY, any `run_command` may transition to an in-turn async task once
    // `WaitMsBeforeAsync` (<= 10s) elapses; `IsDaemon: true` outlives `Stop(fullyIdle: true)`.
    let tool_bg_id = if !call_id.is_empty() {
        if is_daemon {
            Some(format!("daemon:{call_id}"))
        } else {
            Some(call_id.to_string())
        }
    } else {
        None
    };
    let known_session = local.marked(sid) || (base.subagent_candidate && any_agy_marked(local));
    let params = PreBashParams {
        command,
        cwd,
        tool_name: "run_command",
        call_id,
        wait_is_bg: wait_bg,
        tool_bg: tool_bg_id.is_some(),
        tool_bg_id,
        known_session,
        bg_how: BG_HOW,
    };
    match check_pre_bash(local, params, base, deadline) {
        PreBashDecision::PassThrough => {}
        PreBashDecision::AllowTcas => decision("allow", "tcas command for sessions (tcas)", None),
        PreBashDecision::RewriteWaitToBackground => decision(
            "allow",
            "tcas lease wait runs in the background (tcas)",
            Some(json!({ "WaitMsBeforeAsync": 500 })),
        ),
        PreBashDecision::Deny(reason) => decision("deny", &reason, None),
    }
}
