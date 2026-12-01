//! Integration tests for `tcas plugin`, `tcas doctor`, and dead-process
//! liveness cleanup (Milestone 4 Phase B).

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::*;
use serde_json::Value;

fn setup_fake_home(t: &T) -> std::path::PathBuf {
    let h = t.root.join("userhome");
    std::fs::create_dir_all(&h).unwrap();
    h
}

fn write_exec(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn plugin_path_writes_skill_md() {
    let t = T::new();
    let uhome = setup_fake_home(&t);
    let o = t.cmd(None, &["plugin", "path", "claude"]).env("HOME", &uhome).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let dir = Path::new(std::str::from_utf8(&o.stdout).unwrap().trim());
    let skill = dir.join("skills/tcas/SKILL.md");
    assert!(skill.is_file(), "missing {}", skill.display());
    let text = std::fs::read_to_string(&skill).unwrap();
    assert!(text.contains("name: tcas"), "{text}");
    assert!(text.contains("tcas lease acquire"), "{text}");
    assert!(text.contains("tcas lease wait"), "{text}");
    assert!(dir.join("bin/tcas").is_file());
    assert!(dir.join("hooks/hooks.json").is_file());
    assert!(dir.join(".claude-plugin/plugin.json").is_file());

    let oa = t.cmd(None, &["plugin", "path", "agy"]).env("HOME", &uhome).output().unwrap();
    assert!(oa.status.success(), "{}", String::from_utf8_lossy(&oa.stderr));
    let agy_dir = Path::new(std::str::from_utf8(&oa.stdout).unwrap().trim());
    assert_eq!(agy_dir, t.home.join("plugins/tcas"));
    assert!(agy_dir.join("plugin.json").is_file());
    assert!(agy_dir.join("hooks.json").is_file(), "AGY hooks.json must be at plugin root");
    assert!(!agy_dir.join("hooks/hooks.json").exists());
    assert!(agy_dir.join("bin/tcas").is_file());
    let agy_skill = std::fs::read_to_string(agy_dir.join("skills/tcas/SKILL.md")).unwrap();
    assert!(agy_skill.contains("WaitMsBeforeAsync: 500"), "{agy_skill}");

    let oc = t.cmd(None, &["plugin", "path", "codex"]).env("HOME", &uhome).output().unwrap();
    assert!(oc.status.success(), "{}", String::from_utf8_lossy(&oc.stderr));
    let codex_dir = Path::new(std::str::from_utf8(&oc.stdout).unwrap().trim());
    assert_eq!(codex_dir, t.home.join("plugins/codex"));
    assert!(codex_dir.join(".codex-plugin/plugin.json").is_file());
    assert!(codex_dir.join("hooks/hooks.json").is_file());
    assert!(codex_dir.join("bin/tcas").is_file());
    assert!(
        std::fs::metadata(codex_dir.join("bin/tcas")).unwrap().permissions().mode() & 0o111 != 0
    );
    let codex_skill = std::fs::read_to_string(codex_dir.join("skills/tcas/SKILL.md")).unwrap();
    assert!(codex_skill.contains("apply_patch"), "{codex_skill}");
    assert!(codex_skill.contains("Do **not** run `tcas lease wait` in Codex"), "{codex_skill}");
}

#[test]
fn plugin_install_refused_for_session_without_starting_daemon() {
    let t = T::new();
    let uhome = setup_fake_home(&t);
    let r = t.cmd(Some("claude:aaaa1111"), &["plugin", "install", "claude"])
        .env("HOME", &uhome)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(6), "{}", String::from_utf8_lossy(&r.stderr));
    assert!(String::from_utf8_lossy(&r.stderr).contains("only for the user"));
    assert!(t.pid().is_none(), "plugin install must not start tcasd");

    let rj = t.cmd(Some("claude:aaaa1111"), &["--json", "plugin", "install", "claude"])
        .env("HOME", &uhome)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(rj.status.code(), Some(6));
    let j: Value = serde_json::from_slice(&rj.stdout).unwrap();
    assert_eq!(j["error"]["code"], "user_only");
}

