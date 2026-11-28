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

fn spec(harness: &str) -> Option<(&'static str, &'static [File])> {
    match harness {
        "claude" => Some(("claude", CLAUDE)),
        // Named `tcas` so `agy plugin install ~/.tcas/plugins/tcas` installs it
        // under plugin ID `tcas` (harness.md section 10).
        "agy" => Some(("tcas", AGY)),
        _ => None,
    }
}

pub fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0).unwrap_or(false)
}

/// Writes the plugin for `harness` under the tcas home and returns its directory.
pub fn write(home: &Home, harness: &str) -> Result<PathBuf, String> {
    let (subdir, list) = spec(harness).ok_or_else(|| format!("unknown harness {harness:?} (known: claude, agy)"))?;
    home.ensure().map_err(|e| format!("{}: {e}", home.dir.display()))?;
    let dir = home.plugins_dir().join(subdir);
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

pub fn warn_if_missing(home: &Home) {
    let has_claude = user_home().is_some_and(|h| h.join(".claude").is_dir())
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

    let has_agy = user_home().is_some_and(|h| h.join(".gemini").is_dir())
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
    let out = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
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

pub fn install(x: &Ctx, harness: &str) -> Result<i32, i32> {
    check_user_only(x, "install")?;
    match harness {
        "claude" => install_claude(x),
        "agy" => install_agy(x),
        _ => Err(x.fail(code::BAD_REQUEST, &format!("unknown harness {harness:?} (known: claude, agy)"))),
    }
}

pub fn uninstall(x: &Ctx, harness: &str) -> Result<i32, i32> {
    check_user_only(x, "uninstall")?;
    match harness {
        "claude" => {
            let rep = uninstall_claude_impl(&x.c.home, user_home().as_deref(), true);
            emit_uninstall_single(x, &rep);
            Ok(0)
        }
        "agy" => {
            let rep = uninstall_agy_impl(&x.c.home, user_home().as_deref(), true);
            emit_uninstall_single(x, &rep);
            Ok(0)
        }
        "all" => {
            let uhome = user_home();
            let claude_rep = uninstall_claude_impl(&x.c.home, uhome.as_deref(), true);
            let agy_rep = uninstall_agy_impl(&x.c.home, uhome.as_deref(), true);
            if x.json {
                crate::print_json(&json!({
                    "ok": true,
                    "harness": "all",
                    "results": [
                        claude_rep.to_json(),
                        agy_rep.to_json(),
                    ],
                }));
            } else {
                print_uninstall_human(x, &claude_rep);
                print_uninstall_human(x, &agy_rep);
            }
            Ok(0)
        }
        _ => Err(x.fail(code::BAD_REQUEST, &format!("unknown harness {harness:?} (known: claude, agy, all)"))),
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
    match Command::new(prog).args(args).stdin(Stdio::null()).output() {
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

fn print_uninstall_human(x: &Ctx, rep: &UninstallReport) {
    let label = match rep.harness {
        "claude" => "claude plugin tcas@tcas",
        "agy" => "agy plugin tcas",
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
}
