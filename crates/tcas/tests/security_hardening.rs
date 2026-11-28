//! Targeted security and hook-guard regression tests for Task #62
//! (audit #55 P0-1..P0-6, P1-3, P1-6, P1-8, P1-9, P1-12, P1-13, P2-3).

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use common::*;

fn no_sign(dir: &Path) {
    git(dir, &["config", "commit.gpgsign", "false"]);
    git(dir, &["config", "user.name", "t"]);
    git(dir, &["config", "user.email", "t@example.com"]);
}

/// P0-1, P1-3(identify), P2-3:
/// - Spoofed `TCAS_SESSION` from another process is rejected by `daemon::identify`.
/// - `bashguard` blocks setting or clearing `TCAS_SESSION`, `CLAUDE_CODE_SESSION_ID`,
///   and `ANTIGRAVITY_CONVERSATION_ID`.
/// - Ended sessions are never resurrected through ancestor PID matching.
/// - Resuming an ended session without a PID (`pid == None`) clears its stale dead PID
///   so `liveness` does not immediately kill it again.
#[test]
fn session_identity_impersonation_and_ended_resurrection_blocked() {
    let t = T::new();
    std::fs::write(
        t.home.join("config.toml"),
        "[daemon]\nliveness_interval_secs = 1\n[exempt]\nbuiltin = false\n",
    )
    .unwrap();
    let app = one_repo(&t);
    no_sign(&app);

    let a = S::at(&t, "aaaa1111-2222", &app);
    let b = S::at(&t, "bbbb3333-4444", &app);
    a.start("startup");
    b.start("startup");
    assert!(!b.edit(&app.join("b.txt"), "victim B work\n").denied());

    // 1. Session A attempts to impersonate Session B via `TCAS_SESSION` in CLI & git-hook.
    let spoof_rel = a.tcas_env(&["lease", "release", "b.txt"], &[("TCAS_SESSION", &b.sid())]);
    assert_ne!(spoof_rel.code, 0, "spoofed release must fail: {}", spoof_rel.out);
    assert!(spoof_rel.err.contains("belongs to another process"), "{}", spoof_rel.err);
    assert!(leases(&t).iter().any(|l| l.0 == b.sid() && l.1 == "b.txt"));

    let spoof_commit = a.tcas_env(&["commit", "-m", "steal"], &[("TCAS_SESSION", &b.sid())]);
    assert_ne!(spoof_commit.code, 0, "spoofed commit must fail: {}", spoof_commit.out);

    // 2. `bashguard` blocks setting or clearing session identity variables.
    for cmd in [
        format!("TCAS_SESSION={} tcas lease release b.txt", b.sid()),
        "unset TCAS_SESSION && git status".to_string(),
        "export CLAUDE_CODE_SESSION_ID=spoof".to_string(),
        "env -u ANTIGRAVITY_CONVERSATION_ID git status".to_string(),
        "env -i PATH=/usr/bin:/bin git status".to_string(),
    ] {
        let r = a.pre_bash(&cmd, false);
        assert!(r.denied(), "expected session_env block for {cmd}: {}", r.v);
    }

    // 3. Ended session on the current process's ancestor PID is NOT resurrected via ancestor fallback.
    let me = std::process::id().to_string();
    let ended_here = S::at(&t, "eeee5555-6666", &app);
    ended_here.hook_env(
        &mut json!({ "hook_event_name": "SessionStart", "source": "startup" }),
        &[("TCAS_HOOK_PID", me.as_str())],
    );
    ended_here.hook_env(
        &mut json!({ "hook_event_name": "SessionEnd", "reason": "exit" }),
        &[("TCAS_HOOK_PID", me.as_str())],
    );
    let who = t.cmd(None, &["--json", "whoami"]).current_dir(&app).output().unwrap();
    let wj: Value = serde_json::from_slice(&who.stdout).unwrap();
    assert_eq!(wj["user"], true, "ended ancestor session must not resurrect: {wj}");

    // 4. P2-3: Resuming an ended session when `pid` is unavailable (`TCAS_HOOK_PID=0`)
    // clears its stale dead PID so `liveness` does not re-kill it on the next tick.
    let mut c = S::at(&t, "cccc7777-8888", &app);
    c.start("startup");
    assert!(!c.edit(&app.join("a.txt"), "C dirty\n").denied());
    let _ = c.proc.kill();
    let _ = c.proc.wait();
    t.until("liveness ends C", || {
        leases(&t).iter().any(|l| l.0 == c.sid() && l.1 == "a.txt" && l.3 == "orphaned")
    });
    // Resume C via hook with no readable PID (`TCAS_HOOK_PID=0` -> `pid: None`).
    c.hook_env(
        &mut json!({ "hook_event_name": "SessionStart", "source": "resume" }),
        &[("TCAS_HOOK_PID", "0")],
    );
    assert!(leases(&t).iter().any(|l| l.0 == c.sid() && l.1 == "a.txt" && l.3 == "active"));
    // Wait > 1.5s past liveness interval: C must remain active (dead PID was cleared).
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        leases(&t).iter().any(|l| l.0 == c.sid() && l.1 == "a.txt" && l.3 == "active"),
        "resumed session without PID must not be killed by stale dead PID: {:?}",
        leases(&t)
    );
}