#[test]
fn plugin_install_writes_marketplace_and_invokes_claude() {
    let t = T::new();
    let uhome = setup_fake_home(&t);
    let bin = t.root.join("mockbin");
    std::fs::create_dir_all(&bin).unwrap();
    let calls_log = t.root.join("claude_calls.log");
    let state_flag = t.root.join("claude_installed");

    let mock_claude = format!(
        r#"#!/bin/sh
echo "$@" >> "{calls}"
case "$*" in
  "plugin marketplace list --json")
    if [ -f "{flag}" ]; then
      printf '[{{"name":"tcas","source":"directory","path":"{mkt}"}}]\n'
    else
      printf '[]\n'
    fi
    ;;
  "plugin list --json")
    if [ -f "{flag}" ]; then
      printf '[{{"id":"tcas@tcas","version":"0.1.0","enabled":false}}]\n'
    else
      printf '[]\n'
    fi
    ;;
  "plugin install tcas@tcas")
    touch "{flag}"
    ;;
  *)
    ;;
esac
exit 0
"#,
        calls = calls_log.display(),
        flag = state_flag.display(),
        mkt = t.home.join("plugins").display(),
    );
    write_exec(&bin.join("claude"), &mock_claude);
    let path_env = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());

    let out = t.cmd(None, &["--json", "plugin", "install", "claude"])
        .env("HOME", &uhome)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["action"], "installed");
    assert_eq!(j["harness"], "claude");

    let mkt_json = t.home.join("plugins/.claude-plugin/marketplace.json");
    assert!(mkt_json.is_file());
    let mj: Value = serde_json::from_str(&std::fs::read_to_string(&mkt_json).unwrap()).unwrap();
    assert_eq!(mj["name"], "tcas");
    assert_eq!(mj["plugins"][0]["name"], "tcas");
    assert_eq!(mj["plugins"][0]["source"], "./claude");
    assert!(t.home.join("plugins/claude/skills/tcas/SKILL.md").is_file());

    let calls = std::fs::read_to_string(&calls_log).unwrap();
    assert!(calls.contains("plugin marketplace add "), "{calls}");
    assert!(calls.contains("plugin install tcas@tcas"), "{calls}");

    // Second run: marketplace matches -> update, plugin disabled -> enable.
    let out2 = t.cmd(None, &["plugin", "install", "claude"])
        .env("HOME", &uhome)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let s2 = String::from_utf8_lossy(&out2.stdout);
    assert!(s2.contains("updated claude plugin tcas@tcas"), "{s2}");
    let calls2 = std::fs::read_to_string(&calls_log).unwrap();
    assert!(calls2.contains("plugin marketplace update tcas"), "{calls2}");
    assert!(calls2.contains("plugin update tcas@tcas"), "{calls2}");
    assert!(calls2.contains("plugin enable tcas@tcas"), "{calls2}");
}

