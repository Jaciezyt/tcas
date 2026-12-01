//! Harness plugins (harness.md sections 1 and 10). The files are built into
//! the program and written under `~/.tcas/plugins/` on demand, so the plugin
//! always matches the installed `tcas`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tcas_core::proto::code;
use tcas_sys::home::{Home, user_home};

use crate::Ctx;
use crate::client::{self, Client};

struct File {
    path: &'static str,
    text: &'static str,
    exec: bool,
}

const CLAUDE: &[File] = &[
    File {
        path: ".claude-plugin/plugin.json",
        text: include_str!("../../../plugins/claude/.claude-plugin/plugin.json"),
        exec: false,
    },
    File { path: "hooks/hooks.json", text: include_str!("../../../plugins/claude/hooks/hooks.json"), exec: false },
    File { path: "skills/tcas/SKILL.md", text: include_str!("../../../plugins/claude/skills/tcas/SKILL.md"), exec: false },
    File { path: "bin/tcas", text: include_str!("../../../plugins/claude/bin/tcas"), exec: true },
];

const AGY: &[File] = &[
    File { path: "plugin.json", text: include_str!("../../../plugins/agy/plugin.json"), exec: false },
    File { path: "hooks.json", text: include_str!("../../../plugins/agy/hooks.json"), exec: false },
    File { path: "skills/tcas/SKILL.md", text: include_str!("../../../plugins/agy/skills/tcas/SKILL.md"), exec: false },
    File { path: "bin/tcas", text: include_str!("../../../plugins/agy/bin/tcas"), exec: true },
];

const CODEX: &[File] = &[
    File {
        path: ".codex-plugin/plugin.json",
        text: include_str!("../../../plugins/codex/.codex-plugin/plugin.json"),
        exec: false,
    },
    File { path: "hooks/hooks.json", text: include_str!("../../../plugins/codex/hooks/hooks.json"), exec: false },
    File { path: "skills/tcas/SKILL.md", text: include_str!("../../../plugins/codex/skills/tcas/SKILL.md"), exec: false },
    File { path: "bin/tcas", text: include_str!("../../../plugins/codex/bin/tcas"), exec: true },
];

fn spec(harness: &str) -> Option<(&'static str, &'static [File])> {
    match harness {
        "claude" => Some(("claude", CLAUDE)),
        // Named `tcas` so `agy plugin install ~/.tcas/plugins/tcas` installs it
        // under plugin ID `tcas` (harness.md section 10).
        "agy" => Some(("tcas", AGY)),
        "codex" => Some(("codex", CODEX)),
        _ => None,
    }
}

pub fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0).unwrap_or(false)
}

/// Resolves the active Codex home directory (`$CODEX_HOME`, else `~/.codex`).
pub fn codex_home_dir(uhome: Option<&Path>) -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("CODEX_HOME") {
        let s = raw.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            if trimmed == "~" {
                return uhome.map(Path::to_path_buf);
            }
            if let Some(rest) = trimmed.strip_prefix("~/") {
                return uhome.map(|h| h.join(rest));
            }
            return Some(PathBuf::from(trimmed));
        }
    }
    uhome.map(|h| h.join(".codex"))
}

fn write_files_into(dir: &Path, list: &[File]) -> Result<(), String> {
    let me = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    for f in list {
        let p = dir.join(f.path);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let mut text = f.text.to_string();
        if f.path == "bin/tcas"
            && let Some(me) = &me
        {
            let q = tcas_core::pathfmt::shell_quote(&me.to_string_lossy());
            text = text.replace("TCAS_BUILT=\"\"", &format!("TCAS_BUILT={q}"));
        }
        write_if_changed(&p, &text)?;
        if f.exec {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("{}: {e}", p.display()))?;
        }
    }
    Ok(())
}

/// Writes the plugin for `harness` under the tcas home and returns its directory.
pub fn write(home: &Home, harness: &str) -> Result<PathBuf, String> {
    let (subdir, list) =
        spec(harness).ok_or_else(|| format!("unknown harness {harness:?} (known: claude, agy, codex)"))?;
    home.ensure().map_err(|e| format!("{}: {e}", home.dir.display()))?;
    let dir = home.plugins_dir().join(subdir);
    write_files_into(&dir, list)?;
    Ok(dir)
}

fn write_if_changed(p: &Path, text: &str) -> Result<(), String> {
    if std::fs::read_to_string(p).is_ok_and(|t| t == text) {
        return Ok(());
    }
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let tmp = p.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, text)
        .and_then(|_| std::fs::rename(&tmp, p))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", p.display())
        })
}

pub fn path(harness: &str, json: bool) -> i32 {
    match write(&Home::from_env(), harness) {
        Ok(dir) => {
            if json {
                crate::print_json(&serde_json::json!({ "harness": harness, "path": dir }));
            } else {
                println!("{}", dir.display());
            }
            0
        }
        Err(e) => {
            if json {
                crate::print_json(&serde_json::json!({ "ok": false, "error": { "code": "bad_request", "message": e } }));
            } else {
                eprintln!("tcas: {e}");
            }
            1
        }
    }
}

pub struct ClaudePluginState {
    pub plugin_dir: PathBuf,
    pub plugin_files_ok: bool,
    pub marketplace_installed: bool,
    pub plugin_installed: bool,
    pub plugin_enabled: bool,
    pub installed_version: Option<String>,
    pub cache_bin_executable: Option<bool>,
}

pub struct AgyPluginState {
    pub plugin_dir: PathBuf,
    pub plugin_files_ok: bool,
    pub installed_dir: Option<PathBuf>,
    pub plugin_installed: bool,
    pub plugin_enabled: bool,
    pub installed_version: Option<String>,
    pub installed_hooks_ok: Option<bool>,
    pub installed_bin_executable: Option<bool>,
}

pub struct CodexPluginState {
    pub codex_home: PathBuf,
    pub plugin_dir: PathBuf,
    pub plugin_files_ok: bool,
    pub marketplace_installed: bool,
    pub plugin_installed: bool,
    pub plugin_enabled: bool,
    pub installed_version: Option<String>,
    pub installed_hooks_ok: Option<bool>,
    pub hooks_trusted: Option<bool>,
    pub installed_skills_ok: Option<bool>,
    pub cache_bin_executable: Option<bool>,
}

fn read_json(p: &Path) -> Option<Value> {
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok())
}

pub fn claude_state(home: &Home) -> ClaudePluginState {
    claude_state_at(home, user_home().as_deref())
}