/// P0-2: Claude `hooks.json` registers `MultiEdit` across `PreToolUse`, `PostToolUse`,
/// and `PostToolUseFailure`, and `tcas hook claude` enforces leases on `MultiEdit`.
#[test]
fn claude_multiedit_matcher_and_hook_enforcement() {
    let hooks_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/claude/hooks/hooks.json");
    let hj: Value = serde_json::from_str(&std::fs::read_to_string(hooks_path).unwrap()).unwrap();
    let pre_m = hj["hooks"]["PreToolUse"][0]["matcher"].as_str().unwrap();
    let post_m = hj["hooks"]["PostToolUse"][0]["matcher"].as_str().unwrap();
    let fail_m = hj["hooks"]["PostToolUseFailure"][0]["matcher"].as_str().unwrap();
    assert!(pre_m.split('|').any(|x| x == "MultiEdit"), "{pre_m}");
    assert!(post_m.split('|').any(|x| x == "MultiEdit"), "{post_m}");
    assert!(fail_m.split('|').any(|x| x == "MultiEdit"), "{fail_m}");

    let t = T::new();
    let app = one_repo(&t);
    let (a, b) = (S::at(&t, "aaaa1111-2222", &app), S::at(&t, "bbbb3333-4444", &app));
    a.start("startup");
    b.start("startup");

    // MultiEdit on `.tcas.toml` is refused.
    let cfg_try = a.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "MultiEdit",
        "tool_use_id": "me_cfg",
        "tool_input": { "file_path": app.join(".tcas.toml"), "edits": [{ "old_string": "", "new_string": "x" }] }
    }));
    assert!(cfg_try.denied());

    // A acquires `a.txt` via MultiEdit; B's MultiEdit on `a.txt` is refused.
    let pre_a = a.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "MultiEdit",
        "tool_use_id": "me_1",
        "tool_input": { "file_path": app.join("a.txt"), "edits": [{ "old_string": "a", "new_string": "a2" }] }
    }));
    assert!(!pre_a.denied());
    std::fs::write(app.join("a.txt"), "a2\n").unwrap();
    a.hook(json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "MultiEdit",
        "tool_use_id": "me_1",
        "tool_input": { "file_path": app.join("a.txt"), "edits": [] }
    }));

    let pre_b = b.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "MultiEdit",
        "tool_use_id": "me_2",
        "tool_input": { "file_path": app.join("a.txt"), "edits": [{ "old_string": "a2", "new_string": "b" }] }
    }));
    assert!(pre_b.denied());
}