#[test]
fn doctor_stopped_running_malformed_toml_and_old_git() {
    let t = T::new();
    let uhome = setup_fake_home(&t);
    let app = t.repo("app", &[("a.txt", "a\n")]);

    // 1. Stopped daemon: must NOT auto-start tcasd.
    let stopped_json = t.cmd(None, &["--json", "doctor"])
        .current_dir(&app)
        .env("HOME", &uhome)
        .output()
        .unwrap();
    assert!(stopped_json.status.success(), "{}", String::from_utf8_lossy(&stopped_json.stderr));
    assert!(t.pid().is_none(), "doctor must not auto-start tcasd");
    let dj: Value = serde_json::from_slice(&stopped_json.stdout).unwrap();
    assert_eq!(dj["tcasd"]["running"], false);
    assert!(dj["workspace"].is_null());
    assert_eq!(dj["git"]["config_hooks_supported"], true);

    let stopped_human = t.cmd(None, &["doctor"])
        .current_dir(&app)
        .env("HOME", &uhome)
        .output()
        .unwrap();
    assert!(stopped_human.status.success());
    let h = String::from_utf8_lossy(&stopped_human.stdout);
    assert!(h.contains("tcasd      not running"), "{h}");
    assert!(h.contains("exempt directories:"), "{h}");

    // 2. Running daemon in workspace with malformed .tcas.toml.
    std::fs::write(app.join(".tcas.toml"), "mode = [broken\n").unwrap();
    t.cmd(None, &["workspace", "open"]).current_dir(&app).env("HOME", &uhome).output().unwrap();

    let run_json = t.cmd(None, &["--json", "doctor"])
        .current_dir(&app)
        .env("HOME", &uhome)
        .output()
        .unwrap();
    assert!(run_json.status.success());
    let rj: Value = serde_json::from_slice(&run_json.stdout).unwrap();
    assert_eq!(rj["tcasd"]["running"], true);
    assert_eq!(rj["tcasd"]["version_mismatch"], false);
    assert_eq!(rj["workspace"]["name"], "app");
    assert_eq!(rj["workspace"]["repos"][0]["hooks_installed"], true);
    assert!(rj["agy"].is_object(), "doctor JSON must include agy section: {rj}");
    assert_eq!(rj["agy"]["minimum_version"], "1.5.16");
    assert!(rj["codex"].is_object(), "doctor JSON must include codex section: {rj}");
    assert_eq!(rj["codex"]["minimum_version"], "0.166.0");
    let problems = rj["problems"].as_array().unwrap();
    assert!(!problems.is_empty(), "expected parse problem for malformed .tcas.toml: {rj}");
    assert!(problems.iter().any(|p| p.as_str().unwrap_or("").contains(".tcas.toml")), "{rj}");

    let run_human = t.cmd(None, &["doctor"])
        .current_dir(&app)
        .env("HOME", &uhome)
        .output()
        .unwrap();
    assert!(run_human.status.success());
    let rh = String::from_utf8_lossy(&run_human.stdout);
    assert!(rh.contains("tcasd      running"), "{rh}");
    assert!(rh.contains("workspace  \"app\""), "{rh}");
    assert!(rh.contains("hooks installed"), "{rh}");
    assert!(rh.contains("problems:"), "{rh}");

    // 3. Shim git on PATH that does not support `git hook run`.
    let shim_dir = t.root.join("shimgit");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let real_git = Command::new("which").arg("git").output().unwrap();
    let real_git = String::from_utf8_lossy(&real_git.stdout).trim().to_string();
    let shim_script = format!(
        r#"#!/bin/sh
for a in "$@"; do
  if [ "$a" = "hook" ]; then
    echo "git: 'hook' is not a git command." >&2
    exit 1
  fi
done
exec "{real_git}" "$@"
"#
    );
    write_exec(&shim_dir.join("git"), &shim_script);
    let path_shim = format!("{}:{}", shim_dir.display(), std::env::var("PATH").unwrap_or_default());

    let shim_out = t.cmd(None, &["--json", "doctor"])
        .current_dir(&app)
        .env("HOME", &uhome)
        .env("PATH", &path_shim)
        .output()
        .unwrap();
    assert!(shim_out.status.success());
    let sj: Value = serde_json::from_slice(&shim_out.stdout).unwrap();
    assert_eq!(sj["git"]["config_hooks_supported"], false, "{sj}");
}

