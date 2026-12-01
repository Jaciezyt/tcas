//! Lossless inspection and editing of `$CODEX_HOME/config.toml` for the Codex
//! plugin and hook trust state (harness.md section 11).

use serde_json::Value;
use toml_edit::{DocumentMut, Item, Table, value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookTrustEntry {
    pub key: String,
    pub current_hash: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexConfigInspect {
    pub marketplace_installed: bool,
    pub plugin_entry_present: bool,
    pub plugin_enabled: Option<bool>,
    pub all_hooks_trusted: Option<bool>,
}

/// Converts a PascalCase/camelCase hook event name (`PreToolUse`) to Codex's
/// snake_case key segment (`pre_tool_use`).
pub fn camel_to_snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Computes the exact Codex hook state keys (`tcas@tcas:hooks/hooks.json:<event>:<mi>:<hi>`)
/// expected from a plugin `hooks/hooks.json` manifest.
pub fn expected_plugin_hook_keys(hooks_json: &Value) -> Vec<String> {
    let Some(events) = hooks_json.get("hooks").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for (ev_name, groups) in events {
        let Some(group_arr) = groups.as_array() else {
            continue;
        };
        let ev_snake = camel_to_snake(ev_name);
        for (mi, group) in group_arr.iter().enumerate() {
            let Some(hook_arr) = group.get("hooks").and_then(Value::as_array) else {
                continue;
            };
            for (hi, _) in hook_arr.iter().enumerate() {
                keys.push(format!("tcas@tcas:hooks/hooks.json:{ev_snake}:{mi}:{hi}"));
            }
        }
    }
    keys
}

/// Inspects `$CODEX_HOME/config.toml` contents for TCAS marketplace, plugin,
/// and hook trust state.
pub fn inspect(config_toml: &str, expected_keys: &[String]) -> CodexConfigInspect {
    let Ok(v) = toml::from_str::<toml::Value>(config_toml) else {
        return CodexConfigInspect::default();
    };
    let marketplace_installed = v
        .get("marketplaces")
        .and_then(|m| m.get("tcas"))
        .is_some();
    let plugin_entry = v.get("plugins").and_then(|p| p.get("tcas@tcas"));
    let plugin_entry_present = plugin_entry.is_some();
    let plugin_enabled = plugin_entry
        .and_then(|t| t.get("enabled"))
        .and_then(toml::Value::as_bool);

    let all_hooks_trusted = if expected_keys.is_empty() {
        None
    } else {
        let state_tbl = v
            .get("hooks")
            .and_then(|h| h.get("state"))
            .and_then(toml::Value::as_table);
        let ok = match state_tbl {
            Some(tbl) => expected_keys.iter().all(|k| {
                let Some(entry) = tbl.get(k).and_then(toml::Value::as_table) else {
                    return false;
                };
                if entry.get("enabled").and_then(toml::Value::as_bool) == Some(false) {
                    return false;
                }
                let has_th = entry
                    .get("trusted_hash")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                let has_tch = entry
                    .get("trusted_content_hash")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                has_th && has_tch
            }),
            None => false,
        };
        Some(ok)
    };

    CodexConfigInspect {
        marketplace_installed,
        plugin_entry_present,
        plugin_enabled,
        all_hooks_trusted,
    }
}

fn ensure_subtable<'a>(parent: &'a mut Table, key: &str) -> &'a mut Table {
    if !parent.get(key).is_some_and(Item::is_table) {
        let mut t = Table::new();
        t.set_implicit(true);
        parent.insert(key, Item::Table(t));
    }
    parent[key].as_table_mut().expect("table just inserted")
}

/// Losslessly persists `[marketplaces.tcas]`, `[plugins."tcas@tcas"] enabled = true`,
/// and `[hooks.state."<key>"]` trust hashes into `$CODEX_HOME/config.toml` while
/// preserving all unrelated user configuration, hooks, and comments.
pub fn apply_install_state(
    existing_toml: &str,
    mkt_dir: &str,
    entries: &[HookTrustEntry],
) -> Result<String, String> {
    let mut doc: DocumentMut = existing_toml
        .parse()
        .map_err(|e| format!("invalid TOML in config.toml: {e}"))?;

    {
        let mkts = ensure_subtable(doc.as_table_mut(), "marketplaces");
        if !mkts.get("tcas").is_some_and(Item::is_table) {
            mkts.insert("tcas", Item::Table(Table::new()));
        }
        let tcas_mkt = mkts["tcas"].as_table_mut().expect("table");
        tcas_mkt["source_type"] = value("local");
        tcas_mkt["source"] = value(mkt_dir);
    }

    {
        let plugins = ensure_subtable(doc.as_table_mut(), "plugins");
        if !plugins.get("tcas@tcas").is_some_and(Item::is_table) {
            plugins.insert("tcas@tcas", Item::Table(Table::new()));
        }
        let tcas_plug = plugins["tcas@tcas"].as_table_mut().expect("table");
        tcas_plug["enabled"] = value(true);
    }

    {
        let hooks = ensure_subtable(doc.as_table_mut(), "hooks");
        let state = ensure_subtable(hooks, "state");

        // Remove stale `tcas@tcas:` keys no longer present in `entries`.
        let stale: Vec<String> = state
            .iter()
            .map(|(k, _)| k.to_string())
            .filter(|k| k.starts_with("tcas@tcas:") && !entries.iter().any(|e| &e.key == k))
            .collect();
        for k in stale {
            state.remove(&k);
        }

        for entry in entries {
            if !state.get(&entry.key).is_some_and(Item::is_table) {
                state.insert(&entry.key, Item::Table(Table::new()));
            }
            let tbl = state[&entry.key].as_table_mut().expect("table");
            tbl["enabled"] = value(true);
            if let Some((th, tch)) = entry.current_hash.split_once('/') {
                tbl["trusted_hash"] = value(th);
                tbl["trusted_content_hash"] = value(tch);
            } else {
                tbl["trusted_hash"] = value(entry.current_hash.as_str());
                tbl.remove("trusted_content_hash");
            }
        }
    }

    let mut rendered = doc.to_string();
    if !rendered.is_empty() && !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(rendered)
}