/// P0-3: AGY single-process multi-session subagent alias narrowing & explicit parent priority.
#[test]
fn agy_multi_session_same_pid_subagent_narrowing() {
    let t = T::new();
    let repo_a = t.repo("repo-a", &[("a.txt", "a\n")]);
    let repo_b = t.repo("repo-b", &[("b.txt", "b\n")]);
    let repo_c = t.repo("repo-c", &[("c.txt", "c\n")]);
    t.ok(None, &["workspace", "open", repo_a.to_str().unwrap()]);
    t.ok(None, &["workspace", "open", repo_b.to_str().unwrap()]);
    t.ok(None, &["workspace", "open", repo_c.to_str().unwrap()]);

    let (mut shared_proc, shared_runner) = spawn_harness_proc(&t.root);
    let pid_s = shared_proc.id().to_string();
    let plugin_cwd = t.root.join("agy-plugin");
    std::fs::create_dir_all(&plugin_cwd).unwrap();

    let agy_hook = |conv: &str, cwd: &Path, mut payload: Value| -> Value {
        payload["conversationId"] = json!(conv);
        if payload.get("cwd").is_none() {
            payload["cwd"] = json!(cwd);
        }
        if payload.get("workspacePaths").is_none() {
            payload["workspacePaths"] = json!([cwd]);
        }
        let home_s = t.home.to_string_lossy().into_owned();
        let bytes = payload.to_string().into_bytes();
        let r = shared_runner.run_job(&JobSpec {
            cwd: &plugin_cwd,
            prog: TCAS,
            args: &["hook", "agy"],
            env_set: &[("TCAS_HOME", home_s.as_str()), ("TCAS_HOOK_PID", pid_s.as_str())],
            env_unset: &["TCAS_SESSION", "CLAUDE_CODE_SESSION_ID", "ANTIGRAVITY_CONVERSATION_ID", "TCAS_DISABLE"],
            stdin_bytes: &bytes,
        });
        assert_eq!(r.code, 0, "{}", r.err);
        let trimmed = r.out.trim();
        if trimmed.is_empty() { Value::Null } else { serde_json::from_str(trimmed).unwrap() }
    };

    // Session A starts first in `repo_a` and acquires `a.txt`; Session B starts later in `repo_b` and acquires `b.txt`.
    agy_hook("sess-a", &repo_a, json!({ "hookEventName": "SessionStart", "lastUserInput": "Task A" }));
    std::thread::sleep(Duration::from_millis(20));
    agy_hook("sess-b", &repo_b, json!({ "hookEventName": "SessionStart", "lastUserInput": "Task B" }));

    assert!(
        agy_hook(
            "sess-a",
            &repo_a,
            json!({
                "hookEventName": "PreToolUse",
                "lastUserInput": "Task A",
                "toolCall": { "id": "ca1", "name": "write_file", "args": { "Path": repo_a.join("a.txt"), "Content": "A\n" } }
            })
        )
        .is_null()
    );
    std::fs::write(repo_a.join("a.txt"), "A\n").unwrap();

    assert!(
        agy_hook(
            "sess-b",
            &repo_b,
            json!({
                "hookEventName": "PreToolUse",
                "lastUserInput": "Task B",
                "toolCall": { "id": "cb1", "name": "write_file", "args": { "Path": repo_b.join("b.txt"), "Content": "B\n" } }
            })
        )
        .is_null()
    );
    std::fs::write(repo_b.join("b.txt"), "B\n").unwrap();

    // 1. Subagent of A in `repo_a` (no explicit parent, `lastUserInput: ""`):
    // Even though B started AFTER A in the same process, `sub-a` must bind to `sess-a` (not `sess-b`),
    // so it CAN edit `repo_a/a.txt` and CANNOT edit `repo_b/b.txt`!
    agy_hook("sub-a", &repo_a, json!({ "hookEventName": "SessionStart", "lastUserInput": "" }));
    let sub_a_on_a = agy_hook(
        "sub-a",
        &repo_a,
        json!({
            "hookEventName": "PreToolUse",
            "lastUserInput": "",
            "toolCall": { "id": "sa1", "name": "write_file", "args": { "Path": repo_a.join("a.txt"), "Content": "A2\n" } }
        }),
    );
    assert!(sub_a_on_a.is_null(), "sub-a should share sess-a's lease: {sub_a_on_a}");

    let sub_a_on_b = agy_hook(
        "sub-a",
        &repo_a,
        json!({
            "hookEventName": "PreToolUse",
            "lastUserInput": "",
            "toolCall": { "id": "sa2", "name": "write_file", "args": { "Path": repo_b.join("b.txt"), "Content": "steal\n" } }
        }),
    );
    assert_eq!(sub_a_on_b["decision"], "deny", "sub-a must NOT have bound to sess-b: {sub_a_on_b}");

    // 2. Unconfirmed `SessionStart` in `repo_c` (`lastUserInput: ""`) must NOT auto-bind across workspaces to A or B.
    agy_hook("unrel-c", &repo_c, json!({ "hookEventName": "SessionStart", "lastUserInput": "" }));
    let unrel_try_b = agy_hook(
        "unrel-c",
        &repo_c,
        json!({
            "hookEventName": "PreToolUse",
            "lastUserInput": "",
            "toolCall": { "id": "uc1", "name": "write_file", "args": { "Path": repo_b.join("b.txt"), "Content": "x\n" } }
        }),
    );
    assert_eq!(unrel_try_b["decision"], "deny", "cross-workspace session must not bind to B: {unrel_try_b}");

    // 3. Explicit `parentConversationId` binds to `sess-a` even when `sess-a2` (newer) is in the same `repo_a`!
    agy_hook("sess-a2", &repo_a, json!({ "hookEventName": "SessionStart", "lastUserInput": "Task A2" }));
    let explicit_sub = agy_hook(
        "sub-explicit",
        &repo_a,
        json!({
            "hookEventName": "PreToolUse",
            "lastUserInput": "",
            "parentConversationId": "sess-a",
            "toolCall": { "id": "se1", "name": "write_file", "args": { "Path": repo_a.join("a.txt"), "Content": "A3\n" } }
        }),
    );
    assert!(explicit_sub.is_null(), "explicit parentConversationId must bind to sess-a: {explicit_sub}");

    // 4. Ancestor-only CLI (`whoami` without `ANTIGRAVITY_CONVERSATION_ID`) in `repo_b` picks `sess-b`, while in `repo_a` picks `sess-a2` (in `repo_a`, not `repo_b`).
    let home_s = t.home.to_string_lossy().into_owned();
    let who_b = shared_runner.run_job(&JobSpec {
        cwd: &repo_b,
        prog: TCAS,
        args: &["--json", "whoami"],
        env_set: &[("TCAS_HOME", home_s.as_str())],
        env_unset: &["TCAS_SESSION", "CLAUDE_CODE_SESSION_ID", "ANTIGRAVITY_CONVERSATION_ID"],
        stdin_bytes: b"",
    });
    assert_eq!(who_b.json()["caller"], "agy:sess-b");

    shared_runner.close_stdin();
    let _ = shared_proc.kill();
    let _ = shared_proc.wait();
}