fn claude_state_at(home: &Home, uhome: Option<&Path>) -> ClaudePluginState {
    let plugin_dir = home.plugins_dir().join("claude");
    let plugin_files_ok = CLAUDE.iter().all(|f| {
        let p = plugin_dir.join(f.path);
        p.is_file() && (!f.exec || is_executable(&p))
    });
    let claude_dir = uhome.map(|h| h.join(".claude"));
    let settings = claude_dir.as_ref().and_then(|d| read_json(&d.join("settings.json")));
    let known_mkts = claude_dir.as_ref().and_then(|d| read_json(&d.join("plugins/known_marketplaces.json")));
    let installed_file = claude_dir.as_ref().and_then(|d| read_json(&d.join("plugins/installed_plugins.json")));

    let marketplace_installed = settings
        .as_ref()
        .and_then(|v| v.get("extraKnownMarketplaces"))
        .and_then(|v| v.get("tcas"))
        .is_some()
        || known_mkts.as_ref().and_then(|v| v.get("tcas")).is_some();

    let entry = installed_file
        .as_ref()
        .and_then(|v| v.get("plugins"))
        .and_then(|v| v.get("tcas@tcas"))
        .and_then(Value::as_array)
        .and_then(|a| a.first());

    let plugin_installed = entry.is_some();
    let installed_version = entry.and_then(|e| e.get("version")).and_then(Value::as_str).map(str::to_string);
    let cache_bin_executable = entry
        .and_then(|e| e.get("installPath"))
        .and_then(Value::as_str)
        .map(|p| is_executable(&Path::new(p).join("bin/tcas")));

    let plugin_enabled = settings
        .as_ref()
        .and_then(|v| v.get("enabledPlugins"))
        .and_then(|v| v.get("tcas@tcas"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    ClaudePluginState {
        plugin_dir,
        plugin_files_ok,
        marketplace_installed,
        plugin_installed,
        plugin_enabled,
        installed_version,
        cache_bin_executable,
    }
}

pub fn agy_state(home: &Home) -> AgyPluginState {
    agy_state_at(home, user_home().as_deref())
}

fn agy_state_at(home: &Home, uhome: Option<&Path>) -> AgyPluginState {
    let plugin_dir = home.plugins_dir().join("tcas");
    let plugin_files_ok = AGY.iter().all(|f| {
        let p = plugin_dir.join(f.path);
        p.is_file() && (!f.exec || is_executable(&p))
    });
    let cfg_dir = uhome.map(|h| h.join(".gemini/config"));
    let installed_dir = cfg_dir.as_ref().map(|d| d.join("plugins/tcas"));
    let manifest = installed_dir.as_ref().and_then(|d| read_json(&d.join("plugin.json")));
    let plugin_installed = manifest.is_some();
    let installed_version = manifest.as_ref().and_then(|m| m.get("version")).and_then(Value::as_str).map(str::to_string);
    let installed_hooks_ok = if plugin_installed {
        installed_dir.as_ref().map(|d| d.join("hooks.json").is_file())
    } else {
        None
    };
    let installed_bin_executable = if plugin_installed {
        installed_dir.as_ref().map(|d| is_executable(&d.join("bin/tcas")))
    } else {
        None
    };

    let config_json = cfg_dir.as_ref().and_then(|d| read_json(&d.join("config.json")));
    let default_enabled = !manifest
        .as_ref()
        .and_then(|m| m.get("disabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let plugin_enabled = if plugin_installed {
        config_json
            .as_ref()
            .and_then(|c| c.get("plugins"))
            .and_then(|p| p.get("tcas"))
            .and_then(|t| t.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(default_enabled)
    } else {
        false
    };

    AgyPluginState {
        plugin_dir,
        plugin_files_ok,
        installed_dir,
        plugin_installed,
        plugin_enabled,
        installed_version,
        installed_hooks_ok,
        installed_bin_executable,
    }
}

fn find_codex_cached_plugin_dir(codex_dir: &Path) -> Option<PathBuf> {
    let base = codex_dir.join("plugins/cache/tcas/tcas");
    let exact = base.join(env!("CARGO_PKG_VERSION"));
    if exact.join(".codex-plugin/plugin.json").is_file() {
        return Some(exact);
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&base)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join(".codex-plugin/plugin.json").is_file())
        .collect();
    dirs.sort();
    dirs.pop()
}

pub fn codex_state(home: &Home) -> CodexPluginState {
    let ch = codex_home_dir(user_home().as_deref());
    codex_state_at(home, ch.as_deref())
}

fn codex_state_at(home: &Home, codex_dir: Option<&Path>) -> CodexPluginState {
    let plugin_dir = home.plugins_dir().join("codex");
    let plugin_files_ok = CODEX.iter().all(|f| {
        let p = plugin_dir.join(f.path);
        p.is_file() && (!f.exec || is_executable(&p))
    });
    let codex_home_path = codex_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("~/.codex"));

    let cached_dir = codex_dir.and_then(find_codex_cached_plugin_dir);
    let manifest = cached_dir
        .as_ref()
        .and_then(|d| read_json(&d.join(".codex-plugin/plugin.json")));
    let hooks_manifest = cached_dir
        .as_ref()
        .and_then(|d| read_json(&d.join("hooks/hooks.json")));
    let expected_keys = hooks_manifest
        .as_ref()
        .map(tcasd::codex_cfg::expected_plugin_hook_keys)
        .unwrap_or_default();

    let cfg_text = codex_dir
        .and_then(|d| std::fs::read_to_string(d.join("config.toml")).ok())
        .unwrap_or_default();
    let cfg_st = tcasd::codex_cfg::inspect(&cfg_text, &expected_keys);

    let plugin_installed = manifest.is_some();
    let installed_version = manifest
        .as_ref()
        .and_then(|m| m.get("version"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let plugin_enabled = plugin_installed && cfg_st.plugin_enabled.unwrap_or(false);

    let (installed_hooks_ok, hooks_trusted, installed_skills_ok, cache_bin_executable) = if plugin_installed {
        let hooks_ok = hooks_manifest.is_some() && !expected_keys.is_empty();
        let trusted = hooks_ok && cfg_st.all_hooks_trusted == Some(true);
        let skills_ok = cached_dir
            .as_ref()
            .is_some_and(|d| d.join("skills/tcas/SKILL.md").is_file());
        let bin_exec = cached_dir
            .as_ref()
            .is_some_and(|d| is_executable(&d.join("bin/tcas")));
        (Some(hooks_ok), Some(trusted), Some(skills_ok), Some(bin_exec))
    } else {
        (None, None, None, None)
    };

    CodexPluginState {
        codex_home: codex_home_path,
        plugin_dir,
        plugin_files_ok,
        marketplace_installed: cfg_st.marketplace_installed,
        plugin_installed,
        plugin_enabled,
        installed_version,
        installed_hooks_ok,
        hooks_trusted,
        installed_skills_ok,
        cache_bin_executable,
    }
}

pub fn warn_if_missing(home: &Home) {
    let uhome = user_home();
    let has_claude = uhome.as_ref().is_some_and(|h| h.join(".claude").is_dir())
        || Command::new("claude")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
    if has_claude {
        let st = claude_state(home);
        if !st.plugin_installed {
            println!("note: Claude Code plugin tcas is not installed. Run: tcas plugin install claude");
        } else if !st.plugin_enabled {
            println!("note: Claude Code plugin tcas is installed but disabled. Run: tcas plugin install claude");
        }
    }

    let has_agy = uhome.as_ref().is_some_and(|h| h.join(".gemini").is_dir())
        || Command::new("agy")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
    if has_agy {
        let st = agy_state(home);
        if !st.plugin_installed {
            println!("note: AGY plugin tcas is not installed. Run: tcas plugin install agy");
        } else if !st.plugin_enabled {
            println!("note: AGY plugin tcas is installed but disabled. Run: tcas plugin install agy");
        }
    }

    let ch = codex_home_dir(uhome.as_deref());
    let has_codex = ch.as_ref().is_some_and(|d| d.is_dir())
        || Command::new("codex")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
    if has_codex {
        let st = codex_state_at(home, ch.as_deref());
        if !st.plugin_installed {
            println!("note: Codex plugin tcas is not installed. Run: tcas plugin install codex");
        } else if !st.plugin_enabled {
            println!("note: Codex plugin tcas is installed but disabled. Run: tcas plugin install codex");
        } else if st.hooks_trusted == Some(false) {
            println!("note: Codex plugin tcas hooks are untrusted. Run: tcas plugin install codex");
        }
    }
}

fn check_user_only(x: &Ctx, subcmd: &str) -> Result<(), i32> {
    let msg = format!("tcas plugin {subcmd} is only for the user. This is for the user to do: tell them what you need.");
    if client::session_from_env().is_some() {
        return Err(x.fail(code::USER_ONLY, &msg));
    }
    if let Ok(mut s) = x.c.connect()
        && Client::send(&mut s, &x.c.request("whoami", json!({}))).is_ok()
        && let Ok(Some(r)) = Client::receive(&s)
        && r.ok
        && r.result.as_ref().and_then(|v| v["user"].as_bool()) == Some(false)
    {
        return Err(x.fail(code::USER_ONLY, &msg));
    }
    Ok(())
}

fn run_cli(prog: &str, args: &[&str]) -> Result<String, String> {
    run_cli_env(prog, args, &[])
}

fn run_cli_env(prog: &str, args: &[&str], envs: &[(&str, &Path)]) -> Result<String, String> {
    let mut cmd = Command::new(prog);
    cmd.args(args).stdin(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("{prog} CLI not found on PATH")
        } else {
            format!("cannot run {prog}: {e}")
        }
    })?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        let detail = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
        return Err(format!("{prog} {} failed: {detail}", args.join(" ")));
    }
    Ok(stdout)
}

fn same_dir(a: &Path, b: &str) -> bool {
    let pb = Path::new(b);
    match (std::fs::canonicalize(a), std::fs::canonicalize(pb)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == pb,
    }
}

fn write_marketplace_manifest(mkt_dir: &Path) -> Result<(), String> {
    let meta = mkt_dir.join(".claude-plugin");
    std::fs::create_dir_all(&meta).map_err(|e| format!("{}: {e}", meta.display()))?;
    let manifest = json!({
        "name": "tcas",
        "owner": { "name": "tcas" },
        "plugins": [
            {
                "name": "tcas",
                "description": "Leases on files and directories, so several Claude Code sessions can share a checkout without overwriting each other's work.",
                "version": env!("CARGO_PKG_VERSION"),
                "source": "./claude"
            }
        ]
    });
    let text = format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap());
    write_if_changed(&meta.join("marketplace.json"), &text)
}

