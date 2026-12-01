//! End-to-end integration tests for OpenAI Codex CLI support (`tcas hook codex`,
//! `apply_patch` single/multi-file/rename atomic leases, shell guardrails,
//! `PermissionRequest`, no-background-wait handling, `Stop` reconciliation of
//! failed patches & yielded commands, fail-closed guarantees, `Local` fast path
//! with `~/.codex` & `$CODEX_HOME`, session identity, subagents, and `git-hook`).

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde_json::{Value, json};

use common::*;

struct CodexS<'a> {
    t: &'a T,
    id: String,
    cwd: PathBuf,
    proc: Child,
    runner: HarnessRunner,
    calls: std::cell::Cell<u32>,
}

impl Drop for CodexS<'_> {
    fn drop(&mut self) {
        self.runner.close_stdin();
        let _ = self.proc.kill();
        let _ = self.proc.wait();
    }
}

struct CodexOut {
    code: i32,
    raw: String,
    v: Value,
    err: String,
}

impl CodexOut {
    fn denied(&self) -> bool {
        self.v["hookSpecificOutput"]["permissionDecision"] == "deny"
    }
    fn allowed(&self) -> bool {
        self.v["hookSpecificOutput"]["permissionDecision"] == "allow"
    }
    fn perm_allowed(&self) -> bool {
        self.v["hookSpecificOutput"]["decision"]["behavior"] == "allow"
    }
    fn passthrough(&self) -> bool {
        self.raw.is_empty()
    }
    fn reason(&self) -> String {
        self.v["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }
    fn context(&self) -> String {
        self.v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }
}

struct CodexBash {
    pre: CodexOut,
    run: Option<Run>,
    post: Option<CodexOut>,
}

impl CodexBash {
    fn denied(&self) -> bool {
        self.pre.denied()
    }
    fn reason(&self) -> String {
        self.pre.reason()
    }
    fn context(&self) -> String {
        self.post.as_ref().map(CodexOut::context).unwrap_or_default()
    }
}

impl<'a> CodexS<'a> {
    fn at(t: &'a T, id: &str, cwd: &Path) -> CodexS<'a> {
        let (proc, runner) = spawn_harness_proc(&t.root);
        CodexS {
            t,
            id: id.into(),
            cwd: cwd.to_path_buf(),
            proc,
            runner,
            calls: 0.into(),
        }
    }

    fn sid(&self) -> String {
        format!("codex:{}", self.id)
    }

    fn call_id(&self) -> String {
        self.calls.set(self.calls.get() + 1);
        format!("call_{}_{}", self.id, self.calls.get())
    }

    fn hook(&self, input: Value) -> CodexOut {
        self.hook_env(input, &[])
    }

    fn hook_env(&self, mut input: Value, env: &[(&str, &str)]) -> CodexOut {
        if input.get("session_id").is_none() {
            input["session_id"] = json!(self.id);
        }
        if input.get("cwd").is_none() {
            input["cwd"] = json!(self.cwd);
        }
        if input.get("transcript_path").is_none() {
            input["transcript_path"] = Value::Null;
        }
        self.hook_raw(&input.to_string(), env)
    }

    fn hook_raw(&self, raw_stdin: &str, env: &[(&str, &str)]) -> CodexOut {
        let mut c = Command::new(TCAS);
        c.args(["hook", "codex"])
            .current_dir(&self.cwd)
            .env("TCAS_HOME", &self.t.home)
            .env("TCAS_HOOK_PID", self.proc.id().to_string())
            .env_remove("TCAS_SESSION")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("ANTIGRAVITY_AGENT")
            .env_remove("CODEX_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("CODEX_SANDBOX")
            .env_remove("CODEX_CI")
            .env_remove("CODEX_HOME")
            .env_remove("TCAS_DISABLE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            c.env(k, v);
        }
        let mut child = c.spawn().unwrap();
        child.stdin.take().unwrap().write_all(raw_stdin.as_bytes()).unwrap();
        let o = child.wait_with_output().unwrap();
        let raw = String::from_utf8_lossy(&o.stdout).trim().to_string();
        let v = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("Codex hook output is not JSON ({e}): {raw}"))
        };
        CodexOut {
            code: o.status.code().unwrap_or(-1),
            raw,
            v,
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    fn start(&self, source: &str) -> CodexOut {
        let out = self.hook(json!({
            "hook_event_name": "SessionStart",
            "source": source,
            "model": "gpt-6.1-sol",
            "permission_mode": "default"
        }));
        assert_eq!(out.code, 0, "{}", out.err);
        out
    }

    fn prompt(&self, text: &str) -> CodexOut {
        let out = self.hook(json!({
            "hook_event_name": "UserPromptSubmit",
            "turn_id": "turn-1",
            "prompt": text,
            "model": "gpt-6.1-sol",
            "permission_mode": "default"
        }));
        assert_eq!(out.code, 0, "{}", out.err);
        out
    }

    fn pre_patch(&self, patch_text: &str) -> (String, CodexOut) {
        let cid = self.call_id();
        let out = self.hook(json!({
            "hook_event_name": "PreToolUse",
            "turn_id": "turn-1",
            "tool_name": "apply_patch",
            "tool_use_id": cid,
            "tool_input": { "command": patch_text }
        }));
        assert_eq!(out.code, 0, "{}", out.err);
        (cid, out)
    }

    fn post_patch(&self, cid: &str, patch_text: &str, response: &str) -> CodexOut {
        let out = self.hook(json!({
            "hook_event_name": "PostToolUse",
            "turn_id": "turn-1",
            "tool_name": "apply_patch",
            "tool_use_id": cid,
            "tool_input": { "command": patch_text },
            "tool_response": response
        }));
        assert_eq!(out.code, 0, "{}", out.err);
        out
    }

    fn perm_bash(&self, command: &str) -> CodexOut {
        let out = self.hook(json!({
            "hook_event_name": "PermissionRequest",
            "turn_id": "turn-1",
            "tool_name": "Bash",
            "tool_input": { "command": command, "description": "run command" }
        }));
        assert_eq!(out.code, 0, "{}", out.err);
        out
    }

    fn bash(&self, command: &str) -> CodexBash {
        let cid = self.call_id();
        let pre = self.hook(json!({
            "hook_event_name": "PreToolUse",
            "turn_id": "turn-1",
            "tool_name": "Bash",
            "tool_use_id": cid,
            "tool_input": { "command": command }
        }));
        assert_eq!(pre.code, 0, "{}", pre.err);
        if pre.denied() {
            return CodexBash { pre, run: None, post: None };
        }
        let run = self.sh(command);
        let combined = format!("{}{}", run.out, run.err);
        let post = self.hook(json!({
            "hook_event_name": "PostToolUse",
            "turn_id": "turn-1",
            "tool_name": "Bash",
            "tool_use_id": cid,
            "tool_input": { "command": command },
            "tool_response": combined
        }));
        assert_eq!(post.code, 0, "{}", post.err);
        CodexBash { pre, run: Some(run), post: Some(post) }
    }

    fn sh(&self, command: &str) -> Run {
        self.sh_with_ids(&self.id, &self.id, command)
    }

    fn sh_with_ids(&self, session_id: &str, thread_id: &str, command: &str) -> Run {
        let home_s = self.t.home.to_string_lossy().into_owned();
        let path_s = path_with_tcas();
        let env_set = [
            ("TCAS_HOME", home_s.as_str()),
            ("CODEX_SESSION_ID", session_id),
            ("CODEX_THREAD_ID", thread_id),
            ("PATH", path_s.as_str()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ];
        let env_unset = [
            "TCAS_SESSION",
            "CLAUDE_CODE_SESSION_ID",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_AGENT",
            "TCAS_ALLOW",
        ];
        self.runner.run_job(&JobSpec {
            cwd: &self.cwd,
            prog: "/bin/sh",
            args: &["-c", command],
            env_set: &env_set,
            env_unset: &env_unset,
            stdin_bytes: b"",
        })
    }

    fn tcas(&self, args: &[&str]) -> Run {
        self.tcas_with_ids(&self.id, &self.id, args)
    }

    fn tcas_with_ids(&self, session_id: &str, thread_id: &str, args: &[&str]) -> Run {
        let home_s = self.t.home.to_string_lossy().into_owned();
        let env_set = [
            ("TCAS_HOME", home_s.as_str()),
            ("CODEX_SESSION_ID", session_id),
            ("CODEX_THREAD_ID", thread_id),
        ];
        let env_unset = [
            "TCAS_SESSION",
            "CLAUDE_CODE_SESSION_ID",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_AGENT",
        ];
        self.runner.run_job(&JobSpec {
            cwd: &self.cwd,
            prog: TCAS,
            args,
            env_set: &env_set,
            env_unset: &env_unset,
            stdin_bytes: b"",
        })
    }

    fn stop(&self) -> CodexOut {
        let out = self.hook(json!({
            "hook_event_name": "Stop",
            "turn_id": "turn-1",
            "stop_hook_active": false,
            "last_assistant_message": "Done."
        }));
        assert_eq!(out.code, 0, "{}", out.err);
        out
    }

    fn end(&self, reason: &str) -> CodexOut {
        let out = self.hook(json!({
            "hook_event_name": "SessionEnd",
            "reason": reason
        }));
        assert_eq!(out.code, 0, "{}", out.err);
        out
    }
}

#[test]
fn codex_apply_patch_single_multifile_rename_and_all_or_nothing_conflicts() {
    let t = T::new();
    let app = t.repo(
        "app",
        &[
            ("keep.txt", "line1\nline2\n"),
            ("old.txt", "move me\n"),
            ("del.txt", "delete me\n"),
            ("other.txt", "claude work\n"),
        ],
    );
    t.ok(None, &["workspace", "open", app.to_str().unwrap()]);

    let claude = S::at(&t, "cc111111-2222", &app);
    claude.start("startup");
    assert_eq!(
        claude
            .tcas(&["lease", "acquire", "dir/moved.txt", "--brief", "Preparing dir/moved.txt layout"])
            .code,
        0
    );
    assert!(!claude.edit(&app.join("other.txt"), "claude dirty\n").denied());

    let codex = CodexS::at(&t, "01a230ea-d9b3-7e23", &app);
    let intro = codex.start("startup");
    assert!(intro.context().contains("managed by TCAS (mode: auto)"), "{}", intro.context());
    assert!(intro.context().contains("Preparing dir/moved.txt layout"), "{}", intro.context());
    codex.prompt("Refactor keep.txt, add sub/new.txt, move old.txt to dir/moved.txt, delete del.txt");

    let multi_patch = "\
*** Begin Patch
*** Update File: keep.txt
@@
 line1
-line2
+line2-edited
*** Add File: sub/new.txt
+created
*** Update File: old.txt
*** Move to: dir/moved.txt
@@
-move me
+moved
*** Delete File: del.txt
*** End Patch";

    // 1. Rename destination `dir/moved.txt` is held by Claude -> ENTIRE 4-file patch is denied,
    // ZERO leases are granted to Codex, and denial reason never offers `tcas lease wait`.
    let (_, denied_dst) = codex.pre_patch(multi_patch);
    assert!(denied_dst.denied(), "expected deny when rename destination is held");
    assert!(denied_dst.reason().contains("Preparing dir/moved.txt layout"), "{}", denied_dst.reason());
    assert!(
        !denied_dst.reason().contains("tcas lease wait"),
        "Codex denial must not offer background tcas lease wait: {}",
        denied_dst.reason()
    );
    assert!(
        denied_dst.reason().contains("notified on a later turn"),
        "{}",
        denied_dst.reason()
    );
    assert!(
        !leases(&t).iter().any(|l| l.0 == codex.sid()),
        "all-or-nothing: Codex must hold 0 leases after multi-file denial: {:?}",
        leases(&t)
    );

    // 2. Release `dir/moved.txt` on Claude, but hold rename SOURCE `old.txt` -> still denied all-or-nothing!
    assert_eq!(claude.tcas(&["lease", "release", "dir/moved.txt"]).code, 0);
    assert_eq!(
        claude
            .tcas(&["lease", "acquire", "old.txt", "--brief", "Editing old.txt source"])
            .code,
        0
    );
    let (_, denied_src) = codex.pre_patch(multi_patch);
    assert!(denied_src.denied(), "expected deny when rename source is held");
    assert!(denied_src.reason().contains("Editing old.txt source"), "{}", denied_src.reason());
    assert!(!leases(&t).iter().any(|l| l.0 == codex.sid()));

    // 3. Claude releases `old.txt` -> Codex gets release notice on next UserPromptSubmit,
    // then the 4-op `apply_patch` succeeds and acquires all 5 target paths atomically!
    assert_eq!(claude.tcas(&["lease", "release", "old.txt"]).code, 0);
    let wake = codex.prompt("Try applying the patch again");
    assert!(wake.context().contains("old.txt"), "{}", wake.context());

    let (cid, ok_pre) = codex.pre_patch(multi_patch);
    assert!(!ok_pre.denied(), "{}", ok_pre.reason());
    std::fs::write(app.join("keep.txt"), "line1\nline2-edited\n").unwrap();
    std::fs::create_dir_all(app.join("sub")).unwrap();
    std::fs::write(app.join("sub/new.txt"), "created\n").unwrap();
    std::fs::create_dir_all(app.join("dir")).unwrap();
    std::fs::write(app.join("dir/moved.txt"), "moved\n").unwrap();
    std::fs::remove_file(app.join("old.txt")).unwrap();
    std::fs::remove_file(app.join("del.txt")).unwrap();
    let post = codex.post_patch(&cid, multi_patch, "Success. Updated the following files:\nM keep.txt\nA sub/new.txt\nR dir/moved.txt\nD del.txt\n");
    // 5 implicit file leases (>= hint_after_files=3) triggers the upfront-acquire suggestion!
    assert!(post.context().contains("tcas lease acquire"), "{}", post.context());

    let codex_held: Vec<String> = leases(&t)
        .into_iter()
        .filter(|l| l.0 == codex.sid())
        .map(|l| l.1)
        .collect();
    assert_eq!(
        codex_held,
        vec!["del.txt", "dir/moved.txt", "keep.txt", "old.txt", "sub/new.txt"]
    );

    // 4. `tcas commit` from Codex commits all added, updated, moved, and deleted files
    // while leaving Claude's dirty `other.txt` uncommitted!
    let cm = codex.tcas(&["commit", "-m", "feat: apply multifile patch"]);
    assert_eq!(cm.code, 0, "{}\n{}", cm.out, cm.err);
    assert!(
        !leases(&t).iter().any(|l| l.0 == codex.sid()),
        "clean implicit leases must release after commit: {:?}",
        leases(&t)
    );
    assert_eq!(std::fs::read_to_string(app.join("other.txt")).unwrap(), "claude dirty\n");
    let status = git_text(&app, &["status", "--porcelain"]);
    assert_eq!(status.trim(), "M other.txt", "{status}");

    // 5. Strict mode multi-file patch rolls back partial grants if any target path is unheld.
    t.ok(None, &["workspace", "set", "mode", "strict", "--workspace", app.to_str().unwrap()]);
    assert_eq!(codex.tcas(&["lease", "acquire", "keep.txt", "--brief", "strict keep"]).code, 0);
    let strict_patch = "\
*** Begin Patch
*** Update File: keep.txt
@@
-line1
+strict1
*** Add File: unheld.txt
+nope
*** End Patch";
    let (_, strict_pre) = codex.pre_patch(strict_patch);
    assert!(strict_pre.denied());
    assert!(strict_pre.reason().contains("strict mode"), "{}", strict_pre.reason());
    assert!(strict_pre.reason().contains("unheld.txt"), "{}", strict_pre.reason());
    assert!(
        !leases(&t).iter().any(|l| l.1 == "unheld.txt"),
        "strict rollback must not leave unheld.txt leased: {:?}",
        leases(&t)
    );
}

#[test]
fn codex_shell_guard_permission_request_wait_rejection_and_stop_reconcile() {
    let t = T::new();
    let app = t.repo("app", &[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")]);
    t.ok(None, &["workspace", "open", app.to_str().unwrap()]);

    let claude = S::at(&t, "cc222222-3333", &app);
    claude.start("startup");
    assert!(!claude.edit(&app.join("a.txt"), "claude wip\n").denied());

    let codex = CodexS::at(&t, "01b440fb-1111-2222", &app);
    codex.start("startup");

    // 1. PermissionRequest: approves safe non-wait `tcas` commands, skips unsafe/wait/git commands.
    assert!(codex.perm_bash("tcas status").perm_allowed());
    assert!(codex.perm_bash("tcas lease acquire b.txt --brief \"edit b\"").perm_allowed());
    assert!(codex.perm_bash("tcas --json whoami").perm_allowed());
    assert!(codex.perm_bash("tcas lease wait a.txt --brief \"wait\"").passthrough());
    assert!(codex.perm_bash("tcas lease release --force a.txt").passthrough());
    assert!(codex.perm_bash("tcas commit -m \"msg\"").passthrough());
    assert!(codex.perm_bash("git status").passthrough());

    // 2. PreToolUse Bash: approves `tcas status`, refuses standalone AND compound `tcas lease wait`.
    let pre_status = codex.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_use_id": "call_st",
        "tool_input": { "command": "tcas status" }
    }));
    assert!(pre_status.allowed());

    for wait_cmd in [
        "tcas lease wait a.txt --brief \"wait for a\"",
        "tcas lease wait a.txt && echo after",
    ] {
        let w = codex.bash(wait_cmd);
        assert!(w.denied(), "{wait_cmd}");
        assert!(w.reason().contains("not supported in Codex"), "{}", w.reason());
    }

    // 3. PreToolUse Bash guardrails: destructive git commands and session env tampering refused.
    for blocked_cmd in [
        "git reset --hard",
        "git stash",
        "git add -A",
        "CODEX_SESSION_ID=fake tcas whoami",
        "env -u CODEX_THREAD_ID git status",
    ] {
        let res = codex.bash(blocked_cmd);
        assert!(res.denied(), "expected {blocked_cmd:?} to be blocked");
    }

    // 4. Non-zero Bash exit still fires PostToolUse and reconciles modified `b.txt`
    // (and overreach on `a.txt` delivers a warning via PostToolUse context).
    let fail_sh = codex.bash("printf 'from-bash\\n' > b.txt && exit 1");
    assert!(!fail_sh.denied());
    assert_eq!(fail_sh.run.as_ref().unwrap().code, 1);
    assert!(
        leases(&t).iter().any(|l| l.0 == codex.sid() && l.1 == "b.txt" && l.2 == "bash"),
        "non-zero Bash exit must reconcile b.txt: {:?}",
        leases(&t)
    );
    let overreach = codex.bash("printf 'oops\\n' >> a.txt");
    assert!(!overreach.denied());
    assert!(overreach.context().contains("a.txt"), "{}", overreach.context());
    std::fs::write(app.join("a.txt"), "claude wip\n").unwrap();

    // 5. Failed `apply_patch` (PreToolUse fires, PostToolUse skipped) + yielded `unified_exec` Bash
    // (PreToolUse fires, PostToolUse skipped): `Stop` closes dangling edit call and reconciles `c.txt`!
    let (_, patch_pre) = codex.pre_patch("*** Begin Patch\n*** Update File: c.txt\n@@\n-NO_MATCH\n+x\n*** End Patch");
    assert!(!patch_pre.denied());

    let yield_cid = codex.call_id();
    let yield_pre = codex.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_use_id": yield_cid,
        "tool_input": { "command": "printf 'yielded\\n' > c.txt" }
    }));
    assert!(!yield_pre.denied());
    std::fs::write(app.join("c.txt"), "yielded\n").unwrap();

    // Turn ends without PostToolUse for either call -> `Stop` closes and reconciles!
    codex.stop();
    let st_json = t.ok(None, &["--json", "session", "list"]).json();
    let codex_row = st_json
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == codex.sid())
        .expect("codex session");
    assert_eq!(codex_row["state"], "idle");

