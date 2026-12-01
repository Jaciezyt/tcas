//! Integration tests for `tcas plugin uninstall`, `scripts/package-release.sh`,
//! `scripts/install.sh`, and `scripts/uninstall.sh`.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::*;
use serde_json::{Value, json};

const TCASD: &str = env!("CARGO_BIN_EXE_tcasd");

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn setup_fake_home(t: &T) -> PathBuf {
    let h = t.root.join("userhome");
    std::fs::create_dir_all(&h).unwrap();
    h
}

fn write_exec(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn plugin_uninstall_refused_for_sessions_and_ancestor_chain() {
    let t = T::new();
    let uhome = setup_fake_home(&t);

    // 1. Explicit TCAS_SESSION env -> exit code 6 without starting tcasd.
    for target in ["claude", "agy", "codex", "all"] {
        let r = t
            .cmd(Some("claude:aaaa1111"), &["plugin", "uninstall", target])
            .env("HOME", &uhome)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(r.status.code(), Some(6), "target={target}: {}", String::from_utf8_lossy(&r.stderr));
        assert!(String::from_utf8_lossy(&r.stderr).contains("only for the user"));
    }
    assert!(t.pid().is_none(), "plugin uninstall must not start tcasd");

    // 2. JSON mode via ANTIGRAVITY_CONVERSATION_ID and CODEX_SESSION_ID -> exit code 6 + user_only JSON error.
    for (env_k, env_v, target) in [
        ("ANTIGRAVITY_CONVERSATION_ID", "conv-9999", "all"),
        ("CODEX_SESSION_ID", "codex-sess-1", "codex"),
        ("CODEX_THREAD_ID", "codex-thr-1", "all"),
    ] {
        let rj = t
            .cmd(None, &["--json", "plugin", "uninstall", target])
            .env("HOME", &uhome)
            .env(env_k, env_v)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(rj.status.code(), Some(6), "{env_k}");
        let j: Value = serde_json::from_slice(&rj.stdout).unwrap();
        assert_eq!(j["ok"], false);
        assert_eq!(j["error"]["code"], "user_only");
    }

    // 3. Ancestor-chain detection when session strips env vars while tcasd is running.
    let app = t.repo("app", &[("a.txt", "a\n")]);
    t.ok(None, &["workspace", "open", app.to_str().unwrap()]);
    let s = S::at(&t, "anc-uninstall-1", &app);
    s.start("startup");

    let stripped = s.runner.run_job(&JobSpec {
        cwd: &app,
        prog: TCAS,
        args: &["--json", "plugin", "uninstall", "claude"],
        env_set: &[("TCAS_HOME", t.home.to_str().unwrap()), ("HOME", uhome.to_str().unwrap())],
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
    assert_eq!(stripped.code, 6, "{}\n{}", stripped.out, stripped.err);
    assert_eq!(stripped.json()["error"]["code"], "user_only");

    // 4. Unknown harness -> exit code 1 (bad_request).
    let bad = t
        .cmd(None, &["--json", "plugin", "uninstall", "unknown-harness"])
        .env("HOME", &uhome)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));
    let bj: Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert_eq!(bj["error"]["code"], "bad_request");
}

#[test]
fn plugin_uninstall_with_clis_and_without_clis_fallback() {
    let t = T::new();
    let uhome = setup_fake_home(&t);
    let mockbin = t.root.join("mockbin");
    std::fs::create_dir_all(&mockbin).unwrap();
    let claude_calls = t.root.join("claude_calls.log");
    let agy_calls = t.root.join("agy_calls.log");
    let codex_calls = t.root.join("codex_calls.log");

    write_exec(
        &mockbin.join("claude"),
        &format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\nexit 0\n",
            claude_calls.display()
        ),
    );
    write_exec(
        &mockbin.join("agy"),
        &format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\nexit 0\n",
            agy_calls.display()
        ),
    );
    write_exec(
        &mockbin.join("codex"),
        &format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\nexit 0\n",
            codex_calls.display()
        ),
    );

    // Seed plugin dirs + residual caches + JSON/TOML entries alongside unrelated plugins.
    t.cmd(None, &["plugin", "path", "claude"]).env("HOME", &uhome).output().unwrap();
    t.cmd(None, &["plugin", "path", "agy"]).env("HOME", &uhome).output().unwrap();
    t.cmd(None, &["plugin", "path", "codex"]).env("HOME", &uhome).output().unwrap();
    std::fs::create_dir_all(t.home.join("plugins/.claude-plugin")).unwrap();
    std::fs::write(t.home.join("plugins/.claude-plugin/marketplace.json"), "{}\n").unwrap();
    std::fs::create_dir_all(t.home.join("plugins/codex-marketplace")).unwrap();

    let claude_dir = uhome.join(".claude");
    std::fs::create_dir_all(claude_dir.join("plugins/cache/tcas/0.1.0")).unwrap();
    std::fs::create_dir_all(claude_dir.join("plugins/cache/keepme/1.0.0")).unwrap();
    std::fs::create_dir_all(claude_dir.join("plugins/marketplaces/tcas")).unwrap();
    std::fs::write(
        claude_dir.join("plugins/installed_plugins.json"),
        serde_json::to_string_pretty(&json!({
            "version": 2,
            "plugins": {
                "tcas@tcas": [{ "version": "0.1.0" }],
                "keepme@keep": [{ "version": "1.0.0" }]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        claude_dir.join("plugins/known_marketplaces.json"),
        serde_json::to_string_pretty(&json!({
            "tcas": { "source": "directory" },
            "keep": { "source": "git" }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        claude_dir.join("settings.json"),
        serde_json::to_string_pretty(&json!({
            "permissions": { "allow": ["Read"] },
            "extraKnownMarketplaces": { "tcas": { "source": "directory" }, "keep": { "source": "git" } },
            "enabledPlugins": { "tcas@tcas": true, "keepme@keep": true }
        }))
        .unwrap(),
    )
    .unwrap();

    let gemini_cfg = uhome.join(".gemini/config");
    std::fs::create_dir_all(gemini_cfg.join("plugins/tcas")).unwrap();
    std::fs::write(gemini_cfg.join("plugins/tcas/plugin.json"), r#"{"name":"tcas","version":"0.1.0"}"#).unwrap();
    std::fs::create_dir_all(gemini_cfg.join("plugins/other-plugin")).unwrap();
    std::fs::write(
        gemini_cfg.join("config.json"),
        serde_json::to_string_pretty(&json!({
            "editor": "vim",
            "plugins": {
                "tcas": { "enabled": true },
                "other-plugin": { "enabled": true }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let codex_dir = uhome.join(".codex");
    std::fs::create_dir_all(codex_dir.join("plugins/cache/tcas/tcas/0.1.0/.codex-plugin")).unwrap();
    std::fs::write(
        codex_dir.join("plugins/cache/tcas/tcas/0.1.0/.codex-plugin/plugin.json"),
        r#"{"name":"tcas","version":"0.1.0"}"#,
    )
    .unwrap();
    std::fs::create_dir_all(codex_dir.join("plugins/cache/keep-codex/1.0.0")).unwrap();
    std::fs::write(
        codex_dir.join("config.toml"),
        "model = \"gpt-6.1-sol\"\n\n[marketplaces.tcas]\nsource_type = \"local\"\nsource = \"/tmp/tcas\"\n\n[marketplaces.keep]\nsource_type = \"local\"\nsource = \"/tmp/keep\"\n\n[plugins.\"tcas@tcas\"]\nenabled = true\n\n[plugins.\"keep@keep\"]\nenabled = true\n\n[hooks.state.\"tcas@tcas:hooks/hooks.json:pre_tool_use:0:0\"]\nenabled = true\ntrusted_hash = \"sha256:a\"\ntrusted_content_hash = \"sha256:b\"\n\n[hooks.state.\"keep@keep:hooks/hooks.json:stop:0:0\"]\nenabled = true\ntrusted_hash = \"sha256:c\"\n",
    )
    .unwrap();

    // Case A: Uninstall `all` with mock CLIs on PATH (mock CLIs do NOT delete files, so fallback also runs).
    let out_all = t
        .cmd(None, &["--json", "plugin", "uninstall", "all"])
        .env("HOME", &uhome)
        .env("PATH", &mockbin)
        .output()
        .unwrap();
    assert!(out_all.status.success(), "{}", String::from_utf8_lossy(&out_all.stderr));
    let j_all: Value = serde_json::from_slice(&out_all.stdout).unwrap();
    assert_eq!(j_all["ok"], true);
    assert_eq!(j_all["harness"], "all");
    assert_eq!(j_all["results"][0]["harness"], "claude");
    assert_eq!(j_all["results"][0]["action"], "uninstalled");
    assert_eq!(j_all["results"][0]["cli_available"], true);
    assert_eq!(j_all["results"][1]["harness"], "agy");
    assert_eq!(j_all["results"][1]["action"], "uninstalled");
    assert_eq!(j_all["results"][1]["cli_available"], true);
    assert_eq!(j_all["results"][2]["harness"], "codex");
    assert_eq!(j_all["results"][2]["action"], "uninstalled");
    assert_eq!(j_all["results"][2]["cli_available"], true);

    let c_calls = std::fs::read_to_string(&claude_calls).unwrap();
    assert!(c_calls.contains("plugin uninstall tcas@tcas"), "{c_calls}");
    assert!(c_calls.contains("plugin marketplace remove tcas"), "{c_calls}");
    let a_calls = std::fs::read_to_string(&agy_calls).unwrap();
    assert!(a_calls.contains("plugin uninstall tcas"), "{a_calls}");
    let cx_calls = std::fs::read_to_string(&codex_calls).unwrap();
    assert!(cx_calls.contains("plugin remove tcas@tcas --json"), "{cx_calls}");
    assert!(cx_calls.contains("plugin marketplace remove tcas --json"), "{cx_calls}");

    assert!(!t.home.join("plugins/claude").exists());
    assert!(!t.home.join("plugins/.claude-plugin").exists());
    assert!(!t.home.join("plugins/tcas").exists());
    assert!(!t.home.join("plugins/codex").exists());
    assert!(!t.home.join("plugins/codex-marketplace").exists());
    assert!(!claude_dir.join("plugins/cache/tcas").exists());
    assert!(!claude_dir.join("plugins/marketplaces/tcas").exists());
    assert!(claude_dir.join("plugins/cache/keepme/1.0.0").is_dir());
    assert!(!gemini_cfg.join("plugins/tcas").exists());
    assert!(gemini_cfg.join("plugins/other-plugin").is_dir());
    assert!(!codex_dir.join("plugins/cache/tcas").exists());
    assert!(codex_dir.join("plugins/cache/keep-codex/1.0.0").is_dir());

    // Case B: Re-seed residual state and run with NO `claude`, `agy`, or `codex` on PATH at all.
    let empty_bin = t.root.join("emptybin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    std::fs::create_dir_all(claude_dir.join("plugins/cache/tcas")).unwrap();
    std::fs::write(
        claude_dir.join("settings.json"),
        r#"{"model":"opus","enabledPlugins":{"tcas@tcas":true,"keepme@keep":true}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(gemini_cfg.join("plugins/tcas")).unwrap();
    std::fs::write(gemini_cfg.join("plugins/tcas/plugin.json"), r#"{"name":"tcas"}"#).unwrap();
    std::fs::write(
        gemini_cfg.join("config.json"),
        r#"{"editor":"vim","plugins":{"tcas":{"enabled":true},"other-plugin":{"enabled":false}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(codex_dir.join("plugins/cache/tcas")).unwrap();
    std::fs::write(
        codex_dir.join("config.toml"),
        "model = \"gpt-6.1-sol\"\n\n[plugins.\"tcas@tcas\"]\nenabled = true\n\n[plugins.\"keep@keep\"]\nenabled = true\n",
    )
    .unwrap();

    let out_no_cli = t
        .cmd(None, &["--json", "plugin", "uninstall", "all"])
        .env("HOME", &uhome)
        .env("PATH", &empty_bin)
        .output()
        .unwrap();
    assert!(out_no_cli.status.success());
    let j_no_cli: Value = serde_json::from_slice(&out_no_cli.stdout).unwrap();
    assert_eq!(j_no_cli["results"][0]["cli_available"], false);
    assert_eq!(j_no_cli["results"][0]["action"], "uninstalled");
    assert_eq!(j_no_cli["results"][1]["cli_available"], false);
    assert_eq!(j_no_cli["results"][1]["action"], "uninstalled");
    assert_eq!(j_no_cli["results"][2]["cli_available"], false);
    assert_eq!(j_no_cli["results"][2]["action"], "uninstalled");

    let settings_after: Value = serde_json::from_str(&std::fs::read_to_string(claude_dir.join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings_after["model"], "opus");
    assert!(settings_after["enabledPlugins"].get("tcas@tcas").is_none());
    assert_eq!(settings_after["enabledPlugins"]["keepme@keep"], true);

    let agy_cfg_after: Value = serde_json::from_str(&std::fs::read_to_string(gemini_cfg.join("config.json")).unwrap()).unwrap();
    assert_eq!(agy_cfg_after["editor"], "vim");
    assert!(agy_cfg_after["plugins"].get("tcas").is_none());
    assert_eq!(agy_cfg_after["plugins"]["other-plugin"]["enabled"], false);

    let codex_cfg_after = std::fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(codex_cfg_after.contains("model = \"gpt-6.1-sol\""), "{codex_cfg_after}");
    assert!(codex_cfg_after.contains("keep@keep"), "{codex_cfg_after}");
    assert!(!codex_cfg_after.contains("tcas@tcas"), "{codex_cfg_after}");

    // Doctor confirms all three plugins are completely uninstalled.
    let doc = t.cmd(None, &["--json", "doctor"]).env("HOME", &uhome).output().unwrap();
    assert!(doc.status.success());
    let dj: Value = serde_json::from_slice(&doc.stdout).unwrap();
    assert_eq!(dj["claude"]["plugin_installed"], false);
    assert_eq!(dj["claude"]["marketplace_installed"], false);
    assert_eq!(dj["claude"]["plugin_enabled"], false);
    assert_eq!(dj["agy"]["plugin_installed"], false);
    assert_eq!(dj["agy"]["plugin_enabled"], false);
    assert_eq!(dj["codex"]["plugin_installed"], false);
    assert_eq!(dj["codex"]["marketplace_installed"], false);
    assert_eq!(dj["codex"]["plugin_enabled"], false);
}

#[test]
fn codex_plugin_install_and_uninstall_idempotent_under_isolated_codex_home() {
    let t = T::new();
    let uhome = setup_fake_home(&t);
    let custom_codex_home = t.root.join("custom_codex_home");
    std::fs::create_dir_all(&custom_codex_home).unwrap();

    // Ensure `uhome/.codex` stays non-existent so we prove `CODEX_HOME` override is honored!
    assert!(!uhome.join(".codex").exists());

    std::fs::write(
        custom_codex_home.join("config.toml"),
        "# user comments stay intact\nmodel = \"gpt-6.1-sol\"\n\n[marketplaces.keepmkt]\nsource_type = \"local\"\nsource = \"/opt/keepmkt\"\n\n[plugins.\"keep@keepmkt\"]\nenabled = true\n\n[hooks.state.\"keep@keepmkt:hooks/hooks.json:stop:0:0\"]\nenabled = true\ntrusted_hash = \"sha256:keep_th\"\ntrusted_content_hash = \"sha256:keep_tch\"\n",
    )
    .unwrap();
    std::fs::write(
        custom_codex_home.join("hooks.json"),
        serde_json::to_string_pretty(&json!({
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "exec /usr/local/bin/user-stop-hook", "timeout": 5 }] }]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let mockbin = t.root.join("mockbin_codex_idem");
    std::fs::create_dir_all(&mockbin).unwrap();
    let mkt_state = t.root.join("idem_codex_mkt.txt");
    write_exec(
        &mockbin.join("codex"),
        &format!(
            r#"#!/bin/sh
ch="${{CODEX_HOME:-$HOME/.codex}}"
case "$1" in
  "--version") echo "codex-cli 0.166.0" ;;
  "plugin")
    case "$2" in
      "marketplace")
        case "$3" in
          "list")
            if [ -f "{mkt_state}" ]; then
              printf '{{"marketplaces":[{{"name":"tcas","root":"%s"}}]}}\n' "$(cat "{mkt_state}")"
            else
              printf '{{"marketplaces":[]}}\n'
            fi
            ;;
          "add")
            printf '%s' "$4" > "{mkt_state}"
            printf '{{"marketplaceName":"tcas","installedRoot":"%s","alreadyAdded":false}}\n' "$4"
            ;;
          "remove")
            rm -f "{mkt_state}"
            printf '{{"marketplaceName":"tcas","installedRoot":null}}\n'
            ;;
        esac
        ;;
      "add")
        r=$(cat "{mkt_state}")
        inst="$ch/plugins/cache/tcas/tcas/0.1.0"
        rm -rf "$inst"
        mkdir -p "$inst"
        cp -R "$r/plugins/tcas/." "$inst/"
        chmod 0755 "$inst/bin/tcas"
        printf '{{"pluginId":"tcas@tcas","name":"tcas","marketplaceName":"tcas","version":"0.1.0","installedPath":"%s"}}\n' "$inst"
        ;;
      "remove")
        rm -rf "$ch/plugins/cache/tcas"
        printf '{{"pluginId":"tcas@tcas","name":"tcas","marketplaceName":"tcas"}}\n'
        ;;
    esac
    ;;
  "app-server")
    exec python3 -c '
import json, os, re, sys
ch = sys.argv[1]
with open(os.path.join(ch, "plugins/cache/tcas/tcas/0.1.0/hooks/hooks.json"), encoding="utf-8") as f:
    hj = json.load(f)
def snake(s):
    return re.sub(r"(?<!^)(?=[A-Z])", "_", s).lower()
hooks = [
    {{
        "key": f"tcas@tcas:hooks/hooks.json:{{snake(ev)}}:{{mi}}:{{hi}}",
        "pluginId": "tcas@tcas",
        "currentHash": f"sha256:h_{{snake(ev)}}_{{mi}}_{{hi}}/sha256:c_bin",
        "trustStatus": "untrusted",
    }}
    for ev, groups in hj.get("hooks", {{}}).items()
    for mi, g in enumerate(groups)
    for hi, _ in enumerate(g.get("hooks", []))
]
for line in sys.stdin:
    try:
        msg = json.loads(line)
    except Exception:
        continue
    if msg.get("id") == 2:
        print(json.dumps({{"jsonrpc": "2.0", "id": 2, "result": {{"data": [{{"hooks": hooks}}]}}}}), flush=True)
        break
' "$ch"
    ;;
esac
exit 0
"#,
            mkt_state = mkt_state.display(),
        ),
    );
    let path_env = format!("{}:{}", mockbin.display(), path_with_tcas());

    // 1st install -> "installed"
    let ins1 = t
        .cmd(None, &["--json", "plugin", "install", "codex"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &custom_codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(ins1.status.success(), "{}", String::from_utf8_lossy(&ins1.stderr));
    let j_ins1: Value = serde_json::from_slice(&ins1.stdout).unwrap();
    assert_eq!(j_ins1["action"], "installed");
    assert_eq!(j_ins1["hooks_trusted"], true);
    assert!(!uhome.join(".codex").exists(), "must never touch ~/.codex when CODEX_HOME is set");

    let cfg_after_ins1 = std::fs::read_to_string(custom_codex_home.join("config.toml")).unwrap();

    // 2nd install -> "updated", config.toml identical (idempotent)
    let ins2 = t
        .cmd(None, &["--json", "plugin", "install", "codex"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &custom_codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(ins2.status.success());
    let j_ins2: Value = serde_json::from_slice(&ins2.stdout).unwrap();
    assert_eq!(j_ins2["action"], "updated");
    let cfg_after_ins2 = std::fs::read_to_string(custom_codex_home.join("config.toml")).unwrap();
    assert_eq!(cfg_after_ins1, cfg_after_ins2);

    // 1st uninstall -> "uninstalled", user settings/plugins/hooks preserved
    let un1 = t
        .cmd(None, &["--json", "plugin", "uninstall", "codex"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &custom_codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(un1.status.success());
    let j_un1: Value = serde_json::from_slice(&un1.stdout).unwrap();
    assert_eq!(j_un1["action"], "uninstalled");

    let cfg_after_un1 = std::fs::read_to_string(custom_codex_home.join("config.toml")).unwrap();
    assert!(cfg_after_un1.contains("# user comments stay intact"));
    assert!(cfg_after_un1.contains("keep@keepmkt"));
    assert!(cfg_after_un1.contains("keep@keepmkt:hooks/hooks.json:stop:0:0"));
    assert!(!cfg_after_un1.contains("tcas@tcas"));
    let user_hooks_after: Value =
        serde_json::from_str(&std::fs::read_to_string(custom_codex_home.join("hooks.json")).unwrap()).unwrap();
    assert!(
        user_hooks_after["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("user-stop-hook")
    );

    // 2nd uninstall -> "not_installed", config.toml unchanged (idempotent)
    let un2 = t
        .cmd(None, &["--json", "plugin", "uninstall", "codex"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &custom_codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(un2.status.success());
    let j_un2: Value = serde_json::from_slice(&un2.stdout).unwrap();
    assert_eq!(j_un2["action"], "not_installed");
    assert_eq!(
        std::fs::read_to_string(custom_codex_home.join("config.toml")).unwrap(),
        cfg_after_un1
    );
}

#[test]
fn package_install_and_uninstall_scripts_end_to_end_offline() {
    let t = T::new();
    let root = repo_root();
    let package_sh = root.join("scripts/package-release.sh");
    let install_sh = root.join("scripts/install.sh");
    let uninstall_sh = root.join("scripts/uninstall.sh");

    // Stage prebuilt cargo test binaries (`tcas` and `tcasd`) for offline packaging.
    let prebuilt = t.root.join("prebuilt");
    std::fs::create_dir_all(&prebuilt).unwrap();
    std::fs::copy(TCAS, prebuilt.join("tcas")).unwrap();
    std::fs::copy(TCASD, prebuilt.join("tcasd")).unwrap();

    let dist_v = t.root.join("dist/v0.1.0");
    let pkg_out = Command::new("/bin/sh")
        .arg(&package_sh)
        .args([
            "--target",
            "host",
            "--version",
            "0.1.0",
            "--skip-build",
            "--bin-dir",
            prebuilt.to_str().unwrap(),
            "--out-dir",
            dist_v.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        pkg_out.status.success(),
        "package-release.sh failed:\n{}\n{}",
        String::from_utf8_lossy(&pkg_out.stdout),
        String::from_utf8_lossy(&pkg_out.stderr)
    );
    assert!(dist_v.join("SHA256SUMS").is_file());

    let sums = std::fs::read_to_string(dist_v.join("SHA256SUMS")).unwrap();
    let archive_name = sums.split_whitespace().nth(1).expect("archive name in SHA256SUMS");
    assert!(archive_name.starts_with("tcas-v0.1.0-"), "{archive_name}");
    assert!(archive_name.ends_with(".tar.gz"), "{archive_name}");
    assert!(dist_v.join(format!("{archive_name}.sha256")).is_file());

    // Check archive entries: exact top-level `tcas` and `tcasd` (no `._*` sidecars).
    let tar_list = Command::new("tar")
        .args(["-tzf", dist_v.join(archive_name).to_str().unwrap()])
        .output()
        .unwrap();
    assert!(tar_list.status.success());
    let mut entries: Vec<String> = String::from_utf8_lossy(&tar_list.stdout)
        .lines()
        .map(|s| s.trim_start_matches("./").to_string())
        .collect();
    entries.sort();
    assert_eq!(entries, vec!["tcas".to_string(), "tcasd".to_string()]);

    // Prepare fake user environment for `install.sh` + `uninstall.sh`.
    let uhome = setup_fake_home(&t);
    let tcas_home = uhome.join(".tcas");
    std::fs::create_dir_all(&tcas_home).unwrap();
    std::fs::write(tcas_home.join("config.toml"), "[exempt]\nbuiltin = false\n").unwrap();

    let install_dir = uhome.join(".local/bin");
    let mock_tools = t.root.join("mocktools");
    std::fs::create_dir_all(&mock_tools).unwrap();

    // Active Codex session env vars must block both `install.sh` and `uninstall.sh` with exit 6.
    for (script, var) in [(&install_sh, "CODEX_SESSION_ID"), (&uninstall_sh, "CODEX_THREAD_ID")] {
        let blocked = Command::new("/bin/sh")
            .arg(script)
            .env("HOME", &uhome)
            .env("TCAS_HOME", &tcas_home)
            .env(var, "active-codex-123")
            .output()
            .unwrap();
        assert_eq!(blocked.status.code(), Some(6), "{} with {var}", script.display());
    }

    // Mock `claude`, `agy`, and `codex` so `install.sh --with-plugins` registers all three offline.
    let claude_log = t.root.join("install_claude.log");
    let agy_log = t.root.join("install_agy.log");
    let codex_log = t.root.join("install_codex.log");
    let script_codex_home = uhome.join(".codex");
    let script_codex_mkt = t.root.join("script_codex_mkt.txt");
    write_exec(
        &mock_tools.join("claude"),
        &format!(
            r#"#!/bin/sh
echo "$@" >> "{log}"
case "$*" in
  "plugin marketplace list --json"|"plugin list --json")
    echo "[]"
    ;;
  "--version")
    echo "2.1.330"
    ;;
esac
exit 0
"#,
            log = claude_log.display()
        ),
    );
    let agy_inst = uhome.join(".gemini/config/plugins/tcas");
    let agy_cfg = uhome.join(".gemini/config/config.json");
    write_exec(
        &mock_tools.join("agy"),
        &format!(
            r#"#!/bin/sh
echo "$@" >> "{log}"
case "$1" in
  "--version") echo "1.5.16" ;;
  "plugin")
    case "$2" in
      "install")
        mkdir -p "{inst}"
        cp -R "$3"/* "{inst}/"
        mkdir -p "$(dirname "{cfg}")"
        printf '{{"theme":"solarized","plugins":{{"tcas":{{"enabled":true}},"keep":{{"enabled":true}}}}}}\n' > "{cfg}"
        ;;
      "enable")
        mkdir -p "$(dirname "{cfg}")"
        printf '{{"theme":"solarized","plugins":{{"tcas":{{"enabled":true}},"keep":{{"enabled":true}}}}}}\n' > "{cfg}"
        ;;
      "uninstall")
        rm -rf "{inst}"
        ;;
    esac
    ;;
esac
exit 0
"#,
            log = agy_log.display(),
            inst = agy_inst.display(),
            cfg = agy_cfg.display(),
        ),
    );
    write_exec(
        &mock_tools.join("codex"),
        &format!(
            r#"#!/bin/sh
echo "$@" >> "{log}"
ch="${{CODEX_HOME:-$HOME/.codex}}"
case "$1" in
  "--version") echo "codex-cli 0.166.0" ;;
  "plugin")
    case "$2" in
      "marketplace")
        case "$3" in
          "list")
            if [ -f "{mkt}" ]; then
              printf '{{"marketplaces":[{{"name":"tcas","root":"%s"}}]}}\n' "$(cat "{mkt}")"
            else
              printf '{{"marketplaces":[]}}\n'
            fi
            ;;
          "add")
            printf '%s' "$4" > "{mkt}"
            printf '{{"marketplaceName":"tcas","installedRoot":"%s","alreadyAdded":false}}\n' "$4"
            ;;
          "remove")
            rm -f "{mkt}"
            printf '{{"marketplaceName":"tcas","installedRoot":null}}\n'
            ;;
        esac
        ;;
      "add")
        r=$(cat "{mkt}")
        inst="$ch/plugins/cache/tcas/tcas/0.1.0"
        rm -rf "$inst"
        mkdir -p "$inst"
        cp -R "$r/plugins/tcas/." "$inst/"
        chmod 0755 "$inst/bin/tcas"
        printf '{{"pluginId":"tcas@tcas","name":"tcas","marketplaceName":"tcas","version":"0.1.0","installedPath":"%s"}}\n' "$inst"
        ;;
      "remove")
        rm -rf "$ch/plugins/cache/tcas"
        printf '{{"pluginId":"tcas@tcas","name":"tcas","marketplaceName":"tcas"}}\n'
        ;;
    esac
    ;;
  "app-server")
    exec python3 -c '
import json, os, re, sys
ch = sys.argv[1]
with open(os.path.join(ch, "plugins/cache/tcas/tcas/0.1.0/hooks/hooks.json"), encoding="utf-8") as f:
    hj = json.load(f)
def snake(s):
    return re.sub(r"(?<!^)(?=[A-Z])", "_", s).lower()
hooks = [
    {{
        "key": f"tcas@tcas:hooks/hooks.json:{{snake(ev)}}:{{mi}}:{{hi}}",
        "pluginId": "tcas@tcas",
        "currentHash": f"sha256:h_{{snake(ev)}}_{{mi}}_{{hi}}/sha256:c_bin",
        "trustStatus": "untrusted",
    }}
    for ev, groups in hj.get("hooks", {{}}).items()
    for mi, g in enumerate(groups)
    for hi, _ in enumerate(g.get("hooks", []))
]
for line in sys.stdin:
    try:
        msg = json.loads(line)
    except Exception:
        continue
    if msg.get("id") == 2:
        print(json.dumps({{"jsonrpc": "2.0", "id": 2, "result": {{"data": [{{"hooks": hooks}}]}}}}), flush=True)
        break
' "$ch"
    ;;
esac
exit 0
"#,
            log = codex_log.display(),
            mkt = script_codex_mkt.display(),
        ),
    );
    std::fs::create_dir_all(&script_codex_home).unwrap();
    std::fs::write(
        script_codex_home.join("config.toml"),
        "# user codex cfg\nmodel = \"gpt-6.1-sol\"\n\n[plugins.\"keep@keep\"]\nenabled = true\n",
    )
    .unwrap();

    // 1. Tampered SHA-256 must fail `install.sh` cleanly without installing binaries.
    let bad_release_root = t.root.join("bad_releases");
    let bad_v = bad_release_root.join("v0.1.0");
    std::fs::create_dir_all(&bad_v).unwrap();
    std::fs::write(bad_v.join(archive_name), b"corrupted tarball bytes").unwrap();
    std::fs::copy(dist_v.join("SHA256SUMS"), bad_v.join("SHA256SUMS")).unwrap();

    let bad_install = Command::new("/bin/sh")
        .arg(&install_sh)
        .env("HOME", &uhome)
        .env("CODEX_HOME", &script_codex_home)
        .env("TCAS_HOME", &tcas_home)
        .env("TCAS_INSTALL_DIR", &install_dir)
        .env("TCAS_VERSION", "v0.1.0")
        .env("TCAS_RELEASE_BASE_URL", format!("file://{}", bad_release_root.display()))
        .env_remove("TCAS_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .output()
        .unwrap();
    assert!(!bad_install.status.success(), "corrupted archive must be rejected");
    assert!(String::from_utf8_lossy(&bad_install.stderr).contains("SHA-256 checksum mismatch"));
    assert!(!install_dir.join("tcas").exists());

    // 2. Start a pre-existing `tcasd` daemon so `install.sh` stops it before replacing binaries.
    let start_old = Command::new(TCAS)
        .args(["daemon", "start"])
        .env("HOME", &uhome)
        .env("TCAS_HOME", &tcas_home)
        .env_remove("TCAS_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .output()
        .unwrap();
    assert!(start_old.status.success());
    let old_pid: i32 = std::fs::read_to_string(tcas_home.join("tcasd.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(old_pid));

    // Mock `curl` that resolves `/releases/latest` redirect to `.../releases/tag/v0.1.0`
    // while delegating `file://` downloads to the real `curl` (or local path copy).
    let real_curl = String::from_utf8_lossy(&Command::new("which").arg("curl").output().unwrap().stdout)
        .trim()
        .to_string();
    write_exec(
        &mock_tools.join("curl"),
        &format!(
            r#"#!/bin/sh
case "$*" in
  *"/releases/latest"*)
    printf 'https://github.com/Jaciezyt/tcas/releases/tag/v0.1.0'
    exit 0
    ;;
esac
exec "{real_curl}" "$@"
"#
        ),
    );

    let base_sys_path = "/usr/bin:/bin:/usr/sbin:/sbin";
    let install_path_env = format!("{}:{base_sys_path}", mock_tools.display());
    let release_root = t.root.join("dist");

    let good_install = Command::new("/bin/sh")
        .arg(&install_sh)
        .env("HOME", &uhome)
        .env("CODEX_HOME", &script_codex_home)
        .env("TCAS_HOME", &tcas_home)
        .env("TCAS_INSTALL_DIR", &install_dir)
        .env("TCAS_RELEASE_BASE_URL", format!("file://{}", release_root.display()))
        .env("PATH", &install_path_env)
        .env_remove("TCAS_VERSION")
        .env_remove("TCAS_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .output()
        .unwrap();
    let gi_out = String::from_utf8_lossy(&good_install.stdout);
    let gi_err = String::from_utf8_lossy(&good_install.stderr);
    assert!(good_install.status.success(), "install.sh failed:\n{gi_out}\n{gi_err}");

    assert!(!alive(old_pid), "install.sh must stop the previous tcasd daemon");
    assert!(install_dir.join("tcas").is_file());
    assert!(install_dir.join("tcasd").is_file());
    assert_eq!(std::fs::metadata(install_dir.join("tcas")).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(std::fs::metadata(install_dir.join("tcasd")).unwrap().permissions().mode() & 0o777, 0o755);
    assert!(gi_out.contains("not on your PATH"), "expected PATH reminder:\n{gi_out}");
    assert!(gi_out.contains("Running tcas doctor"), "{gi_out}");
    assert!(std::fs::read_to_string(&claude_log).unwrap().contains("plugin install tcas@tcas"));
    assert!(std::fs::read_to_string(&agy_log).unwrap().contains("plugin install"));
    assert!(std::fs::read_to_string(&codex_log).unwrap().contains("plugin add tcas@tcas --json"));
    assert!(script_codex_home.join("plugins/cache/tcas/tcas/0.1.0/bin/tcas").is_file());
    assert!(
        std::fs::read_to_string(script_codex_home.join("config.toml"))
            .unwrap()
            .contains("tcas@tcas:hooks/hooks.json:pre_tool_use:0:0")
    );

    // 3. Open two workspaces (with git hooks and `.tcas.toml`), start `tcasd`, and place extra
    // binary copies in `~/.cargo/bin` and `~/.atc/bin` to test `uninstall.sh`.
    let repo_a = t.repo("repo_a", &[("a.txt", "hello\n")]);
    let repo_b = t.repo("repo_b", &[("b.txt", "world\n")]);
    std::fs::write(repo_a.join(".tcas.toml"), "mode = \"auto\"\n").unwrap();
    std::fs::write(repo_b.join(".tcas.toml"), "mode = \"strict\"\n").unwrap();
    git(&repo_a, &["config", "--local", "include.path", "/keep/unrelated.gitconfig"]);

    for rdir in [&repo_a, &repo_b] {
        let open = Command::new(install_dir.join("tcas"))
            .args(["workspace", "open", rdir.to_str().unwrap()])
            .env("HOME", &uhome)
            .env("CODEX_HOME", &script_codex_home)
            .env("TCAS_HOME", &tcas_home)
            .env_remove("TCAS_SESSION")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("ANTIGRAVITY_AGENT")
            .env_remove("CODEX_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .output()
            .unwrap();
        assert!(open.status.success(), "{}", String::from_utf8_lossy(&open.stderr));
    }

    let running_pid: i32 = std::fs::read_to_string(tcas_home.join("tcasd.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(running_pid));

    // Verify TCAS git-hooks include.path was installed in both repos.
    let inc_a_before = git_text(&repo_a, &["config", "--local", "--get-all", "include.path"]);
    assert!(inc_a_before.contains("git-hooks.gitconfig"), "{inc_a_before}");
    assert!(inc_a_before.contains("/keep/unrelated.gitconfig"), "{inc_a_before}");

    // Seed extra binary locations and residual Claude config.
    for extra_dir in [uhome.join(".cargo/bin"), uhome.join(".atc/bin")] {
        std::fs::create_dir_all(&extra_dir).unwrap();
        std::fs::copy(install_dir.join("tcas"), extra_dir.join("tcas")).unwrap();
        std::fs::copy(install_dir.join("tcasd"), extra_dir.join("tcasd")).unwrap();
    }
    std::fs::create_dir_all(uhome.join(".claude")).unwrap();
    std::fs::write(
        uhome.join(".claude/settings.json"),
        r#"{"model":"sonnet","enabledPlugins":{"tcas@tcas":true,"other@mkt":true}}"#,
    )
    .unwrap();

    // Non-interactive stdin without `--yes` must refuse safely.
    let fake_sys_bin = t.root.join("fake-usr-local-bin");
    std::fs::create_dir_all(&fake_sys_bin).unwrap();
    let no_yes = Command::new("/bin/sh")
        .arg(&uninstall_sh)
        .stdin(Stdio::null())
        .env("HOME", &uhome)
        .env("TCAS_HOME", &tcas_home)
        .env("TCAS_SYSTEM_BIN_DIR", &fake_sys_bin)
        .env("PATH", format!("{}:{}:{base_sys_path}", install_dir.display(), mock_tools.display()))
        .env_remove("TCAS_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .output()
        .unwrap();
    assert!(!no_yes.status.success());
    assert!(tcas_home.exists(), "must not delete TCAS_HOME without --yes");

    // Run `uninstall.sh --yes` (default preserves `.tcas.toml`).
    let uninst = Command::new("/bin/sh")
        .arg(&uninstall_sh)
        .arg("--yes")
        .stdin(Stdio::null())
        .env("HOME", &uhome)
        .env("CODEX_HOME", &script_codex_home)
        .env("TCAS_HOME", &tcas_home)
        .env("TCAS_SYSTEM_BIN_DIR", &fake_sys_bin)
        .env("PATH", format!("{}:{}:{base_sys_path}", install_dir.display(), mock_tools.display()))
        .env_remove("TCAS_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .output()
        .unwrap();
    let u_out = String::from_utf8_lossy(&uninst.stdout);
    let u_err = String::from_utf8_lossy(&uninst.stderr);
    assert!(uninst.status.success(), "uninstall.sh failed:\n{u_out}\n{u_err}");

    // Verify all 6 steps of `uninstall.sh`:
    // (1) Git hooks removed from both repos while unrelated include.path stays intact.
    let inc_a_after = user_git(&repo_a, &["config", "--local", "--get-all", "include.path"], &[]);
    assert!(!inc_a_after.out.contains("git-hooks.gitconfig"), "{}", inc_a_after.out);
    assert!(inc_a_after.out.contains("/keep/unrelated.gitconfig"), "{}", inc_a_after.out);
    let inc_b_after = user_git(&repo_b, &["config", "--local", "--get-all", "include.path"], &[]);
    assert!(!inc_b_after.out.contains("git-hooks.gitconfig"), "{}", inc_b_after.out);

    // `.tcas.toml` preserved by default and mentioned in summary.
    assert!(repo_a.join(".tcas.toml").is_file());
    assert!(repo_b.join(".tcas.toml").is_file());
    assert!(u_out.contains("Workspace config files preserved"), "{u_out}");

    // (2) Plugins & JSON keys cleaned while unrelated entries remain intact.
    assert!(!agy_inst.exists());
    let claude_settings_after: Value =
        serde_json::from_str(&std::fs::read_to_string(uhome.join(".claude/settings.json")).unwrap()).unwrap();
    assert!(claude_settings_after["enabledPlugins"].get("tcas@tcas").is_none());
    assert_eq!(claude_settings_after["enabledPlugins"]["other@mkt"], true);
    let agy_cfg_after: Value = serde_json::from_str(&std::fs::read_to_string(&agy_cfg).unwrap()).unwrap();
    assert_eq!(agy_cfg_after["theme"], "solarized");
    assert!(agy_cfg_after["plugins"].get("tcas").is_none());
    assert_eq!(agy_cfg_after["plugins"]["keep"]["enabled"], true);
    assert!(!script_codex_home.join("plugins/cache/tcas").exists());
    let codex_cfg_after = std::fs::read_to_string(script_codex_home.join("config.toml")).unwrap();
    assert!(codex_cfg_after.contains("# user codex cfg"), "{codex_cfg_after}");
    assert!(codex_cfg_after.contains("keep@keep"), "{codex_cfg_after}");
    assert!(!codex_cfg_after.contains("tcas@tcas"), "{codex_cfg_after}");

    // (3) Daemon stopped.
    assert!(!alive(running_pid));

    // (4) `$TCAS_HOME` deleted.
    assert!(!tcas_home.exists());

    // (5) All `tcas` and `tcasd` binaries deleted across install locations.
    for d in [&install_dir, &uhome.join(".cargo/bin"), &uhome.join(".atc/bin")] {
        assert!(!d.join("tcas").exists(), "binary left behind in {}", d.display());
        assert!(!d.join("tcasd").exists(), "binary left behind in {}", d.display());
    }

    // 4. Test pure-fallback `uninstall.sh --yes --purge-workspace-config` when `tcas` binary
    // is ALREADY gone (discovers roots via `workspaces.json`, removes hooks via `git config`,
    // and purges `.tcas.toml`).
    std::fs::create_dir_all(&tcas_home).unwrap();
    let hooks_cfg = tcas_home.join("git-hooks.gitconfig");
    std::fs::write(&hooks_cfg, "# test\n").unwrap();
    git(&repo_a, &["config", "--local", "--add", "include.path", hooks_cfg.to_str().unwrap()]);
    std::fs::write(
        tcas_home.join("workspaces.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "workspaces": [{
                "id": "ws1",
                "name": "repo_a",
                "roots": [{ "name": "repo_a", "path": repo_a, "case_insensitive": true }],
                "exempt": []
            }],
            "exempt": []
        }))
        .unwrap(),
    )
    .unwrap();

    let uninst_purge = Command::new("/bin/sh")
        .arg(&uninstall_sh)
        .args(["--yes", "--purge-workspace-config"])
        .stdin(Stdio::null())
        .env("HOME", &uhome)
        .env("CODEX_HOME", &script_codex_home)
        .env("TCAS_HOME", &tcas_home)
        .env("TCAS_SYSTEM_BIN_DIR", &fake_sys_bin)
        .env("PATH", base_sys_path)
        .env_remove("TCAS_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .output()
        .unwrap();
    let up_out = String::from_utf8_lossy(&uninst_purge.stdout);
    assert!(uninst_purge.status.success(), "{up_out}\n{}", String::from_utf8_lossy(&uninst_purge.stderr));
    let inc_a_fallback = user_git(&repo_a, &["config", "--local", "--get-all", "include.path"], &[]);
    assert!(!inc_a_fallback.out.contains("git-hooks.gitconfig"), "{}", inc_a_fallback.out);
    assert!(inc_a_fallback.out.contains("/keep/unrelated.gitconfig"), "{}", inc_a_fallback.out);
    assert!(!repo_a.join(".tcas.toml").exists(), "--purge-workspace-config must delete .tcas.toml");
    assert!(!tcas_home.exists());
}