fn write_codex_marketplace(home: &Home) -> Result<PathBuf, String> {
    home.ensure().map_err(|e| format!("{}: {e}", home.dir.display()))?;
    let mkt_dir = home.plugins_dir().join("codex-marketplace");
    let meta_dir = mkt_dir.join(".agents/plugins");
    std::fs::create_dir_all(&meta_dir).map_err(|e| format!("{}: {e}", meta_dir.display()))?;
    let manifest = json!({
        "name": "tcas",
        "interface": { "displayName": "TCAS" },
        "plugins": [
            {
                "name": "tcas",
                "source": { "source": "local", "path": "./plugins/tcas" },
                "policy": { "installation": "AVAILABLE", "authentication": "ON_INSTALL" },
                "category": "Productivity"
            }
        ]
    });
    let text = format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap());
    write_if_changed(&meta_dir.join("marketplace.json"), &text)?;
    write_files_into(&mkt_dir.join("plugins/tcas"), CODEX)?;
    Ok(mkt_dir)
}

pub fn install(x: &Ctx, harness: &str) -> Result<i32, i32> {
    check_user_only(x, "install")?;
    match harness {
        "claude" => install_claude(x),
        "agy" => install_agy(x),
        "codex" => install_codex(x),
        _ => Err(x.fail(code::BAD_REQUEST, &format!("unknown harness {harness:?} (known: claude, agy, codex)"))),
    }
}

pub fn uninstall(x: &Ctx, harness: &str) -> Result<i32, i32> {
    check_user_only(x, "uninstall")?;
    let uhome = user_home();
    match harness {
        "claude" => {
            let rep = uninstall_claude_impl(&x.c.home, uhome.as_deref(), true);
            emit_uninstall_single(x, &rep);
            Ok(0)
        }
        "agy" => {
            let rep = uninstall_agy_impl(&x.c.home, uhome.as_deref(), true);
            emit_uninstall_single(x, &rep);
            Ok(0)
        }
        "codex" => {
            let ch = codex_home_dir(uhome.as_deref());
            let rep = uninstall_codex_impl(&x.c.home, ch.as_deref(), true);
            emit_uninstall_single(x, &rep);
            Ok(0)
        }
        "all" => {
            let ch = codex_home_dir(uhome.as_deref());
            let claude_rep = uninstall_claude_impl(&x.c.home, uhome.as_deref(), true);
            let agy_rep = uninstall_agy_impl(&x.c.home, uhome.as_deref(), true);
            let codex_rep = uninstall_codex_impl(&x.c.home, ch.as_deref(), true);
            if x.json {
                crate::print_json(&json!({
                    "ok": true,
                    "harness": "all",
                    "results": [
                        claude_rep.to_json(),
                        agy_rep.to_json(),
                        codex_rep.to_json(),
                    ],
                }));
            } else {
                print_uninstall_human(x, &claude_rep);
                print_uninstall_human(x, &agy_rep);
                print_uninstall_human(x, &codex_rep);
            }
            Ok(0)
        }
        _ => Err(x.fail(code::BAD_REQUEST, &format!("unknown harness {harness:?} (known: claude, agy, codex, all)"))),
    }
}

fn install_claude(x: &Ctx) -> Result<i32, i32> {
    let plugin_dir = write(&x.c.home, "claude").map_err(|e| x.fail(code::INTERNAL, &e))?;
    let mkt_dir = x.c.home.plugins_dir();
    write_marketplace_manifest(&mkt_dir).map_err(|e| x.fail(code::INTERNAL, &e))?;
    let mkt_str = mkt_dir.to_string_lossy().into_owned();

    let mlist_raw = run_cli("claude", &["plugin", "marketplace", "list", "--json"]).map_err(|e| x.fail(code::REFUSED, &e))?;
    let mlist: Value = serde_json::from_str(&mlist_raw).unwrap_or(Value::Array(vec![]));
    let existing_mkt = mlist.as_array().and_then(|a| a.iter().find(|m| m["name"] == "tcas"));
    match existing_mkt {
        Some(m) => {
            let loc = m["path"].as_str().or_else(|| m["installLocation"].as_str()).unwrap_or("");
            if same_dir(&mkt_dir, loc) {
                run_cli("claude", &["plugin", "marketplace", "update", "tcas"]).map_err(|e| x.fail(code::REFUSED, &e))?;
            } else {
                run_cli("claude", &["plugin", "marketplace", "remove", "tcas"]).map_err(|e| x.fail(code::REFUSED, &e))?;
                run_cli("claude", &["plugin", "marketplace", "add", &mkt_str]).map_err(|e| x.fail(code::REFUSED, &e))?;
            }
        }
        None => {
            run_cli("claude", &["plugin", "marketplace", "add", &mkt_str]).map_err(|e| x.fail(code::REFUSED, &e))?;
        }
    }

    let plist_raw = run_cli("claude", &["plugin", "list", "--json"]).map_err(|e| x.fail(code::REFUSED, &e))?;
    let plist: Value = serde_json::from_str(&plist_raw).unwrap_or(Value::Array(vec![]));
    let existing_plugin = plist.as_array().and_then(|a| a.iter().find(|p| p["id"] == "tcas@tcas"));
    let action = match existing_plugin {
        Some(_) => {
            run_cli("claude", &["plugin", "update", "tcas@tcas"]).map_err(|e| x.fail(code::REFUSED, &e))?;
            "updated"
        }
        None => {
            run_cli("claude", &["plugin", "install", "tcas@tcas"]).map_err(|e| x.fail(code::REFUSED, &e))?;
            "installed"
        }
    };

    let plist_after_raw = run_cli("claude", &["plugin", "list", "--json"]).map_err(|e| x.fail(code::REFUSED, &e))?;
    let plist_after: Value = serde_json::from_str(&plist_after_raw).unwrap_or(Value::Array(vec![]));
    let disabled = plist_after
        .as_array()
        .and_then(|a| a.iter().find(|p| p["id"] == "tcas@tcas"))
        .and_then(|p| p["enabled"].as_bool())
        == Some(false);
    if disabled {
        run_cli("claude", &["plugin", "enable", "tcas@tcas"]).map_err(|e| x.fail(code::REFUSED, &e))?;
    }

    if x.json {
        crate::print_json(&json!({
            "harness": "claude",
            "plugin_dir": plugin_dir,
            "marketplace_dir": mkt_dir,
            "action": action,
            "enabled": true,
        }));
    } else {
        println!("{action} claude plugin tcas@tcas (marketplace {}).", x.o.tilde(&mkt_str));
        println!("Restart any running Claude Code sessions to apply.");
    }
    Ok(0)
}