    // `/clear` in the same process hands off dirty leases to the new Codex session ID,
    // and `SessionEnd` on exit orphans uncommitted dirty files while releasing clean ones.
    codex.end("clear");
    let codex_after_clear = CodexS {
        t: &t,
        id: "01b440fb-9999-clear".into(),
        cwd: app.clone(),
        proc: Command::new("sleep").arg("600").stdin(Stdio::null()).spawn().unwrap(),
        runner: codex.runner.clone(),
        calls: 0.into(),
    };
    // Simulate same harness PID across `/clear`:
    let clear_start = codex.hook(json!({
        "session_id": codex_after_clear.id,
        "hook_event_name": "SessionStart",
        "source": "clear"
    }));
    assert!(clear_start.context().contains("b.txt"), "{}", clear_start.context());
    assert!(leases(&t).iter().any(|l| l.0 == codex_after_clear.sid() && l.1 == "b.txt"));
}

#[test]
fn codex_fail_closed_protected_paths_and_wrapper_script() {
    let t = T::new();
    let app = t.repo("app", &[("a.txt", "a\n")]);
    t.ok(None, &["workspace", "open", app.to_str().unwrap()]);

    let codex = CodexS::at(&t, "01c550fc-3333-4444", &app);
    codex.start("startup");

    // 1. Protected paths (`.tcas.toml` and `$TCAS_HOME/...`) refused even inside multi-file patches.
    let (_, p_toml) = codex.pre_patch(
        "*** Begin Patch\n*** Update File: a.txt\n@@\n-a\n+a2\n*** Add File: .tcas.toml\n+mode = \"auto\"\n*** End Patch",
    );
    assert!(p_toml.denied());
    assert!(p_toml.reason().contains(".tcas.toml"), "{}", p_toml.reason());
    assert!(!leases(&t).iter().any(|l| l.0 == codex.sid()));

    let home_cfg = t.home.join("config.toml");
    let (_, p_home) = codex.pre_patch(&format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-[exempt]\n+[exempt]\n*** End Patch",
        home_cfg.display()
    ));
    assert!(p_home.denied());
    assert!(p_home.reason().contains("Only the user can change it"), "{}", p_home.reason());

    // 2. Malformed, empty, concatenated patches, missing command, missing session_id, and broken JSON
    // ALL fail closed with `permissionDecision == "deny"` (exit 0) so Codex never fails open!
    for bad_patch in [
        "",
        "not a patch",
        "*** Begin Patch\n*** End Patch",
        "*** Begin Patch\n*** Add File: a.txt\n+ok\n*** End Patch\n*** Begin Patch\n*** Delete File: b.txt\n*** End Patch",
    ] {
        let (_, out) = codex.pre_patch(bad_patch);
        assert!(out.denied(), "bad patch {bad_patch:?} must fail closed");
    }

    let no_sid = codex.hook_raw(
        r#"{"hook_event_name":"PreToolUse","tool_name":"apply_patch","tool_input":{"command":"*** Begin Patch\n*** Add File: a.txt\n+x\n*** End Patch"}}"#,
        &[],
    );
    assert_eq!(no_sid.code, 0);
    assert!(no_sid.denied());

    let bad_json = codex.hook_raw("not-json{broken", &[]);
    assert_eq!(bad_json.code, 0);
    assert!(bad_json.denied());

    // 3. Unreachable `tcasd` fails closed on both `apply_patch` and `Bash`.
    t.ok(None, &["daemon", "stop"]);
    let blocked_home = t.root.join("blocked-tcas-home");
    std::fs::create_dir_all(&blocked_home).unwrap();
    std::fs::copy(t.home.join("workspaces.json"), blocked_home.join("workspaces.json")).unwrap();
    // Place a directory at `tcasd.sock` so `connect` and `spawn_daemon` cannot serve requests.
    std::fs::create_dir_all(blocked_home.join("tcasd.sock")).unwrap();
    let dead_patch = codex.hook_env(
        json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "apply_patch",
            "tool_use_id": "dead1",
            "tool_input": { "command": "*** Begin Patch\n*** Update File: a.txt\n@@\n-a\n+b\n*** End Patch" }
        }),
        &[("TCAS_HOME", blocked_home.to_str().unwrap()), ("TCAS_HOOK_PID", "1")],
    );
    // Note: keep deadline short? `ensure` waits 2s max, then returns `unavailable` -> `deny`!
    assert!(dead_patch.denied(), "unreachable tcasd must fail closed: {}", dead_patch.raw);
    assert!(dead_patch.reason().contains("not available"), "{}", dead_patch.reason());

    // 4. Test `plugins/codex/bin/tcas` wrapper script when `tcas` binary is missing.
    let uhome = t.root.join("uhome_fwd");
    std::fs::create_dir_all(&uhome).unwrap();
    let path_out = t.cmd(None, &["plugin", "path", "codex"]).env("HOME", &uhome).output().unwrap();
    let plugin_dir = PathBuf::from(String::from_utf8_lossy(&path_out.stdout).trim());
    let fwd = plugin_dir.join("bin/tcas");
    // Strip `TCAS_BUILT` so a copy of the wrapper cannot find the test `tcas` binary.
    let stripped_fwd = t.root.join("codex-bin-tcas-stripped");
    let fwd_src = std::fs::read_to_string(&fwd).unwrap();
    let fwd_no_built: String = fwd_src
        .lines()
        .map(|l| if l.starts_with("TCAS_BUILT=") { "TCAS_BUILT=\"\"" } else { l })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&stripped_fwd, fwd_no_built).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stripped_fwd, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run_fwd = |thome: &Path, ev_json: &str| -> String {
        let mut c = Command::new(&stripped_fwd);
        c.args(["hook", "codex"])
            .env("TCAS_HOME", thome)
            .env("HOME", &uhome)
            .env("PATH", "/usr/bin:/bin")
            .env_remove("TCAS_BIN")
            .env_remove("TCAS_DISABLE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut ch = c.spawn().unwrap();
        ch.stdin.take().unwrap().write_all(ev_json.as_bytes()).unwrap();
        String::from_utf8_lossy(&ch.wait_with_output().unwrap().stdout).trim().to_string()
    };

    let empty_thome = t.root.join("empty-codex-thome");
    std::fs::create_dir_all(&empty_thome).unwrap();
    assert_eq!(run_fwd(&empty_thome, r#"{"hook_event_name":"PreToolUse"}"#), "");

    std::fs::write(
        empty_thome.join("workspaces.json"),
        r#"{"version":1,"workspaces":[{"id":"w1"}],"exempt":[]}"#,
    )
    .unwrap();
    let denied_v: Value = serde_json::from_str(&run_fwd(&empty_thome, r#"{"hook_event_name":"PreToolUse"}"#)).unwrap();
    assert_eq!(denied_v["hookSpecificOutput"]["permissionDecision"], "deny");
    // Even malformed JSON fails closed when `workspaces.json` has active workspaces!
    let malformed_v: Value = serde_json::from_str(&run_fwd(&empty_thome, "garbled")).unwrap();
    assert_eq!(malformed_v["hookSpecificOutput"]["permissionDecision"], "deny");
    // Non-PreToolUse hooks exit silently.
    assert_eq!(run_fwd(&empty_thome, r#"{"hook_event_name":"PostToolUse"}"#), "");
    assert_eq!(run_fwd(&empty_thome, r#"{"hook_event_name":"SessionEnd"}"#), "");
}

#[test]
fn codex_local_fast_path_custom_codex_home_and_builtin_exempt() {
    let t = T::new();
    let outside = t.repo("outside", &[("o.txt", "o\n")]);
    let custom_ch = t.root.join("my_custom_codex_home");
    std::fs::create_dir_all(&custom_ch).unwrap();

    // 1. Outside any workspace, hooks exit 0 without starting `tcasd`.
    let s_out = CodexS::at(&t, "fast-1111", &outside);
    assert!(s_out.start("startup").passthrough());
    let (_, pre_out) = s_out.pre_patch("*** Begin Patch\n*** Update File: o.txt\n@@\n-o\n+o2\n*** End Patch");
    assert!(pre_out.passthrough());
    let pre_sh = s_out.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_use_id": "b1",
        "tool_input": { "command": "git status" }
    }));
    assert!(pre_sh.passthrough());
    assert!(t.pid().is_none(), "Local fast path must not start tcasd");

    // 2. Built-in exempt list (`builtin = true`) includes both `~/.codex` and `$CODEX_HOME`.
    let uhome = t.root.join("uhome_ex");
    std::fs::create_dir_all(uhome.join(".codex")).unwrap();
    let builtin_home = t.root.join("builtin_tcas_home");
    std::fs::create_dir_all(&builtin_home).unwrap();
    std::fs::write(builtin_home.join("config.toml"), "[exempt]\nbuiltin = true\n").unwrap();
    let ex_out = Command::new(TCAS)
        .args(["--json", "exempt", "list"])
        .env("TCAS_HOME", &builtin_home)
        .env("HOME", &uhome)
        .env("CODEX_HOME", &custom_ch)
        .output()
        .unwrap();
    assert!(ex_out.status.success());
    let ej: Value = serde_json::from_slice(&ex_out.stdout).unwrap();
    let entries = ej["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| e["written"] == "~/.codex" && e["source"] == "built-in: harness directory"));
    assert!(
        entries
            .iter()
            .any(|e| e["path"].as_str().unwrap_or("").ends_with("my_custom_codex_home")),
        "expected $CODEX_HOME in built-in exempt list: {ej}"
    );

    // 3. Open a workspace `app`, stop `tcasd` (leaving `workspaces.json` on disk), and verify
    // `apply_patch` targeting `$CODEX_HOME` (even nested inside `app/.codex-local`!) takes the
    // `Local` fast path without starting `tcasd`, while `TCAS_DISABLE=1` bypasses all checks,
    // and `--add-dir` (`added_dirs`) attaches a sibling repo!
    let app = t.repo("app", &[("a.txt", "a\n")]);
    let sibling = t.repo("sibling", &[("sib.txt", "sib\n")]);
    t.ok(None, &["workspace", "open", app.to_str().unwrap()]);
    t.ok(None, &["daemon", "stop"]);
    t.until("tcasd stopped", || !t.home.join("tcasd.sock").exists());

    let nested_ch = app.join(".codex-local");
    std::fs::create_dir_all(&nested_ch).unwrap();
    let s_app = CodexS::at(&t, "fast-2222", &app);
    let ch_patch = format!(
        "*** Begin Patch\n*** Add File: {}/rollout.jsonl\n+{{}}\n*** End Patch",
        nested_ch.display()
    );
    let ch_out = s_app.hook_env(
        json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "apply_patch",
            "tool_use_id": "ch1",
            "tool_input": { "command": ch_patch }
        }),
        &[("CODEX_HOME", nested_ch.to_str().unwrap())],
    );
    assert!(ch_out.passthrough(), "custom $CODEX_HOME must skip tcasd via Local fast path");
    assert!(!t.home.join("tcasd.sock").exists(), "must not start tcasd when editing inside $CODEX_HOME");

    // `TCAS_DISABLE=1` bypasses even `.tcas.toml` protection without starting `tcasd`.
    let dis = s_app.hook_env(
        json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "apply_patch",
            "tool_use_id": "dis1",
            "tool_input": { "command": "*** Begin Patch\n*** Add File: .tcas.toml\n+mode = \"auto\"\n*** End Patch" }
        }),
        &[("TCAS_DISABLE", "1")],
    );
    assert!(dis.passthrough());
    assert!(!t.home.join("tcasd.sock").exists());

    // `--add-dir` (`added_dirs`) on SessionStart attaches `sibling` as a persistent workspace root!
    let add_dir_start = s_app.hook(json!({
        "hook_event_name": "SessionStart",
        "source": "startup",
        "added_dirs": [sibling]
    }));
    assert_eq!(add_dir_start.code, 0);
    let (_, sib_pre) = s_app.pre_patch(&format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-sib\n+sib2\n*** End Patch",
        sibling.join("sib.txt").display()
    ));
    assert!(!sib_pre.denied());
    assert!(
        leases(&t).iter().any(|l| l.0 == s_app.sid() && l.1.ends_with("sib.txt")),
        "sibling --add-dir edit must be leased: {:?}",
        leases(&t)
    );
}

#[test]
fn codex_session_identity_subagents_ancestry_and_githook_fail_closed() {
    let t = T::new();
    let app = t.repo("app", &[("src/a.rs", "pub fn a() {}\n"), ("src/b.rs", "pub fn b() {}\n")]);
    t.ok(None, &["workspace", "open", app.to_str().unwrap()]);

    let parent = CodexS::at(&t, "01a230ea-parent-1111", &app);
    parent.start("startup");

    // 1. Root shell identity (`CODEX_SESSION_ID == CODEX_THREAD_ID == parent_sid`).
    let who_root = parent.tcas(&["--json", "whoami"]).json();
    assert_eq!(who_root["user"], false);
    assert_eq!(who_root["caller"], parent.sid());

    // 2. Subagent shell identity: `CODEX_SESSION_ID == parent_sid`, `CODEX_THREAD_ID == sub_agent_id`.
    // `session_from_env()` MUST prefer `CODEX_SESSION_ID` so subagent commands belong to parent!
    let sub_agent_id = "01a230eb-subagent-9999";
    let who_sub = parent
        .tcas_with_ids(&parent.id, sub_agent_id, &["--json", "whoami"])
        .json();
    assert_eq!(who_sub["caller"], parent.sid(), "subagent must resolve to parent session");

    // Parent acquires directory lease `src/`; subagent `apply_patch` with `agent_id` shares it!
    assert_eq!(
        parent
            .tcas(&["lease", "acquire", "src/", "--brief", "Refactor src module"])
            .code,
        0
    );
    let sub_patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-pub fn a() {}\n+pub fn a() { let _ = 1; }\n*** End Patch";
    let sub_pre = parent.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "apply_patch",
        "tool_use_id": "sub_call_1",
        "agent_id": sub_agent_id,
        "agent_type": "worker",
        "tool_input": { "command": sub_patch }
    }));
    assert!(!sub_pre.denied(), "subagent must share parent's src/ lease: {}", sub_pre.reason());
    std::fs::write(app.join("src/a.rs"), "pub fn a() { let _ = 1; }\n").unwrap();

    // `SubagentStop` closes subagent open calls without turning the parent session `idle`.
    let sub_stop = parent.hook(json!({
        "hook_event_name": "SubagentStop",
        "agent_id": sub_agent_id,
        "agent_type": "worker",
        "stop_hook_active": false
    }));
    assert_eq!(sub_stop.code, 0);
    let sessions_json = t.ok(None, &["--json", "session", "list"]).json();
    let p_row = sessions_json
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == parent.sid())
        .unwrap();
    assert_eq!(p_row["state"], "active", "SubagentStop must not mark parent idle");

    // Subagent shell can run `tcas commit` on the parent's dirty file lease!
    let sub_cm = parent.tcas_with_ids(&parent.id, sub_agent_id, &["commit", "-m", "feat: subagent change"]);
    assert_eq!(sub_cm.code, 0, "{}\n{}", sub_cm.out, sub_cm.err);

    // 3. Process ancestry fallback when BOTH `CODEX_SESSION_ID` and `CODEX_THREAD_ID` are stripped!
    let stripped = parent.runner.run_job(&JobSpec {
        cwd: &app,
        prog: TCAS,
        args: &["--json", "whoami"],
        env_set: &[("TCAS_HOME", t.home.to_str().unwrap())],
        env_unset: &[
            "TCAS_SESSION",
            "CLAUDE_CODE_SESSION_ID",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_AGENT",
            "CODEX_SESSION_ID",
            "CODEX_THREAD_ID",
        ],
        stdin_bytes: b"",
    });
    assert_eq!(stripped.code, 0);
    assert_eq!(stripped.json()["caller"], parent.sid());

    // 4. `tcas git-hook pre-commit` fails closed when `tcasd` is unreachable and Codex session env is present,
    // while warning and letting the user proceed when outside any session.
    std::fs::write(app.join("src/b.rs"), "pub fn b() { let _ = 2; }\n").unwrap();
    git(&app, &["add", "src/b.rs"]);

    t.ok(None, &["daemon", "stop"]);
    // Block socket creation so `tcas git-hook` cannot auto-start `tcasd`.
    let dead_home = t.root.join("dead-githook-home");
    std::fs::create_dir_all(&dead_home).unwrap();
    std::fs::copy(t.home.join("workspaces.json"), dead_home.join("workspaces.json")).unwrap();
    std::fs::create_dir_all(dead_home.join("tcasd.sock")).unwrap();

    for (env_k, env_v) in [
        ("CODEX_SESSION_ID", "01a230ea-parent-1111"),
        ("CODEX_THREAD_ID", "01a230eb-subagent-9999"),
        ("CODEX_SANDBOX", "seatbelt"),
    ] {
        let gh = Command::new(TCAS)
            .args(["git-hook", "pre-commit"])
            .current_dir(&app)
            .env("TCAS_HOME", &dead_home)
            .env(env_k, env_v)
            .env_remove("TCAS_SESSION")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("ANTIGRAVITY_AGENT")
            .output()
            .unwrap();
        assert_eq!(
            gh.status.code(),
            Some(1),
            "git-hook pre-commit must fail closed for {env_k}: {}",
            String::from_utf8_lossy(&gh.stderr)
        );
    }

    let gh_user = Command::new(TCAS)
        .args(["git-hook", "pre-commit"])
        .current_dir(&app)
        .env("TCAS_HOME", &dead_home)
        .env_remove("TCAS_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CODEX_SANDBOX")
        .env_remove("CODEX_CI")
        .output()
        .unwrap();
    assert_eq!(gh_user.status.code(), Some(0), "user git-hook must fail open with warning");
}