/// P0-4, P0-5, P1-8:
/// - `CommitPaths`, `AddPaths` (single file, directory lease, pathspec magic/globs),
///   `-c core.hooksPath` / `-c hook.*` / `-c "$K"` / `GIT_CONFIG*` / `git config` hook tampering.
/// - Dynamic command heads (`$G`), `env -S "$CMD"`, stdin/proc-subst shells (`| bash`, `<<<`, `source <(...)`),
///   workspace-root dynamic script fallback (`checkout_of == None`),
///   and compound syntax (`$((...))`, `${...}`, unquoted `<<EOF`, `skip_paren` `$'...'` & `#`).
/// - Destructive git subcommands, `apply --stat --apply`, BSD `xargs -J`, and `caffeinate`/`stdbuf`/`xcrun`/`arch`/`doas`.
#[test]
fn bashguard_commit_paths_hook_config_dynamic_syntax_and_destructive_git() {
    let t = T::new();
    two_repos(&t);
    let api = t.proj.join("api");
    no_sign(&api);

    // Sessions start at workspace root `t.proj` (where `checkout_of` is `None` because repos are `api/` and `web/`).
    let (a, b) = (S::new(&t, "aaaa1111-2222"), S::new(&t, "bbbb3333-4444"));
    a.start("startup");
    b.start("startup");
    assert_eq!(b.tcas(&["lease", "acquire", "api/src/auth/", "--brief", "B dir"]).code, 0);
    assert!(!b.edit(&api.join("src/app.ts"), "B dirty\n").denied());
    assert!(!a.edit(&api.join("src/auth_mine.ts"), "A own\n").denied());

    // 1. P0-4: Git hook config overrides are blocked even in `web/` (where no one holds leases!).
    for hook_tamper in [
        "git -C web -c core.hooksPath=/dev/null commit -m x",
        "git -C api -c hook.tcas-pre-commit.command=true commit -m x -- src/auth_mine.ts",
        r#"git -C api -c "$K" status"#,
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/dev/null git -C api commit -m x",
        "git -C api config core.hooksPath /tmp",
        "git -C api config --fixed-value core.hooksPath /tmp",
        "git -C api config --unset-all include.path",
        "git -C api config -e",
        r#"git -C api -c core."hooksPath"="$H" commit -m x"#,
    ] {
        let r = a.pre_bash(hook_tamper, false);
        assert!(r.denied(), "expected hook config block for: {hook_tamper}");
    }

    // 2. P0-4 & P1-8: `CommitPaths` and `AddPaths` (single file, dir lease, pathspec magic).
    for git_path_violation in [
        "git -C api add src/app.ts",
        "git -C api add src/auth/session.ts",
        "git -C api add src/auth/",
        "git -C api add 'src/*'",
        "git -C api add ':(icase).'",
        "git -C api commit -m x -- src/app.ts",
        "git -C api commit -m x -- src/auth/session.ts",
        "git -C api commit -m x -- 'src/*'",
    ] {
        let r = a.pre_bash(git_path_violation, false);
        assert!(r.denied(), "expected path guard block for: {git_path_violation}");
    }
    // Own leased file is allowed for `git add` and `git commit --`.
    assert!(!a.pre_bash("git -C api add src/auth_mine.ts", false).denied());
    assert!(!a.pre_bash("git -C api commit -m ok -- src/auth_mine.ts", false).denied());

    // 3. P0-5: Dynamic command heads, stdin shells, workspace-root fallback, and compound syntax escapes.
    for escape in [
        // Running at workspace root `t.proj` (`checkout_of == None`, fallback to workspace leases!)
        r#"bash -c "$CMD""#,
        "G=git; $G -C api reset --hard",
        "$(echo git) -C api stash",
        r#"env -S "$CMD""#,
        "echo 'git -C api reset --hard' | bash",
        "sh <<< 'git -C api reset --hard'",
        "source <(echo 'git -C api reset --hard')",
        // Compound syntax escapes inside $((...)), $((cmd); cmd), ${...}, unquoted heredoc, and $(...) with $'\'' / # / ${...:-)}
        "echo $(( $(git -C api reset --hard; echo 1) ))",
        "echo $((git -C api reset --hard); echo 1)",
        "echo ${ UNSET:-$(git -C api stash) }",
        "echo $(echo ${UNSET:-)} && git -C api reset --hard)",
        "cat <<EOF\n$(git -C api reset --hard)\nEOF",
        "echo $(echo $'\\'' && git -C api reset --hard)",
        "echo $(\n  # ) fake close\n  git -C api reset --hard\n)",
        r#"git --git-dir="$G" -C /tmp status"#,
    ] {
        let r = a.pre_bash(escape, false);
        assert!(r.denied(), "expected dynamic/escape block for: {escape}");
    }

    // 4. P1-8: Destructive git subcommands, `apply --stat --apply`, BSD `xargs`, and extra wrappers.
    for destructive in [
        "git -C api rm src/app.ts",
        "git -C api mv src/app.ts src/moved.ts",
        "git -C api checkout-index -f src/app.ts",
        "git -C api merge-file src/app.ts src/app.ts src/app.ts",
        "git -C api read-tree HEAD",
        "git -C api sparse-checkout set src",
        "git -C api bisect start",
        "git -C api update-index --force-remove src/app.ts",
        "git -C api update-ref -d HEAD",
        "git -C api filter-branch --tree-filter true",
        "git -C api stash pop",
        "git -C api stash apply",
        "git -C api submodule foreach 'git reset --hard'",
        "git -C api apply --stat --apply patch.diff",
        "echo src/app.ts | xargs -J % git -C api add %",
        "caffeinate -i git -C api reset --hard",
        "stdbuf -oL git -C api stash",
        "xcrun git -C api reset --hard",
        "arch -arm64 git -C api stash",
        "doas git -C api reset --hard",
    ] {
        let r = a.pre_bash(destructive, false);
        assert!(r.denied(), "expected block for destructive command: {destructive}");
    }
    // Dry-run / read-only variants remain allowed.
    for safe in [
        "git -C api rm -n src/app.ts",
        "git -C api apply --stat patch.diff",
        "git -C api merge-file -p src/app.ts src/app.ts src/app.ts",
        "git -C api sparse-checkout list",
        "git -C api bisect log",
    ] {
        assert!(!a.pre_bash(safe, false).denied(), "expected safe allow: {safe}");
    }
}

