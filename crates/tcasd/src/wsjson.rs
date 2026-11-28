//! `~/.tcas/workspaces.json`: the roots and exempt directories, for `tcas hook`
//! to decide without connecting whether a path concerns tcasd at all.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tcas_core::exempt::ExemptDir;

use crate::daemon::{Daemon, Global, log};
use crate::world::World;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootEntry {
    pub name: String,
    pub path: String,
    pub case_insensitive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsEntry {
    pub id: String,
    pub name: String,
    pub roots: Vec<RootEntry>,
    pub exempt: Vec<ExemptDir>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsJson {
    pub version: u32,
    pub workspaces: Vec<WsEntry>,
    pub exempt: Vec<ExemptDir>,
}

pub fn build(world: &World, g: &Global) -> WsJson {
    WsJson {
        version: 1,
        workspaces: world
            .wss
            .iter()
            .map(|w| WsEntry {
                id: w.row.id.clone(),
                name: w.row.name.clone(),
                roots: w
                    .roots
                    .iter()
                    .map(|r| RootEntry { name: r.name.clone(), path: r.path.clone(), case_insensitive: r.ci })
                    .collect(),
                exempt: w.exempt.clone(),
            })
            .collect(),
        exempt: g.exempt.clone(),
    }
}

pub fn write(d: &Daemon, world: &World, g: &Global) {
    let text = match serde_json::to_string_pretty(&build(world, g)) {
        Ok(t) => t,
        Err(e) => return log(format!("workspaces.json: {e}")),
    };
    {
        let last = d.last_wsjson.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_deref() == Some(text.as_str()) {
            return;
        }
    }
    let path = d.home.workspaces_json();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".workspaces.{}.{seq}.json.tmp", std::process::id()));
    match std::fs::write(&tmp, &text).and_then(|_| std::fs::rename(&tmp, &path)) {
        Ok(()) => {
            *d.last_wsjson.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            log(format!("workspaces.json: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex, RwLock, atomic::AtomicBool};
    use tcas_sys::home::Home;

    #[test]
    fn failed_write_does_not_cache_last_wsjson() {
        let dir = std::path::Path::new("/tmp")
            .join(format!("tcas-wsjson-test-{}-{}", std::process::id(), tcas_sys::clock::now_ms()));
        let missing_home = dir.join("missing");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let home = Home { dir: missing_home.clone() };
        let g = crate::daemon::load_global(&home);
        let d = Daemon {
            home,
            db: Mutex::new(conn),
            git: crate::git::Git::new(),
            global: RwLock::new(g.clone()),
            waits: Mutex::new(Default::default()),
            kick_flag: Mutex::new(false),
            kick_cv: Condvar::new(),
            stopping: AtomicBool::new(false),
            started_at: 0,
            pid: 1,
            socket: missing_home.join("tcasd.sock"),
            windows: Mutex::new(Default::default()),
            last_wsjson: Mutex::new(None),
        };
        let world = World::default();

        // Directory does not exist yet: write fails, so `last_wsjson` must stay None.
        write(&d, &world, &g);
        assert!(d.last_wsjson.lock().unwrap().is_none());

        // Once the directory exists, the next call must retry and succeed.
        std::fs::create_dir_all(&missing_home).unwrap();
        write(&d, &world, &g);
        assert!(d.last_wsjson.lock().unwrap().is_some());
        assert!(missing_home.join("workspaces.json").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