/// Losslessly removes TCAS marketplace, plugin, and `tcas@tcas:` hook trust
/// entries from `$CODEX_HOME/config.toml`, preserving all other settings,
/// plugins, user hooks, and comments. Returns `Ok(Some(updated))` only when
/// at least one TCAS entry was removed.
pub fn clean_tcas_from_config(existing_toml: &str) -> Result<Option<String>, String> {
    let mut doc: DocumentMut = existing_toml
        .parse()
        .map_err(|e| format!("invalid TOML in config.toml: {e}"))?;
    let mut changed = false;

    if let Some(mkts) = doc.get_mut("marketplaces").and_then(Item::as_table_like_mut) {
        if mkts.remove("tcas").is_some() {
            changed = true;
        }
        if mkts.is_empty() {
            doc.remove("marketplaces");
        }
    }

    if let Some(plugins) = doc.get_mut("plugins").and_then(Item::as_table_like_mut) {
        if plugins.remove("tcas@tcas").is_some() {
            changed = true;
        }
        if plugins.remove("tcas").is_some() {
            changed = true;
        }
        if plugins.is_empty() {
            doc.remove("plugins");
        }
    }

    if let Some(hooks) = doc.get_mut("hooks").and_then(Item::as_table_like_mut) {
        if let Some(state) = hooks.get_mut("state").and_then(Item::as_table_like_mut) {
            let to_remove: Vec<String> = state
                .iter()
                .map(|(k, _)| k.to_string())
                .filter(|k| k.starts_with("tcas@tcas:"))
                .collect();
            for k in to_remove {
                state.remove(&k);
                changed = true;
            }
            if state.is_empty() {
                hooks.remove("state");
            }
        }
        if hooks.is_empty() {
            doc.remove("hooks");
        }
    }

    if !changed {
        return Ok(None);
    }

    let mut rendered = doc.to_string();
    if !rendered.is_empty() && !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(Some(rendered))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lossless_install_and_uninstall_preserves_user_config_and_other_hooks() {
        let initial = "\
# User's custom Codex settings
model = \"gpt-6.1-sol\"

[model_providers.custom]
base_url = \"https://api.example.com/v1\"

[marketplaces.other]
source_type = \"local\"
source = \"/opt/other-mkt\"

[plugins.\"other@other\"]
enabled = true

[hooks.state.\"other@other:hooks/hooks.json:session_start:0:0\"]
enabled = true
trusted_hash = \"sha256:keep1\"
trusted_content_hash = \"sha256:keep2\"
";

        let hooks_manifest = json!({
            "hooks": {
                "SessionStart": [{ "hooks": [{ "type": "command", "command": "exec tcas hook codex", "timeout": 5 }] }],
                "PreToolUse": [
                    { "matcher": "apply_patch", "hooks": [{ "type": "command", "command": "exec tcas hook codex", "timeout": 8 }] }
                ]
            }
        });
        let keys = expected_plugin_hook_keys(&hooks_manifest);
        assert_eq!(
            keys,
            vec![
                "tcas@tcas:hooks/hooks.json:pre_tool_use:0:0",
                "tcas@tcas:hooks/hooks.json:session_start:0:0",
            ]
        );

        let entries = vec![
            HookTrustEntry {
                key: "tcas@tcas:hooks/hooks.json:session_start:0:0".into(),
                current_hash: "sha256:h1/sha256:c1".into(),
            },
            HookTrustEntry {
                key: "tcas@tcas:hooks/hooks.json:pre_tool_use:0:0".into(),
                current_hash: "sha256:h2/sha256:c2".into(),
            },
        ];

        let installed = apply_install_state(initial, "/tmp/tcas/plugins/codex-marketplace", &entries).unwrap();
        assert!(installed.contains("# User's custom Codex settings"));
        assert!(installed.contains("base_url = \"https://api.example.com/v1\""));

        let st = inspect(&installed, &keys);
        assert!(st.marketplace_installed);
        assert!(st.plugin_entry_present);
        assert_eq!(st.plugin_enabled, Some(true));
        assert_eq!(st.all_hooks_trusted, Some(true));

        // Idempotent second apply produces identical TOML.
        let installed_twice = apply_install_state(&installed, "/tmp/tcas/plugins/codex-marketplace", &entries).unwrap();
        assert_eq!(installed, installed_twice);

        // Uninstall removes TCAS entries and keeps user comments, providers, and other plugins/hooks.
        let cleaned = clean_tcas_from_config(&installed).unwrap().expect("should modify");
        assert!(cleaned.contains("# User's custom Codex settings"));
        assert!(cleaned.contains("[model_providers.custom]"));
        assert!(cleaned.contains("[marketplaces.other]"));
        assert!(cleaned.contains("[plugins.\"other@other\"]"));
        assert!(cleaned.contains("other@other:hooks/hooks.json:session_start:0:0"));
        assert!(!cleaned.contains("tcas@tcas"));
        assert!(!cleaned.contains("[marketplaces.tcas]"));

        // Second uninstall is a no-op.
        assert_eq!(clean_tcas_from_config(&cleaned).unwrap(), None);
    }
}