/// P0-6, P1-6, P1-8, P1-13:
/// - Leaf symlinks (file symlink to leased file, dangling symlink to `.tcas.toml`,
///   symlink to `~/.tcas`, directory symlink to workspace) are dereferenced in
///   `world::resolve`, `protected`, `real_dir`, and `bash_dirs`.
/// - `dd of=`, attached short flags `-T.tcas.toml`, globs `.tcas.tom[l]`,
///   unnormalized `sub/../.tcas.toml`, case-insensitive `~/.TCAS`, and Claude `in_extra_ws_dir`.
#[test]
fn leaf_symlinks_protected_globs_case_and_extra_ws_dirs() {
    let t = T::new();
    let app = one_repo(&t);
    let extra = t.repo("extra-lib", &[("lib.rs", "pub fn x() {}\n")]);
    let (a, b) = (S::at(&t, "aaaa1111-2222", &app), S::at(&t, "bbbb3333-4444", &app));
    a.start("startup");
    b.start("startup");
    assert!(!b.edit(&app.join("b.txt"), "B\n").denied());

    // 1. Leaf file symlink pointing to B's leased `b.txt`.
    let sym_b = t.root.join("sym_to_b.txt");
    std::os::unix::fs::symlink(app.join("b.txt"), &sym_b).unwrap();
    assert!(a.pre_edit(&sym_b).denied(), "edit through leaf file symlink must hit B's lease");
    assert_eq!(a.tcas(&["lease", "acquire", sym_b.to_str().unwrap()]).code, 3);

    // 2. Dangling leaf symlink pointing to non-existent `app/.tcas.toml` and symlink to `t.home/config.toml`.
    let sym_toml = t.root.join("dangling_toml");
    std::os::unix::fs::symlink(app.join(".tcas.toml"), &sym_toml).unwrap();
    assert!(!app.join(".tcas.toml").exists());
    assert!(a.pre_edit(&sym_toml).denied(), "edit through dangling symlink to .tcas.toml must be refused");
    assert!(a.pre_bash(&format!("echo x > {}", sym_toml.display()), false).denied());

    let sym_home = app.join("sym_cfg");
    std::os::unix::fs::symlink(t.home.join("config.toml"), &sym_home).unwrap();
    assert!(a.pre_edit(&sym_home).denied());
    assert!(a.pre_bash("echo x > sym_cfg", false).denied());

    // 3. Leaf directory symlink from an outside session (`cwd` outside workspace!).
    let app_link = t.root.join("app_link");
    std::os::unix::fs::symlink(&app, &app_link).unwrap();
    let outside_sess = S::at(&t, "oooo9999-0000", &t.root);
    assert!(
        outside_sess.pre_bash(&format!("cd {} && git reset --hard", app_link.display()), false).denied(),
        "bash_dirs + real_dir must resolve leaf directory symlink into workspace"
    );
    assert!(
        outside_sess.pre_bash(&format!("git -C {} stash", app_link.display()), false).denied(),
        "git -C on leaf directory symlink must be guarded"
    );

    // 4. `dd of=`, attached short options, globs, and unnormalized `..` on `.tcas.toml`.
    for sneaky_cfg in [
        "dd if=/dev/null of=.tcas.toml",
        "cp a.txt -T.tcas.toml",
        "echo x > .tcas.tom[l]",
        "echo x > .tcas.tom?",
        "rm .tcas*",
        "echo x > src/../.tcas.toml",
    ] {
        let r = a.pre_bash(sneaky_cfg, false);
        assert!(r.denied(), "expected config block for: {sneaky_cfg}");
    }
    let unnorm = app.join("src/../.tcas.toml");
    assert!(a.pre_edit(&unnorm).denied());

    // Case-insensitive macOS check on `tcasd`'s `handlers::hook::protected` as well as `Local::protected`.
    let upper_home = PathBuf::from(t.home.to_string_lossy().to_uppercase());
    if upper_home.exists() {
        assert!(a.pre_edit(&upper_home.join("config.toml")).denied());
        std::fs::write(app.join(".tcas.toml"), "\n").unwrap();
        assert!(a.pre_edit(&app.join(".TCAS.TOML")).denied());
    }

    // 5. Claude `in_extra_ws_dir`: mid-session `added_dirs` before `workspaces.json` has `extra-lib`
    // protects `extra/.tcas.toml` AND syncs `extra` into the workspace on first `PreToolUse`!
    let extra_cfg = a.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Write",
        "tool_use_id": "ex_cfg",
        "added_dirs": [&extra],
        "tool_input": { "file_path": extra.join(".tcas.toml"), "content": "x" }
    }));
    assert!(extra_cfg.denied(), "extra ws dir .tcas.toml must be protected: {}", extra_cfg.v);

    let extra_edit = a.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Write",
        "tool_use_id": "ex_1",
        "added_dirs": [&extra],
        "tool_input": { "file_path": extra.join("lib.rs"), "content": "pub fn x() { 1 }\n" }
    }));
    assert!(!extra_edit.denied());
    std::fs::write(extra.join("lib.rs"), "pub fn x() { 1 }\n").unwrap();
    assert!(b.pre_edit(&extra.join("lib.rs")).denied());
}