#[test]
fn plugin_install_agy_and_doctor_checks() {
    let t = T::new();
    let uhome = setup_fake_home(&t);
    let bin = t.root.join("mockagy");
    std::fs::create_dir_all(&bin).unwrap();
    let calls_log = t.root.join("agy_calls.log");
    let inst_dir = uhome.join(".gemini/config/plugins/tcas");
    let cfg_json = uhome.join(".gemini/config/config.json");

    let mock_agy = format!(
        r#"#!/bin/sh
echo "$@" >> "{calls}"
case "$1" in
  "--version")
    echo "1.5.16"
    exit 0
    ;;
  "plugin")
    sub="$2"
    case "$sub" in
      "install")
        src="$3"
        if [ -d "{inst}" ]; then
          echo "Error: plugin tcas is already installed" >&2
          exit 1
        fi
        mkdir -p "{inst}"
        cp -R "$src"/* "{inst}/"
        exit 0
        ;;
      "uninstall")
        rm -rf "{inst}"
        exit 0
        ;;
      "enable")
        mkdir -p "$(dirname "{cfg}")"
        printf '{{"plugins":{{"tcas":{{"enabled":true}}}}}}\n' > "{cfg}"
        exit 0
        ;;
    esac
    ;;
esac
exit 0
"#,
        calls = calls_log.display(),
        inst = inst_dir.display(),
        cfg = cfg_json.display(),
    );
    write_exec(&bin.join("agy"), &mock_agy);
    let path_env = format!("{}:{}", bin.display(), path_with_tcas());

    // Session callers are refused with exit code 6 (including via ANTIGRAVITY_CONVERSATION_ID).
    let sess_try = t.cmd(None, &["plugin", "install", "agy"])
        .env("HOME", &uhome)
        .env("ANTIGRAVITY_CONVERSATION_ID", "conv-1234")
        .output()
        .unwrap();
    assert_eq!(sess_try.status.code(), Some(6));

    // First install -> action = "installed"
    let out1 = t.cmd(None, &["--json", "plugin", "install", "agy"])
        .env("HOME", &uhome)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(out1.status.success(), "{}\n{}", String::from_utf8_lossy(&out1.stdout), String::from_utf8_lossy(&out1.stderr));
    let j1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(j1["harness"], "agy");
    assert_eq!(j1["action"], "installed");
    assert_eq!(j1["enabled"], true);
    assert!(inst_dir.join("hooks.json").is_file());
    assert!(inst_dir.join("plugin.json").is_file());

    // Disable in config.json, then re-run install -> uninstalls + installs + enables -> "updated"
    std::fs::create_dir_all(cfg_json.parent().unwrap()).unwrap();
    std::fs::write(&cfg_json, r#"{"plugins":{"tcas":{"enabled":false}}}"#).unwrap();

    let d_disabled = t.cmd(None, &["--json", "doctor"])
        .env("HOME", &uhome)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    let dj_dis: Value = serde_json::from_slice(&d_disabled.stdout).unwrap();
    assert_eq!(dj_dis["agy"]["plugin_installed"], true);
    assert_eq!(dj_dis["agy"]["plugin_enabled"], false);

    let out2 = t.cmd(None, &["plugin", "install", "agy"])
        .env("HOME", &uhome)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    assert!(String::from_utf8_lossy(&out2.stdout).contains("updated agy plugin tcas"));
    let calls = std::fs::read_to_string(&calls_log).unwrap();
    assert!(calls.contains("plugin uninstall tcas"), "{calls}");
    assert!(calls.contains("plugin enable tcas"), "{calls}");

    let d_ok = t.cmd(None, &["--json", "doctor"])
        .env("HOME", &uhome)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    let dj_ok: Value = serde_json::from_slice(&d_ok.stdout).unwrap();
    assert_eq!(dj_ok["agy"]["installed"], true);
    assert_eq!(dj_ok["agy"]["version"], "1.5.16");
    assert_eq!(dj_ok["agy"]["meets_minimum"], true);
    assert_eq!(dj_ok["agy"]["tested"], true);
    assert_eq!(dj_ok["agy"]["plugin_files_ok"], true);
    assert_eq!(dj_ok["agy"]["plugin_installed"], true);
    assert_eq!(dj_ok["agy"]["plugin_enabled"], true);
    assert_eq!(dj_ok["agy"]["installed_hooks_ok"], true);
    assert_eq!(dj_ok["agy"]["installed_bin_executable"], true);
    assert_eq!(dj_ok["agy"]["tcas_on_path"], true);
}

#[test]
fn plugin_install_codex_and_doctor_checks() {
    let t = T::new();
    let uhome = setup_fake_home(&t);
    let codex_home = t.root.join("isolated_codex_home");
    std::fs::create_dir_all(&codex_home).unwrap();
    std::fs::write(
        codex_home.join("config.toml"),
        "# keep user comment\nmodel = \"gpt-6.1-sol\"\n\n[hooks.state.\"user:custom:stop:0:0\"]\nenabled = true\ntrusted_hash = \"sha256:userhook\"\n",
    )
    .unwrap();

    let bin = t.root.join("mockcodex");
    std::fs::create_dir_all(&bin).unwrap();
    let calls_log = t.root.join("codex_calls.log");
    let mkt_state = t.root.join("codex_mkt_root.txt");

    let mock_codex = format!(
        r#"#!/bin/sh
echo "$@" >> "{calls}"
ch="${{CODEX_HOME:-$HOME/.codex}}"
case "$1" in
  "--version")
    echo "codex-cli 0.166.0"
    exit 0
    ;;
  "plugin")
    case "$2" in
      "marketplace")
        case "$3" in
          "list")
            if [ -f "{mkt_state}" ]; then
              r=$(cat "{mkt_state}")
              printf '{{"marketplaces":[{{"name":"tcas","root":"%s"}}]}}\n' "$r"
            else
              printf '{{"marketplaces":[]}}\n'
            fi
            exit 0
            ;;
          "add")
            printf '%s' "$4" > "{mkt_state}"
            printf '{{"marketplaceName":"tcas","installedRoot":"%s","alreadyAdded":false}}\n' "$4"
            exit 0
            ;;
          "remove")
            rm -f "{mkt_state}"
            printf '{{"marketplaceName":"tcas","installedRoot":null}}\n'
            exit 0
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
        exit 0
        ;;
      "remove")
        rm -rf "$ch/plugins/cache/tcas"
        printf '{{"pluginId":"tcas@tcas","name":"tcas","marketplaceName":"tcas"}}\n'
        exit 0
        ;;
    esac
    ;;
  "app-server")
    exec python3 -c '
import json, os, re, sys
ch = sys.argv[1]
hj_path = os.path.join(ch, "plugins/cache/tcas/tcas/0.1.0/hooks/hooks.json")
with open(hj_path, "r", encoding="utf-8") as f:
    hj = json.load(f)
def snake(s):
    return re.sub(r"(?<!^)(?=[A-Z])", "_", s).lower()
hooks = []
for ev, groups in hj.get("hooks", {{}}).items():
    for mi, g in enumerate(groups):
        for hi, _ in enumerate(g.get("hooks", [])):
            hooks.append({{
                "key": f"tcas@tcas:hooks/hooks.json:{{snake(ev)}}:{{mi}}:{{hi}}",
                "pluginId": "tcas@tcas",
                "currentHash": f"sha256:th_{{snake(ev)}}_{{mi}}_{{hi}}/sha256:tch_bin",
                "trustStatus": "untrusted",
            }})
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
        calls = calls_log.display(),
        mkt_state = mkt_state.display(),
    );
    write_exec(&bin.join("codex"), &mock_codex);
    let path_env = format!("{}:{}", bin.display(), path_with_tcas());

    // Session callers via CODEX_SESSION_ID or CODEX_THREAD_ID are refused with exit code 6.
    for (k, v) in [("CODEX_SESSION_ID", "sess-123"), ("CODEX_THREAD_ID", "thr-456")] {
        let sess_try = t
            .cmd(None, &["plugin", "install", "codex"])
            .env("HOME", &uhome)
            .env("CODEX_HOME", &codex_home)
            .env(k, v)
            .output()
            .unwrap();
        assert_eq!(sess_try.status.code(), Some(6), "{k}={v}");
    }
    assert!(t.pid().is_none());

    // First install -> action = "installed", hooks_trusted = true
    let out1 = t
        .cmd(None, &["--json", "plugin", "install", "codex"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    let j1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(j1["harness"], "codex");
    assert_eq!(j1["action"], "installed");
    assert_eq!(j1["enabled"], true);
    assert_eq!(j1["hooks_trusted"], true);

    let cfg_text = std::fs::read_to_string(codex_home.join("config.toml")).unwrap();
    assert!(cfg_text.contains("# keep user comment"), "{cfg_text}");
    assert!(cfg_text.contains("user:custom:stop:0:0"), "{cfg_text}");
    assert!(cfg_text.contains("tcas@tcas:hooks/hooks.json:pre_tool_use:0:0"), "{cfg_text}");

    let d_ok = t
        .cmd(None, &["--json", "doctor"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    let dj_ok: Value = serde_json::from_slice(&d_ok.stdout).unwrap();
    assert_eq!(dj_ok["codex"]["installed"], true);
    assert_eq!(dj_ok["codex"]["version"], "0.166.0");
    assert_eq!(dj_ok["codex"]["meets_minimum"], true);
    assert_eq!(dj_ok["codex"]["tested"], true);
    assert_eq!(dj_ok["codex"]["plugin_files_ok"], true);
    assert_eq!(dj_ok["codex"]["marketplace_installed"], true);
    assert_eq!(dj_ok["codex"]["plugin_installed"], true);
    assert_eq!(dj_ok["codex"]["plugin_enabled"], true);
    assert_eq!(dj_ok["codex"]["installed_hooks_ok"], true);
    assert_eq!(dj_ok["codex"]["hooks_trusted"], true);
    assert_eq!(dj_ok["codex"]["installed_skills_ok"], true);
    assert_eq!(dj_ok["codex"]["cache_bin_executable"], true);
    assert_eq!(dj_ok["codex"]["tcas_on_path"], true);

    let d_human = t
        .cmd(None, &["doctor"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    let dh = String::from_utf8_lossy(&d_human.stdout);
    assert!(dh.contains("codex      0.166.0 (minimum 0.166.0: ok; tested 0.166.0: yes)"), "{dh}");
    assert!(dh.contains("installed (0.1.0), enabled, hooks trusted"), "{dh}");

    // Drop trust hashes from config.toml -> doctor flags `hooks_trusted = false` and `UNTRUSTED`,
    // then re-running `tcas plugin install codex` restores trust ("updated").
    std::fs::write(
        codex_home.join("config.toml"),
        "[marketplaces.tcas]\nsource_type = \"local\"\nsource = \"/tmp\"\n\n[plugins.\"tcas@tcas\"]\nenabled = true\n",
    )
    .unwrap();
    let d_untrusted = t
        .cmd(None, &["--json", "doctor"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    let dj_un: Value = serde_json::from_slice(&d_untrusted.stdout).unwrap();
    assert_eq!(dj_un["codex"]["plugin_installed"], true);
    assert_eq!(dj_un["codex"]["hooks_trusted"], false);

    let out2 = t
        .cmd(None, &["plugin", "install", "codex"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    assert!(String::from_utf8_lossy(&out2.stdout).contains("updated codex plugin tcas@tcas"));

    let d_restored = t
        .cmd(None, &["--json", "doctor"])
        .env("HOME", &uhome)
        .env("CODEX_HOME", &codex_home)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    let dj_res: Value = serde_json::from_slice(&d_restored.stdout).unwrap();
    assert_eq!(dj_res["codex"]["hooks_trusted"], true);
}

#[test]
fn liveness_sigkill_cleans_up_clean_leases_and_orphans_dirty() {
    let t = T::new();
    std::fs::write(
        t.home.join("config.toml"),
        "[daemon]\nliveness_interval_secs = 1\n[exempt]\nbuiltin = false\n",
    )
    .unwrap();
    let app = t.repo("app", &[("a.txt", "a\n"), ("src/x.ts", "x\n")]);
    t.ok(None, &["workspace", "open", app.to_str().unwrap()]);

    let mut s = S::at(&t, "dead1111-2222", &app);
    s.start("startup");
    // Explicit clean dir lease on src/, implicit dirty edit on a.txt.
    assert_eq!(s.tcas(&["lease", "acquire", "src/", "--brief", "work on src"]).code, 0);
    assert!(!s.edit(&app.join("a.txt"), "dirty\n").denied());

    // Simulate harness SIGKILL (no SessionEnd hook).
    let _ = s.proc.kill();
    let _ = s.proc.wait();

    t.until("liveness cleanup ends dead session", || {
        let sessions = t.ok(None, &["--json", "session", "list", "--all"]).json();
        sessions
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["id"] == s.sid() && x["state"] == "ended")
    });

    // Wait briefly if needed, though end_session already ran in the same liveness tick.
    std::thread::sleep(Duration::from_millis(50));
    let ls = leases(&t);
    assert!(!ls.iter().any(|l| l.1 == "src/"), "clean dir lease must be released: {ls:?}");
    assert!(
        ls.iter().any(|l| l.0 == s.sid() && l.1 == "a.txt" && l.3 == "orphaned"),
        "dirty file lease must become orphaned: {ls:?}"
    );
}