fn install_agy(x: &Ctx) -> Result<i32, i32> {
    let plugin_dir = write(&x.c.home, "agy").map_err(|e| x.fail(code::INTERNAL, &e))?;
    let dir_str = plugin_dir.to_string_lossy().into_owned();
    let was_installed = agy_state(&x.c.home).plugin_installed;

    if let Err(e) = run_cli("agy", &["plugin", "install", &dir_str]) {
        if was_installed {
            let _ = run_cli("agy", &["plugin", "uninstall", "tcas"]);
            run_cli("agy", &["plugin", "install", &dir_str]).map_err(|e2| x.fail(code::REFUSED, &e2))?;
        } else {
            return Err(x.fail(code::REFUSED, &e));
        }
    }

    let st = agy_state(&x.c.home);
    if let Some(inst_dir) = &st.installed_dir {
        let bin = inst_dir.join("bin/tcas");
        if bin.is_file() && !is_executable(&bin) {
            let _ = std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755));
        }
    }
    if !st.plugin_enabled {
        run_cli("agy", &["plugin", "enable", "tcas"]).map_err(|e| x.fail(code::REFUSED, &e))?;
    }

    let action = if was_installed { "updated" } else { "installed" };
    if x.json {
        crate::print_json(&json!({
            "harness": "agy",
            "plugin_dir": plugin_dir,
            "installed_dir": st.installed_dir,
            "action": action,
            "enabled": true,
        }));
    } else {
        println!("{action} agy plugin tcas (from {}).", x.o.tilde(&dir_str));
        println!("Restart any running AGY sessions to apply.");
    }
    Ok(0)
}

fn query_codex_hook_trust_entries(
    cwd: &Path,
    codex_dir: &Path,
) -> Result<Vec<tcasd::codex_cfg::HookTrustEntry>, String> {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::mpsc;
    use std::time::Duration;

    let rpc_cwd = if cwd.is_dir() { cwd } else { codex_dir };
    let mut child = Command::new("codex")
        .arg("app-server")
        .current_dir(rpc_cwd)
        .env("CODEX_HOME", codex_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "codex CLI not found on PATH".to_string()
            } else {
                format!("cannot run codex app-server: {e}")
            }
        })?;

    let mut child_stdin = child.stdin.take().ok_or_else(|| "cannot open codex app-server stdin".to_string())?;
    let child_stdout = child.stdout.take().ok_or_else(|| "cannot open codex app-server stdout".to_string())?;

    let (tx, rx) = mpsc::channel::<Result<Value, String>>();
    std::thread::spawn(move || {
        let reader = BufReader::new(child_stdout);
        for line in reader.lines() {
            let Ok(l) = line else {
                break;
            };
            if l.trim().is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_str::<Value>(&l)
                && msg.get("id").and_then(Value::as_i64) == Some(2)
            {
                let _ = tx.send(Ok(msg));
                return;
            }
        }
        let _ = tx.send(Err("codex app-server closed stdout before answering hooks/list".into()));
    });

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "clientInfo": { "name": "tcas", "version": env!("CARGO_PKG_VERSION") } }
    });
    let init_notif = json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    });
    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "hooks/list",
        "params": { "cwds": [rpc_cwd] }
    });
    for req in [&init_req, &init_notif, &list_req] {
        let line = format!("{}\n", serde_json::to_string(req).unwrap());
        if let Err(e) = child_stdin.write_all(line.as_bytes()).and_then(|()| child_stdin.flush()) {
            drop(child_stdin);
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("failed writing to codex app-server: {e}"));
        }
    }

    let reply = rx.recv_timeout(Duration::from_secs(10));
    drop(child_stdin);
    let _ = child.kill();
    let _ = child.wait();

    let msg = match reply {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("timed out waiting for codex app-server hooks/list".into()),
    };

    if let Some(err) = msg.get("error") {
        return Err(format!("codex app-server hooks/list returned error: {err}"));
    }

    let mut entries: Vec<tcasd::codex_cfg::HookTrustEntry> = Vec::new();
    if let Some(data_arr) = msg.get("result").and_then(|r| r.get("data")).and_then(Value::as_array) {
        for item in data_arr {
            let Some(hooks) = item.get("hooks").and_then(Value::as_array) else {
                continue;
            };
            for h in hooks {
                let Some(key) = h.get("key").and_then(Value::as_str) else {
                    continue;
                };
                let is_tcas = h.get("pluginId").and_then(Value::as_str) == Some("tcas@tcas")
                    || key.starts_with("tcas@tcas:");
                if !is_tcas {
                    continue;
                }
                let Some(hash) = h.get("currentHash").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if !entries.iter().any(|e| e.key == key) {
                    entries.push(tcasd::codex_cfg::HookTrustEntry {
                        key: key.to_string(),
                        current_hash: hash.to_string(),
                    });
                }
            }
        }
    }

    if entries.is_empty() {
        return Err("codex app-server hooks/list returned no tcas@tcas plugin hooks".into());
    }
    Ok(entries)
}