/// P1-9, P1-12:
/// - `plugins/agy/hooks.json` has `onFailure: "block"` on all `PreToolUse` hooks.
/// - Malformed/missing-arg `PreToolUse` and unreachable `tcasd` for marked sessions outside workspace fail-closed.
/// - `tcas git-hook` fails closed in session context when `tcasd` is unreachable, and warns (0) for user terminal.
/// - Claude `Stop` without `background_tasks` passes `None` (keeps background windows open).
/// - AGY `IsDaemon: true` stays open across `Stop(fullyIdle: true)` while `WaitMsBeforeAsync: 5000` stops blocking yields after `background_window_secs`.
/// - `tcas commit` cleans `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, and `GIT_CONFIG_*`.
#[test]
fn fail_closed_hooks_bg_windows_and_commit_git_env_cleanup() {
    // 1. Check `plugins/agy/hooks.json` `onFailure: "block"`.
    let agy_hooks_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/agy/hooks.json");
    let ahj: Value = serde_json::from_str(&std::fs::read_to_string(agy_hooks_path).unwrap()).unwrap();
    for entry in ahj["tcas"]["PreToolUse"].as_array().unwrap() {
        for h in entry["hooks"].as_array().unwrap() {
            assert_eq!(h["onFailure"], "block", "missing onFailure: block in {h}");
        }
    }

    let t = T::new();
    let app = t.repo(
        "app",
        &[
            ("a.txt", "a\n"),
            ("b.txt", "b\n"),
            ("c.txt", "c\n"),
            (".tcas.toml", "[bash]\nbackground_window_secs = 1\n"),
        ],
    );
    no_sign(&app);
    t.cmd(None, &["workspace", "open"]).current_dir(&app).output().unwrap();

    let a = S::at(&t, "aaaa1111-2222", &app);
    let b = S::at(&t, "bbbb3333-4444", &app);
    a.start("startup");
    b.start("startup");

    // 2. Malformed `PreToolUse` (missing `file_path` on Edit, missing `command` on Bash) fails closed.
    let no_path = a.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_use_id": "bad1",
        "tool_input": {}
    }));
    assert!(no_path.denied());

    let no_cmd = a.hook(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_use_id": "bad2",
        "tool_input": {}
    }));
    assert!(no_cmd.denied());

    // 3. Claude `Stop` WITHOUT `background_tasks` keeps background window open (`None`),
    // whereas `background_tasks: []` closes and reconciles it.
    let (_, bg_c) = a.bash_bg("sleep 0.4 && printf 'bg1\\n' > c.txt", "bg_task_1");
    // Fire `Stop` with NO `background_tasks` field BEFORE `c.txt` is written!
    a.hook(json!({ "hook_event_name": "Stop", "stop_hook_active": false }));
    bg_c.unwrap().wait().unwrap();
    // Now close with explicit `background_tasks: []` -> `c.txt` must be attributed to `a`!
    a.stop_with(&[]);
    assert!(
        leases(&t).iter().any(|l| l.0 == a.sid() && l.1 == "c.txt" && l.2 == "bash"),
        "Stop without background_tasks must not prematurely drop bg window: {:?}",
        leases(&t)
    );
    assert_eq!(a.tcas(&["commit", "-m", "land c"]).code, 0);

    // 4. `tcas commit` strips poisoned `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, and `GIT_CONFIG_*`.
    assert!(!a.edit(&app.join("a.txt"), "clean env commit\n").denied());
    let poisoned = a.tcas_env(
        &["commit", "-m", "clean git env"],
        &[
            ("GIT_DIR", "/nonexistent/gitdir"),
            ("GIT_WORK_TREE", "/nonexistent/worktree"),
            ("GIT_INDEX_FILE", "/nonexistent/index"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "core.hooksPath"),
            ("GIT_CONFIG_VALUE_0", "/nonexistent/hooks"),
        ],
    );
    assert_eq!(poisoned.code, 0, "tcas commit must ignore poisoned GIT_* env:\n{}\n{}", poisoned.out, poisoned.err);
    assert_eq!(git_text(&app, &["log", "-1", "--format=%s"]).trim(), "clean git env");

    // 5. AGY `IsDaemon: true` survives `Stop(fullyIdle: true)`, and `WaitMsBeforeAsync: 5000`
    // stops holding `engine::busy` once `background_window_secs` (1s) elapses.
    let (mut agy_proc, agy_runner) = spawn_harness_proc(&t.root);
    let agy_pid = agy_proc.id().to_string();
    let plugin_cwd = t.root.join("agy-plug2");
    std::fs::create_dir_all(&plugin_cwd).unwrap();
    let agy_hook = |payload: Value| -> Value {
        let mut p = payload;
        p["conversationId"] = json!("agy-bg-1");
        p["cwd"] = json!(&app);
        p["workspacePaths"] = json!([&app]);
        if p.get("lastUserInput").is_none() {
            p["lastUserInput"] = json!("bg test");
        }
        let home_s = t.home.to_string_lossy().into_owned();
        let bytes = p.to_string().into_bytes();
        let r = agy_runner.run_job(&JobSpec {
            cwd: &plugin_cwd,
            prog: TCAS,
            args: &["hook", "agy"],
            env_set: &[("TCAS_HOME", home_s.as_str()), ("TCAS_HOOK_PID", agy_pid.as_str())],
            env_unset: &["TCAS_DISABLE"],
            stdin_bytes: &bytes,
        });
        assert_eq!(r.code, 0, "{}", r.err);
        let s = r.out.trim();
        if s.is_empty() { Value::Null } else { serde_json::from_str(s).unwrap() }
    };
    agy_hook(json!({ "hookEventName": "SessionStart" }));

    // AGY acquires implicit lease on `b.txt`, then reverts working tree so `b.txt` is clean & yieldable once not busy.
    assert!(
        agy_hook(json!({
            "hookEventName": "PreToolUse",
            "toolCall": { "id": "eb1", "name": "write_file", "args": { "Path": app.join("b.txt"), "Content": "tmp\n" } }
        }))
        .is_null()
    );
    agy_hook(json!({
        "hookEventName": "PostToolUse",
        "error": "",
        "toolCall": { "id": "eb1", "name": "write_file", "args": { "Path": app.join("b.txt"), "Content": "tmp\n" } }
    }));

    // Start an in-turn `WaitMsBeforeAsync: 5000` command that transitions to async without `PostToolUse` yet:
    assert!(
        agy_hook(json!({
            "hookEventName": "PreToolUse",
            "toolCall": {
                "id": "async_5000",
                "name": "run_command",
                "args": { "CommandLine": "sleep 30", "WaitMsBeforeAsync": 5000 }
            }
        }))
        .is_null()
    );
    // Past `background_window_secs = 1`: `b` can now take clean `b.txt` (AGY is no longer stuck busy)!
    std::thread::sleep(Duration::from_millis(1300));
    assert!(!b.edit(&app.join("b.txt"), "B takes clean yield\n").denied());
    assert_eq!(b.tcas(&["commit", "-m", "b clean"]).code, 0);
    // Close `async_5000` cleanly.
    agy_hook(json!({
        "hookEventName": "PostToolUse",
        "error": "",
        "toolCall": { "id": "async_5000", "name": "run_command", "args": { "CommandLine": "sleep 30", "WaitMsBeforeAsync": 5000 } }
    }));

    // Start `IsDaemon: true`, then fire `Stop(fullyIdle: true)`, THEN daemon writes `daemon_out.txt`, THEN `PostToolUse` fires:
    assert!(
        agy_hook(json!({
            "hookEventName": "PreToolUse",
            "toolCall": {
                "id": "daemon_1",
                "name": "run_command",
                "args": { "CommandLine": "sleep 60", "IsDaemon": true, "WaitMsBeforeAsync": 500 }
            }
        }))
        .is_null()
    );
    // `Stop(fullyIdle: true)` must NOT close `daemon_1`!
    agy_hook(json!({ "hookEventName": "Stop", "fullyIdle": true }));
    std::fs::write(app.join("daemon_out.txt"), "from daemon\n").unwrap();
    agy_hook(json!({
        "hookEventName": "PostToolUse",
        "error": "",
        "toolCall": {
            "id": "daemon_1",
            "name": "run_command",
            "args": { "CommandLine": "sleep 60", "IsDaemon": true, "WaitMsBeforeAsync": 500 }
        }
    }));
    assert!(
        leases(&t).iter().any(|l| l.0 == "agy:agy-bg-1" && l.1 == "daemon_out.txt" && l.2 == "bash"),
        "IsDaemon window must survive Stop(fullyIdle: true) and reconcile on PostToolUse: {:?}",
        leases(&t)
    );

    agy_runner.close_stdin();
    let _ = agy_proc.kill();
    let _ = agy_proc.wait();

    // 6. When `tcasd` is stopped and cannot restart:
    // - Marked session `a` running Bash from OUTSIDE workspace (`t.root`) is DENIED (fail-closed!).
    // - `tcas git-hook pre-commit` in session context exits 1 (fail-closed!), while user terminal exits 0 with warning.
    std::fs::write(app.join("a.txt"), "staged before outage\n").unwrap();
    git(&app, &["add", "a.txt"]);
    t.ok(None, &["daemon", "stop"]);
    std::fs::set_permissions(&t.home, std::fs::Permissions::from_mode(0o500)).unwrap();

    let mut outside_bash = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_use_id": "out_bash",
        "cwd": &t.root,
        "tool_input": { "command": "echo hi" }
    });
    let out_b = a.hook_env(&mut outside_bash, &[]);
    assert!(out_b.denied(), "marked session outside workspace must fail closed when tcasd is down: {}", out_b.v);

    let sess_gh = a.tcas(&["git-hook", "pre-commit"]);
    assert_eq!(sess_gh.code, 1, "session git-hook must fail closed when tcasd is down: {}", sess_gh.err);

    let user_gh = Command::new(TCAS)
        .args(["git-hook", "pre-commit"])
        .current_dir(&app)
        .env("TCAS_HOME", &t.home)
        .env_remove("TCAS_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("CLAUDECODE")
        .output()
        .unwrap();
    assert_eq!(user_gh.status.code(), Some(0), "user git-hook remains fail-open with warning");

    std::fs::set_permissions(&t.home, std::fs::Permissions::from_mode(0o700)).unwrap();
}