fn install_codex(x: &Ctx) -> Result<i32, i32> {
    let codex_dir = codex_home_dir(user_home().as_deref())
        .ok_or_else(|| x.fail(code::INTERNAL, "cannot determine CODEX_HOME or HOME directory"))?;
    std::fs::create_dir_all(&codex_dir)
        .map_err(|e| x.fail(code::INTERNAL, &format!("{}: {e}", codex_dir.display())))?;

    let plugin_dir = write(&x.c.home, "codex").map_err(|e| x.fail(code::INTERNAL, &e))?;
    let mkt_dir = write_codex_marketplace(&x.c.home).map_err(|e| x.fail(code::INTERNAL, &e))?;
    let mkt_str = mkt_dir.to_string_lossy().into_owned();
    let envs = [("CODEX_HOME", codex_dir.as_path())];

    let was_installed = codex_state_at(&x.c.home, Some(&codex_dir)).plugin_installed;

    if let Ok(mlist_raw) = run_cli_env("codex", &["plugin", "marketplace", "list", "--json"], &envs)
        && let Ok(mlist) = serde_json::from_str::<Value>(&mlist_raw)
        && let Some(existing) = mlist
            .get("marketplaces")
            .and_then(Value::as_array)
            .and_then(|a| a.iter().find(|m| m.get("name").and_then(Value::as_str) == Some("tcas")))
    {
        let root = existing.get("root").and_then(Value::as_str).unwrap_or("");
        if !root.is_empty() && !same_dir(&mkt_dir, root) {
            let _ = run_cli_env("codex", &["plugin", "marketplace", "remove", "tcas", "--json"], &envs);
        }
    }

    run_cli_env("codex", &["plugin", "marketplace", "add", &mkt_str, "--json"], &envs)
        .map_err(|e| x.fail(code::REFUSED, &e))?;

    if was_installed {
        let _ = run_cli_env("codex", &["plugin", "remove", "tcas@tcas", "--json"], &envs);
    }

    let add_raw = run_cli_env("codex", &["plugin", "add", "tcas@tcas", "--json"], &envs)
        .map_err(|e| x.fail(code::REFUSED, &e))?;
    if let Ok(info) = serde_json::from_str::<Value>(&add_raw)
        && let Some(inst_path) = info.get("installedPath").and_then(Value::as_str)
    {
        let bin = Path::new(inst_path).join("bin/tcas");
        if bin.is_file() && !is_executable(&bin) {
            let _ = std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755));
        }
    }

    // Ensure `[plugins."tcas@tcas"] enabled = true` before querying `hooks/list`
    // in case a prior config had `enabled = false`.
    let cfg_path = codex_dir.join("config.toml");
    let existing_cfg = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    let pre_cfg = tcasd::codex_cfg::apply_install_state(&existing_cfg, &mkt_str, &[])
        .map_err(|e| x.fail(code::INTERNAL, &format!("{}: {e}", cfg_path.display())))?;
    write_if_changed(&cfg_path, &pre_cfg).map_err(|e| x.fail(code::INTERNAL, &e))?;

    let trust_entries =
        query_codex_hook_trust_entries(&x.c.cwd, &codex_dir).map_err(|e| x.fail(code::REFUSED, &e))?;

    let refreshed_cfg = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    let final_cfg = tcasd::codex_cfg::apply_install_state(&refreshed_cfg, &mkt_str, &trust_entries)
        .map_err(|e| x.fail(code::INTERNAL, &format!("{}: {e}", cfg_path.display())))?;
    write_if_changed(&cfg_path, &final_cfg).map_err(|e| x.fail(code::INTERNAL, &e))?;

    let action = if was_installed { "updated" } else { "installed" };
    if x.json {
        crate::print_json(&json!({
            "harness": "codex",
            "codex_home": codex_dir,
            "plugin_dir": plugin_dir,
            "marketplace_dir": mkt_dir,
            "action": action,
            "enabled": true,
            "hooks_trusted": true,
        }));
    } else {
        println!("{action} codex plugin tcas@tcas (marketplace {}).", x.o.tilde(&mkt_str));
        println!("Restart any running Codex sessions to apply.");
    }
    Ok(0)
}

#[derive(Debug, Clone)]
struct UninstallReport {
    harness: &'static str,
    action: &'static str,
    cli_available: bool,
    cli_uninstalled: bool,
    removed_paths: Vec<String>,
    updated_configs: Vec<String>,
    warnings: Vec<String>,
}

impl UninstallReport {
    fn to_json(&self) -> Value {
        json!({
            "ok": true,
            "harness": self.harness,
            "action": self.action,
            "cli_available": self.cli_available,
            "cli_uninstalled": self.cli_uninstalled,
            "removed_paths": self.removed_paths,
            "updated_configs": self.updated_configs,
            "warnings": self.warnings,
        })
    }
}

enum CliTry {
    Success,
    NotFound,
    Failed,
}

fn try_cli(prog: &str, args: &[&str]) -> CliTry {
    try_cli_env(prog, args, &[])
}

fn try_cli_env(prog: &str, args: &[&str], envs: &[(&str, &Path)]) -> CliTry {
    let mut cmd = Command::new(prog);
    cmd.args(args).stdin(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => CliTry::Success,
        Ok(_) => CliTry::Failed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CliTry::NotFound,
        Err(_) => CliTry::Failed,
    }
}

fn remove_path_if_exists(p: &Path, removed: &mut Vec<String>, warnings: &mut Vec<String>) {
    let meta = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warnings.push(format!("{}: {e}", p.display()));
            return;
        }
    };
    let res = if meta.file_type().is_symlink() || meta.is_file() {
        std::fs::remove_file(p)
    } else if meta.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        Ok(())
    };
    match res {
        Ok(()) => removed.push(p.to_string_lossy().into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warnings.push(format!("{}: {e}", p.display())),
    }
}

fn edit_json_file(
    path: &Path,
    updated: &mut Vec<String>,
    warnings: &mut Vec<String>,
    mutate: impl FnOnce(&mut Value) -> bool,
) {
    let raw = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warnings.push(format!("{}: {e}", path.display()));
            return;
        }
    };
    let mut val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            warnings.push(format!("{}: skipped invalid JSON ({e})", path.display()));
            return;
        }
    };
    if !mutate(&mut val) {
        return;
    }
    let formatted = match serde_json::to_string_pretty(&val) {
        Ok(s) => format!("{s}\n"),
        Err(e) => {
            warnings.push(format!("{}: {e}", path.display()));
            return;
        }
    };
    match write_if_changed(path, &formatted) {
        Ok(()) => updated.push(path.to_string_lossy().into_owned()),
        Err(e) => warnings.push(e),
    }
}

fn clean_claude_installed_plugins_value(v: &mut Value) -> bool {
    let mut changed = false;
    match v {
        Value::Object(map) => {
            if map.remove("tcas@tcas").is_some() {
                changed = true;
            }
            if let Some(plugins) = map.get_mut("plugins") {
                match plugins {
                    Value::Object(pmap) => {
                        if pmap.remove("tcas@tcas").is_some() {
                            changed = true;
                        }
                        if pmap.remove("tcas").is_some() {
                            changed = true;
                        }
                    }
                    Value::Array(arr) => {
                        let before = arr.len();
                        arr.retain(|item| {
                            let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                            let mkt = item.get("marketplace").and_then(Value::as_str).unwrap_or("");
                            id != "tcas@tcas" && id != "tcas" && !(name == "tcas" && mkt == "tcas")
                        });
                        if arr.len() != before {
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Array(arr) => {
            let before = arr.len();
            arr.retain(|item| {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let mkt = item.get("marketplace").and_then(Value::as_str).unwrap_or("");
                id != "tcas@tcas" && id != "tcas" && !(name == "tcas" && mkt == "tcas")
            });
            if arr.len() != before {
                changed = true;
            }
        }
        _ => {}
    }
    changed
}

fn clean_claude_known_marketplaces_value(v: &mut Value) -> bool {
    let mut changed = false;
    match v {
        Value::Object(map) => {
            if map.remove("tcas").is_some() {
                changed = true;
            }
            if let Some(mkts) = map.get_mut("marketplaces") {
                match mkts {
                    Value::Object(mmap) => {
                        if mmap.remove("tcas").is_some() {
                            changed = true;
                        }
                    }
                    Value::Array(arr) => {
                        let before = arr.len();
                        arr.retain(|item| item.get("name").and_then(Value::as_str) != Some("tcas"));
                        if arr.len() != before {
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Array(arr) => {
            let before = arr.len();
            arr.retain(|item| item.get("name").and_then(Value::as_str) != Some("tcas"));
            if arr.len() != before {
                changed = true;
            }
        }
        _ => {}
    }
    changed
}

fn clean_claude_settings_value(v: &mut Value) -> bool {
    let Some(map) = v.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(Value::Object(mkts)) = map.get_mut("extraKnownMarketplaces") {
        if mkts.remove("tcas").is_some() {
            changed = true;
        }
        if mkts.remove("tcas@tcas").is_some() {
            changed = true;
        }
    }
    if let Some(enabled) = map.get_mut("enabledPlugins") {
        match enabled {
            Value::Object(emap) => {
                if emap.remove("tcas@tcas").is_some() {
                    changed = true;
                }
                if emap.remove("tcas").is_some() {
                    changed = true;
                }
            }
            Value::Array(arr) => {
                let before = arr.len();
                arr.retain(|item| {
                    let s = item.as_str().unwrap_or("");
                    s != "tcas@tcas" && s != "tcas"
                });
                if arr.len() != before {
                    changed = true;
                }
            }
            _ => {}
        }
    }
    changed
}

fn clean_agy_config_value(v: &mut Value) -> bool {
    let Some(map) = v.as_object_mut() else {
        return false;
    };
    if let Some(Value::Object(plugins)) = map.get_mut("plugins")
        && plugins.remove("tcas").is_some()
    {
        return true;
    }
    false
}

fn uninstall_claude_impl(home: &Home, uhome: Option<&Path>, invoke_cli: bool) -> UninstallReport {
    let st_before = claude_state_at(home, uhome);
    let was_present = st_before.plugin_files_ok
        || st_before.marketplace_installed
        || st_before.plugin_installed
        || st_before.plugin_enabled
        || home.plugins_dir().join("claude").exists()
        || home.plugins_dir().join(".claude-plugin").exists()
        || uhome.is_some_and(|h| {
            h.join(".claude/plugins/cache/tcas").exists() || h.join(".claude/plugins/marketplaces/tcas").exists()
        });

    let mut cli_available = false;
    let mut cli_uninstalled = false;
    if invoke_cli {
        match try_cli("claude", &["plugin", "uninstall", "tcas@tcas"]) {
            CliTry::Success => {
                cli_available = true;
                cli_uninstalled = true;
            }
            CliTry::Failed => {
                cli_available = true;
            }
            CliTry::NotFound => {}
        }
        if cli_available && matches!(try_cli("claude", &["plugin", "marketplace", "remove", "tcas"]), CliTry::Success) {
            cli_uninstalled = true;
        }
    }

    let mut removed_paths = Vec::new();
    let mut updated_configs = Vec::new();
    let mut warnings = Vec::new();

    remove_path_if_exists(&home.plugins_dir().join("claude"), &mut removed_paths, &mut warnings);
    remove_path_if_exists(&home.plugins_dir().join(".claude-plugin"), &mut removed_paths, &mut warnings);

    if let Some(uh) = uhome {
        let claude_dir = uh.join(".claude");
        remove_path_if_exists(&claude_dir.join("plugins/cache/tcas"), &mut removed_paths, &mut warnings);
        remove_path_if_exists(&claude_dir.join("plugins/marketplaces/tcas"), &mut removed_paths, &mut warnings);
        edit_json_file(
            &claude_dir.join("plugins/installed_plugins.json"),
            &mut updated_configs,
            &mut warnings,
            clean_claude_installed_plugins_value,
        );
        edit_json_file(
            &claude_dir.join("plugins/known_marketplaces.json"),
            &mut updated_configs,
            &mut warnings,
            clean_claude_known_marketplaces_value,
        );
        edit_json_file(
            &claude_dir.join("settings.json"),
            &mut updated_configs,
            &mut warnings,
            clean_claude_settings_value,
        );
    }

    let did_work = was_present || cli_uninstalled || !removed_paths.is_empty() || !updated_configs.is_empty();
    UninstallReport {
        harness: "claude",
        action: if did_work { "uninstalled" } else { "not_installed" },
        cli_available,
        cli_uninstalled,
        removed_paths,
        updated_configs,
        warnings,
    }
}

fn uninstall_agy_impl(home: &Home, uhome: Option<&Path>, invoke_cli: bool) -> UninstallReport {
    let st_before = agy_state_at(home, uhome);
    let was_present = st_before.plugin_files_ok
        || st_before.plugin_installed
        || st_before.plugin_enabled
        || home.plugins_dir().join("tcas").exists()
        || uhome.is_some_and(|h| {
            h.join(".gemini/config/plugins/tcas").exists()
                || read_json(&h.join(".gemini/config/config.json"))
                    .and_then(|v| v.get("plugins").and_then(|p| p.get("tcas")).cloned())
                    .is_some()
        });

    let mut cli_available = false;
    let mut cli_uninstalled = false;
    if invoke_cli {
        match try_cli("agy", &["plugin", "uninstall", "tcas"]) {
            CliTry::Success => {
                cli_available = true;
                cli_uninstalled = true;
            }
            CliTry::Failed => {
                cli_available = true;
            }
            CliTry::NotFound => {}
        }
    }

    let mut removed_paths = Vec::new();
    let mut updated_configs = Vec::new();
    let mut warnings = Vec::new();

    remove_path_if_exists(&home.plugins_dir().join("tcas"), &mut removed_paths, &mut warnings);

    if let Some(uh) = uhome {
        let cfg_dir = uh.join(".gemini/config");
        remove_path_if_exists(&cfg_dir.join("plugins/tcas"), &mut removed_paths, &mut warnings);
        edit_json_file(
            &cfg_dir.join("config.json"),
            &mut updated_configs,
            &mut warnings,
            clean_agy_config_value,
        );
    }

    let did_work = was_present || cli_uninstalled || !removed_paths.is_empty() || !updated_configs.is_empty();
    UninstallReport {
        harness: "agy",
        action: if did_work { "uninstalled" } else { "not_installed" },
        cli_available,
        cli_uninstalled,
        removed_paths,
        updated_configs,
        warnings,
    }
}

fn clean_codex_hooks_json_value(v: &mut Value) -> bool {
    let Some(hooks_obj) = v.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut changed = false;
    let mut empty_events = Vec::new();
    for (ev_name, groups_val) in hooks_obj.iter_mut() {
        let Some(groups) = groups_val.as_array_mut() else {
            continue;
        };
        let before_groups = groups.len();
        groups.retain_mut(|group| {
            let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let before_h = handlers.len();
            handlers.retain(|h| {
                let cmd = h.get("command").and_then(Value::as_str).unwrap_or("");
                !(cmd.contains("hook codex") && cmd.contains("tcas"))
            });
            if handlers.len() != before_h {
                changed = true;
            }
            !handlers.is_empty()
        });
        if groups.len() != before_groups {
            changed = true;
        }
        if groups.is_empty() {
            empty_events.push(ev_name.clone());
        }
    }
    for ev in empty_events {
        hooks_obj.remove(&ev);
        changed = true;
    }
    changed
}

fn edit_codex_config_toml(path: &Path, updated: &mut Vec<String>, warnings: &mut Vec<String>) {
    let raw = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warnings.push(format!("{}: {e}", path.display()));
            return;
        }
    };
    match tcasd::codex_cfg::clean_tcas_from_config(&raw) {
        Ok(Some(cleaned)) => match write_if_changed(path, &cleaned) {
            Ok(()) => updated.push(path.to_string_lossy().into_owned()),
            Err(e) => warnings.push(e),
        },
        Ok(None) => {}
        Err(e) => warnings.push(format!("{}: skipped invalid TOML ({e})", path.display())),
    }
}

fn uninstall_codex_impl(home: &Home, codex_dir: Option<&Path>, invoke_cli: bool) -> UninstallReport {
    let st_before = codex_state_at(home, codex_dir);
    let was_present = st_before.plugin_files_ok
        || st_before.marketplace_installed
        || st_before.plugin_installed
        || st_before.plugin_enabled
        || home.plugins_dir().join("codex").exists()
        || home.plugins_dir().join("codex-marketplace").exists()
        || codex_dir.is_some_and(|d| {
            d.join("plugins/cache/tcas").exists()
                || d.join("plugins/marketplaces/tcas").exists()
                || std::fs::read_to_string(d.join("config.toml"))
                    .ok()
                    .and_then(|t| tcasd::codex_cfg::clean_tcas_from_config(&t).ok().flatten())
                    .is_some()
                || read_json(&d.join("hooks.json"))
                    .is_some_and(|mut v| clean_codex_hooks_json_value(&mut v))
        });

    let mut cli_available = false;
    let mut cli_uninstalled = false;
    if invoke_cli {
        let env_vec: Vec<(&str, &Path)> = codex_dir.into_iter().map(|d| ("CODEX_HOME", d)).collect();
        if was_present {
            match try_cli_env("codex", &["plugin", "remove", "tcas@tcas", "--json"], &env_vec) {
                CliTry::Success => {
                    cli_available = true;
                    cli_uninstalled = true;
                }
                CliTry::Failed => {
                    cli_available = true;
                }
                CliTry::NotFound => {}
            }
            if cli_available
                && matches!(
                    try_cli_env("codex", &["plugin", "marketplace", "remove", "tcas", "--json"], &env_vec),
                    CliTry::Success
                )
            {
                cli_uninstalled = true;
            }
        } else if !matches!(try_cli_env("codex", &["--version"], &env_vec), CliTry::NotFound) {
            cli_available = true;
        }
    }

    let mut removed_paths = Vec::new();
    let mut updated_configs = Vec::new();
    let mut warnings = Vec::new();

    remove_path_if_exists(&home.plugins_dir().join("codex"), &mut removed_paths, &mut warnings);
    remove_path_if_exists(&home.plugins_dir().join("codex-marketplace"), &mut removed_paths, &mut warnings);

    if let Some(cd) = codex_dir {
        remove_path_if_exists(&cd.join("plugins/cache/tcas"), &mut removed_paths, &mut warnings);
        remove_path_if_exists(&cd.join("plugins/marketplaces/tcas"), &mut removed_paths, &mut warnings);
        edit_codex_config_toml(&cd.join("config.toml"), &mut updated_configs, &mut warnings);
        edit_json_file(
            &cd.join("hooks.json"),
            &mut updated_configs,
            &mut warnings,
            clean_codex_hooks_json_value,
        );
    }

    let did_work = was_present || cli_uninstalled || !removed_paths.is_empty() || !updated_configs.is_empty();
    UninstallReport {
        harness: "codex",
        action: if did_work { "uninstalled" } else { "not_installed" },
        cli_available,
        cli_uninstalled,
        removed_paths,
        updated_configs,
        warnings,
    }
}

fn print_uninstall_human(x: &Ctx, rep: &UninstallReport) {
    let label = match rep.harness {
        "claude" => "claude plugin tcas@tcas",
        "agy" => "agy plugin tcas",
        "codex" => "codex plugin tcas@tcas",
        other => other,
    };
    if rep.action == "uninstalled" {
        println!("uninstalled {label}.");
        for p in &rep.removed_paths {
            println!("  removed {}", x.o.tilde(p));
        }
        for c in &rep.updated_configs {
            println!("  cleaned {}", x.o.tilde(c));
        }
        let session_label = match rep.harness {
            "claude" => "Claude Code",
            "agy" => "AGY",
            "codex" => "Codex",
            other => other,
        };
        println!("Restart any running {session_label} sessions to apply.");
    } else {
        println!("{label} is not installed.");
    }
    for w in &rep.warnings {
        eprintln!("warning: {w}");
    }
}

fn emit_uninstall_single(x: &Ctx, rep: &UninstallReport) {
    if x.json {
        crate::print_json(&rep.to_json());
    } else {
        print_uninstall_human(x, rep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_fallback_cleanup_preserves_other_plugins_and_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let tcas_home = Home { dir: tmp.path().join(".tcas") };
        let uhome = tmp.path().join("user");
        std::fs::create_dir_all(&uhome).unwrap();

        write(&tcas_home, "claude").unwrap();
        write_marketplace_manifest(&tcas_home.plugins_dir()).unwrap();

        let claude_dir = uhome.join(".claude");
        std::fs::create_dir_all(claude_dir.join("plugins/cache/tcas/0.1.0/bin")).unwrap();
        std::fs::write(claude_dir.join("plugins/cache/tcas/0.1.0/bin/tcas"), "#!/bin/sh\n").unwrap();
        std::fs::create_dir_all(claude_dir.join("plugins/cache/other/1.0.0")).unwrap();
        std::fs::create_dir_all(claude_dir.join("plugins/marketplaces/tcas")).unwrap();
        std::fs::create_dir_all(claude_dir.join("plugins/marketplaces/other")).unwrap();

        let installed_path = claude_dir.join("plugins/installed_plugins.json");
        std::fs::write(
            &installed_path,
            serde_json::to_string_pretty(&json!({
                "version": 2,
                "plugins": {
                    "tcas@tcas": [{ "version": "0.1.0", "installPath": claude_dir.join("plugins/cache/tcas/0.1.0") }],
                    "other@other": [{ "version": "1.0.0" }]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let known_path = claude_dir.join("plugins/known_marketplaces.json");
        std::fs::write(
            &known_path,
            serde_json::to_string_pretty(&json!({
                "tcas": { "source": "directory", "installLocation": tcas_home.plugins_dir() },
                "other": { "source": "git", "url": "https://example.com/other.git" }
            }))
            .unwrap(),
        )
        .unwrap();

        let settings_path = claude_dir.join("settings.json");
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&json!({
                "model": "sonnet",
                "extraKnownMarketplaces": {
                    "tcas": { "source": "directory" },
                    "other": { "source": "git" }
                },
                "enabledPlugins": {
                    "tcas@tcas": true,
                    "other@other": true
                }
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(claude_state_at(&tcas_home, Some(&uhome)).plugin_installed);
        assert!(claude_state_at(&tcas_home, Some(&uhome)).marketplace_installed);
        assert!(claude_state_at(&tcas_home, Some(&uhome)).plugin_enabled);

        let rep = uninstall_claude_impl(&tcas_home, Some(&uhome), false);
        assert_eq!(rep.action, "uninstalled");
        assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);
        assert!(!tcas_home.plugins_dir().join("claude").exists());
        assert!(!tcas_home.plugins_dir().join(".claude-plugin").exists());
        assert!(!claude_dir.join("plugins/cache/tcas").exists());
        assert!(!claude_dir.join("plugins/marketplaces/tcas").exists());
        assert!(claude_dir.join("plugins/cache/other/1.0.0").is_dir());
        assert!(claude_dir.join("plugins/marketplaces/other").is_dir());

        let st_after = claude_state_at(&tcas_home, Some(&uhome));
        assert!(!st_after.plugin_files_ok);
        assert!(!st_after.marketplace_installed);
        assert!(!st_after.plugin_installed);
        assert!(!st_after.plugin_enabled);

        let installed_after: Value = serde_json::from_str(&std::fs::read_to_string(&installed_path).unwrap()).unwrap();
        assert!(installed_after["plugins"].get("tcas@tcas").is_none());
        assert!(installed_after["plugins"].get("other@other").is_some());
        assert_eq!(installed_after["version"], 2);

        let known_after: Value = serde_json::from_str(&std::fs::read_to_string(&known_path).unwrap()).unwrap();
        assert!(known_after.get("tcas").is_none());
        assert!(known_after.get("other").is_some());

        let settings_after: Value = serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(settings_after["model"], "sonnet");
        assert!(settings_after["extraKnownMarketplaces"].get("tcas").is_none());
        assert!(settings_after["extraKnownMarketplaces"].get("other").is_some());
        assert!(settings_after["enabledPlugins"].get("tcas@tcas").is_none());
        assert_eq!(settings_after["enabledPlugins"]["other@other"], true);

        // Idempotent second run reports not_installed.
        let rep2 = uninstall_claude_impl(&tcas_home, Some(&uhome), false);
        assert_eq!(rep2.action, "not_installed");
        assert!(rep2.removed_paths.is_empty());
        assert!(rep2.updated_configs.is_empty());
    }

    #[test]
    fn agy_fallback_cleanup_preserves_other_plugins_and_config() {
        let tmp = tempfile::tempdir().unwrap();
        let tcas_home = Home { dir: tmp.path().join(".tcas") };
        let uhome = tmp.path().join("user");
        write(&tcas_home, "agy").unwrap();

        let cfg_dir = uhome.join(".gemini/config");
        std::fs::create_dir_all(cfg_dir.join("plugins/tcas/bin")).unwrap();
        std::fs::write(cfg_dir.join("plugins/tcas/plugin.json"), r#"{"name":"tcas","version":"0.1.0"}"#).unwrap();
        std::fs::write(cfg_dir.join("plugins/tcas/hooks.json"), "{}").unwrap();
        std::fs::create_dir_all(cfg_dir.join("plugins/nowledge-mem")).unwrap();

        let cfg_path = cfg_dir.join("config.json");
        std::fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&json!({
                "theme": "dark",
                "plugins": {
                    "tcas": { "enabled": true },
                    "nowledge-mem": { "enabled": true }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(agy_state_at(&tcas_home, Some(&uhome)).plugin_installed);
        assert!(agy_state_at(&tcas_home, Some(&uhome)).plugin_enabled);

        let rep = uninstall_agy_impl(&tcas_home, Some(&uhome), false);
        assert_eq!(rep.action, "uninstalled");
        assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);
        assert!(!tcas_home.plugins_dir().join("tcas").exists());
        assert!(!cfg_dir.join("plugins/tcas").exists());
        assert!(cfg_dir.join("plugins/nowledge-mem").is_dir());

        let st_after = agy_state_at(&tcas_home, Some(&uhome));
        assert!(!st_after.plugin_files_ok);
        assert!(!st_after.plugin_installed);
        assert!(!st_after.plugin_enabled);

        let cfg_after: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(cfg_after["theme"], "dark");
        assert!(cfg_after["plugins"].get("tcas").is_none());
        assert_eq!(cfg_after["plugins"]["nowledge-mem"]["enabled"], true);

        let rep2 = uninstall_agy_impl(&tcas_home, Some(&uhome), false);
        assert_eq!(rep2.action, "not_installed");
    }

    #[test]
    fn codex_fallback_cleanup_preserves_other_plugins_hooks_and_config() {
        let tmp = tempfile::tempdir().unwrap();
        let tcas_home = Home { dir: tmp.path().join(".tcas") };
        let codex_dir = tmp.path().join("codex_home");
        std::fs::create_dir_all(&codex_dir).unwrap();

        write(&tcas_home, "codex").unwrap();
        let mkt = write_codex_marketplace(&tcas_home).unwrap();

        let cache_ver = codex_dir.join("plugins/cache/tcas/tcas").join(env!("CARGO_PKG_VERSION"));
        write_files_into(&cache_ver, CODEX).unwrap();
        std::fs::create_dir_all(codex_dir.join("plugins/cache/other/other/1.0.0")).unwrap();

        let hooks_manifest: Value =
            serde_json::from_str(&std::fs::read_to_string(cache_ver.join("hooks/hooks.json")).unwrap()).unwrap();
        let expected_keys = tcasd::codex_cfg::expected_plugin_hook_keys(&hooks_manifest);
        let trust_entries: Vec<tcasd::codex_cfg::HookTrustEntry> = expected_keys
            .iter()
            .map(|k| tcasd::codex_cfg::HookTrustEntry {
                key: k.clone(),
                current_hash: "sha256:aaa/sha256:bbb".into(),
            })
            .collect();

        let initial_toml = "\
# Custom Codex config
model = \"gpt-6.1-sol\"

[marketplaces.other]
source_type = \"local\"
source = \"/opt/other\"

[plugins.\"other@other\"]
enabled = true

[hooks.state.\"other@other:hooks/hooks.json:session_start:0:0\"]
enabled = true
trusted_hash = \"sha256:keep\"
trusted_content_hash = \"sha256:keep_bin\"
";
        let full_toml =
            tcasd::codex_cfg::apply_install_state(initial_toml, &mkt.to_string_lossy(), &trust_entries).unwrap();
        std::fs::write(codex_dir.join("config.toml"), &full_toml).unwrap();

        std::fs::write(
            codex_dir.join("hooks.json"),
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "PreToolUse": [
                        { "hooks": [{ "type": "command", "command": "exec /usr/local/bin/tcas hook codex", "timeout": 8 }] },
                        { "hooks": [{ "type": "command", "command": "exec /usr/local/bin/custom-guard", "timeout": 5 }] }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let st = codex_state_at(&tcas_home, Some(&codex_dir));
        assert!(st.plugin_files_ok);
        assert!(st.marketplace_installed);
        assert!(st.plugin_installed);
        assert!(st.plugin_enabled);
        assert_eq!(st.installed_hooks_ok, Some(true));
        assert_eq!(st.hooks_trusted, Some(true));
        assert_eq!(st.installed_skills_ok, Some(true));
        assert_eq!(st.cache_bin_executable, Some(true));

        let rep = uninstall_codex_impl(&tcas_home, Some(&codex_dir), false);
        assert_eq!(rep.action, "uninstalled");
        assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);
        assert!(!tcas_home.plugins_dir().join("codex").exists());
        assert!(!tcas_home.plugins_dir().join("codex-marketplace").exists());
        assert!(!codex_dir.join("plugins/cache/tcas").exists());
        assert!(codex_dir.join("plugins/cache/other/other/1.0.0").is_dir());

        let st_after = codex_state_at(&tcas_home, Some(&codex_dir));
        assert!(!st_after.plugin_files_ok);
        assert!(!st_after.marketplace_installed);
        assert!(!st_after.plugin_installed);
        assert!(!st_after.plugin_enabled);

        let cfg_after = std::fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(cfg_after.contains("# Custom Codex config"));
        assert!(cfg_after.contains("[marketplaces.other]"));
        assert!(cfg_after.contains("[plugins.\"other@other\"]"));
        assert!(cfg_after.contains("other@other:hooks/hooks.json:session_start:0:0"));
        assert!(!cfg_after.contains("tcas@tcas"));

        let hooks_after: Value = serde_json::from_str(&std::fs::read_to_string(codex_dir.join("hooks.json")).unwrap()).unwrap();
        assert_eq!(hooks_after["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert!(
            hooks_after["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("custom-guard")
        );

        let rep2 = uninstall_codex_impl(&tcas_home, Some(&codex_dir), false);
        assert_eq!(rep2.action, "not_installed");
    }
}
