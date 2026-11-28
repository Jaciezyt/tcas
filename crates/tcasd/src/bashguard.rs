//! The command guard (harness.md section 5.1): which recognised git commands
//! a session may not run while other sessions hold leases in the checkout
//! the command acts on. The command is parsed in `tcas-core`; this decides
//! with the lease table.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::json;
use tcas_core::guard::{self, Action, GitCall};
use tcas_core::protect::{self, ProtectedHit};
use tcas_core::shell::{self, Parsed};
use tcas_core::{abspath, brief, lease, relpath};
use tcas_core::human::short_session;
use tcas_sys::fsys;

use crate::daemon::R;
use crate::engine::{self, Env};
use crate::store::{self, LeaseRow};
use crate::text::Viewer;
use crate::world::Ws;

/// A refused command: the reason for the model and the rule for the event.
pub struct Refusal {
    pub rule: &'static str,
    pub reason: String,
    pub ws: Option<String>,
    pub repo: Option<String>,
}

/// The checkout a git call acts on.
struct Checkout<'a> {
    ws: &'a Ws,
    root: String,
    /// Relative to the root.
    dir: String,
    abs: PathBuf,
}

impl Checkout<'_> {
    fn shown(&self) -> String {
        if self.dir.is_empty() && !self.ws.multi_root() {
            ".".into()
        } else {
            self.ws.display(&self.root, &self.dir, true)
        }
    }
}

/// The checkout containing `dir`: the deepest known one, or a deeper one
/// made since the last discovery (a worktree just added), found on disk the
/// way edits find theirs (leases.md section 3, step 6).
fn checkout_of<'a>(env: &'a Env, dir: &str) -> Option<Checkout<'a>> {
    let (ws, root) = env.world.root_of(dir)?;
    let rel = abspath::relative(&root.path, dir);
    let key = relpath::key(&rel, root.ci);
    let known = ws
        .repos
        .iter()
        .filter(|r| r.root == root.name && relpath::contains(&relpath::key(&r.dir, root.ci), &key))
        .max_by_key(|r| r.dir.len())
        .map(|r| r.dir.clone());
    let on_disk = crate::repos::owning(&root.path, dir);
    let best = match (known, on_disk) {
        (Some(k), Some(d)) => if d.len() > k.len() { d } else { k },
        (k, d) => k.or(d)?,
    };
    Some(Checkout { ws, root: root.name.clone(), abs: ws.repo_abs(&root.name, &best), dir: best })
}

/// Leases of other sessions in this checkout (not in checkouts nested in it,
/// except enclosing directory leases).
fn others_in(env: &Env, co: &Checkout, me: &str) -> R<Vec<LeaseRow>> {
    let ci = co.ws.ci(&co.root);
    let mine_key = relpath::key(&co.dir, ci);
    let all = store::leases_ws(env.c, &co.ws.row.id)?;
    Ok(all
        .into_iter()
        .filter(|l| l.session != me && l.root == co.root)
        .filter(|l| match &l.repo {
            Some(r) => {
                relpath::key(r, ci) == mine_key
                    || (l.is_prefix && relpath::contains(&l.path_key, &mine_key))
            }
            // A directory lease spanning checkouts counts in each of them.
            None => l.is_prefix && (relpath::contains(&l.path_key, &mine_key) || relpath::contains(&mine_key, &l.path_key)),
        })
        .collect())
}

/// Leases of other sessions in checkouts nested beneath `co` (for `git submodule`).
fn others_under(env: &Env, co: &Checkout, me: &str) -> R<Vec<LeaseRow>> {
    let ci = co.ws.ci(&co.root);
    let mine_key = relpath::key(&co.dir, ci);
    let all = store::leases_ws(env.c, &co.ws.row.id)?;
    Ok(all
        .into_iter()
        .filter(|l| l.session != me && l.root == co.root)
        .filter(|l| relpath::contains(&mine_key, &l.path_key) || (l.is_prefix && relpath::contains(&l.path_key, &mine_key)))
        .collect())
}

fn holders(ls: &[LeaseRow]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    for l in ls {
        if seen.insert(l.session.clone()) {
            out.push(short_session(&l.session));
        }
    }
    out.join(", ")
}

fn refuse(rule: &'static str, co: &Checkout, others: &[LeaseRow], what: &str, instead: &str) -> Refusal {
    let shown = co.shown();
    let mut reason = format!(
        "tcas: {what} is refused in {shown}: other sessions hold leases there ({}).",
        holders(others)
    );
    if !instead.is_empty() {
        reason.push('\n');
        reason.push_str(instead);
    }
    Refusal { rule, reason, ws: Some(co.ws.row.id.clone()), repo: Some(shown) }
}

/// Paths under `dir` (absolute) that `words` name, as root-relative keys.
fn pathspec_keys(co: &Checkout, base: &str, words: &[String]) -> Vec<(String, bool)> {
    let root_ci = co.ws.ci(&co.root);
    let root_path = co.ws.root(&co.root).map(|r| r.path.clone()).unwrap_or_default();
    words
        .iter()
        .filter(|w| !w.is_empty())
        .map(|w| {
            let ps = guard::parse_pathspec(w);
            let rel_input = ps.path.as_str();
            let abs = if ps.top {
                real_dir(&shell::join_dir(&fsys::to_str(&co.abs), rel_input))
            } else {
                real_dir(&shell::join_dir(base, rel_input))
            };
            let is_dir = ps.is_dir_glob
                || rel_input.is_empty()
                || rel_input.ends_with('/')
                || rel_input == "."
                || Path::new(&abs).is_dir();
            let ci = root_ci || ps.icase;
            (relpath::key(&abspath::relative(&root_path, &abs), ci), is_dir)
        })
        .collect()
}

/// Every lease in `ls` overlapping one of the path keys.
fn overlapping<'a>(ls: &'a [LeaseRow], keys: &[(String, bool)]) -> Vec<&'a LeaseRow> {
    ls.iter()
        .filter(|l| {
            keys.iter().any(|(k, is_dir)| {
                lease::covers(&l.path_key, l.is_prefix, k, *is_dir) || *is_dir && relpath::contains(k, &l.path_key)
            })
        })
        .collect()
}

fn path_list(env: &Env, co: &Checkout, ls: &[&LeaseRow]) -> String {
    let v = Viewer::new(&env.cwd, env.now);
    let mut out: Vec<String> = Vec::new();
    for l in ls.iter().take(8) {
        let b = env
            .c
            .query_row("SELECT brief FROM session WHERE id=?1", [&l.session], |r| r.get::<_, Option<String>>(0))
            .ok()
            .flatten();
        let b = l.brief.clone().or(b).map(|t| format!(" {}", brief::quoted(&t))).unwrap_or_default();
        out.push(format!(
            "  {}    leased by {}{b}",
            v.path(&co.ws.abs(&l.root, &l.path), l.is_prefix),
            short_session(&l.session)
        ));
    }
    if ls.len() > 8 {
        out.push(format!("  … and {} more", ls.len() - 8));
    }
    out.join("\n")
}

/// A directory or path from the command line with symlinks (including leaf
/// symlinks) resolved, matching stored workspace roots (leases.md section 3).
pub fn real_dir(d: &str) -> String {
    fsys::to_str(&fsys::resolve_symlinks(&fsys::absolute(Path::new("/"), Path::new(d))))
}

/// The guard for one Bash command (harness.md section 5.1). `None` lets it run.
pub fn check(env: &Env, sid: &str, command: &str, cwd: &str) -> R<Option<Refusal>> {
    let home = tcas_sys::home::user_home().map(|h| fsys::to_str(&h));
    let parsed = shell::parse(command, cwd, home.as_deref());
    if let Some(r) = protected(env, &parsed, home.as_deref()) {
        return Ok(Some(r));
    }
    let ws_guard_on = |dir: &str| -> bool {
        if let Some(co) = checkout_of(env, dir) {
            return co.ws.cfg.bash.git_guard;
        }
        env.world.root_of(dir).is_none_or(|(ws, _)| ws.cfg.bash.git_guard)
    };
    for s in &parsed.commands {
        if let Some(var) = guard::touches_session_env(s) {
            let dir = real_dir(&s.dir);
            let co = checkout_of(env, &dir);
            let ws = co
                .as_ref()
                .map(|c| c.ws.row.id.clone())
                .or_else(|| env.world.root_of(&dir).map(|(w, _)| w.row.id.clone()));
            return Ok(Some(Refusal {
                rule: "session_env",
                reason: format!(
                    "tcas: {var} identifies the active coding session and may not be set, changed or cleared in Bash."
                ),
                ws,
                repo: co.as_ref().map(Checkout::shown),
            }));
        }
        if guard::sets_tcas_allow(s) {
            let dir = real_dir(&s.dir);
            let co = checkout_of(env, &dir);
            return Ok(Some(Refusal {
                rule: "tcas_allow",
                reason: "tcas: TCAS_ALLOW is for the user, to let one of their own git commands through. A session \
                         may not set it. Remove it; if the user should make this change, tell them."
                    .into(),
                ws: co.as_ref().map(|c| c.ws.row.id.clone()),
                repo: co.as_ref().map(Checkout::shown),
            }));
        }
        if guard::sets_git_config_env(s) {
            let dir = real_dir(&s.dir);
            let co = checkout_of(env, &dir);
            let ws_hit = co
                .as_ref()
                .map(|c| c.ws)
                .or_else(|| env.world.root_of(&dir).map(|(w, _)| w))
                .or_else(|| (!s.dir_known).then(|| env.world.by_cwd(&env.cwd)).flatten());
            if let Some(ws) = ws_hit
                && ws.cfg.bash.git_guard
            {
                return Ok(Some(Refusal {
                    rule: "git_config",
                    reason: "tcas: GIT_CONFIG* environment variables are refused here because they can bypass or \
                             override tcas's git hooks. Run plain git commands instead."
                        .into(),
                    ws: Some(ws.row.id.clone()),
                    repo: co.as_ref().map(Checkout::shown),
                }));
            }
        }
        // Computed command heads, `eval "$x"`, `sh -c "$CMD"`, `env -S "$CMD"`,
        // or shell stdin/process-substitution scripts may invoke git and cannot
        // be statically inspected.
        if guard::dynamic_script(s) {
            let dir = real_dir(&s.dir);
            if ws_guard_on(&dir) {
                if let Some(co) = checkout_of(env, &dir) {
                    let others = others_in(env, &co, sid)?;
                    if !others.is_empty() {
                        return Ok(Some(refuse(
                            "dynamic",
                            &co,
                            &others,
                            "A command whose program or script text is computed",
                            "Write it out explicitly (no variables, $(…), xargs, stdin scripts or eval), so it can be checked.",
                        )));
                    }
                } else {
                    let ws_opt = env
                        .world
                        .root_of(&dir)
                        .map(|(w, _)| w)
                        .or_else(|| (!s.dir_known).then(|| env.world.by_cwd(&env.cwd)).flatten());
                    if let Some(ws) = ws_opt
                        && ws.cfg.bash.git_guard
                    {
                        let others: Vec<LeaseRow> = store::leases_ws(env.c, &ws.row.id)?
                            .into_iter()
                            .filter(|l| l.session != sid)
                            .collect();
                        if !others.is_empty() {
                            return Ok(Some(Refusal {
                                rule: "dynamic",
                                reason: format!(
                                    "tcas: A command whose program or script text is computed is refused in workspace \
                                     \"{}\": other sessions hold leases there ({}).\nWrite it out explicitly (no \
                                     variables, $(…), xargs, stdin scripts or eval), so it can be checked.",
                                    ws.row.name,
                                    holders(&others)
                                ),
                                ws: Some(ws.row.id.clone()),
                                repo: None,
                            }));
                        }
                    }
                }
            }
            continue;
        }
        let Some(mut call) = guard::git_call(s) else { continue };
        call.dir = real_dir(&call.dir);
        let work_dir = real_dir(&call.work_dir());
        if !ws_guard_on(&work_dir) {
            continue;
        }
        if let Some(r) = check_git(env, sid, &call)? {
            return Ok(Some(r));
        }
    }
    Ok(None)
}

/// Arguments or redirect targets naming tcas's home or a workspace's
/// `.tcas.toml` (harness.md section 5.1): refused whoever else is there.
fn protected(env: &Env, p: &Parsed, user_home: Option<&str>) -> Option<Refusal> {
    let home = &env.d.home.dir;
    let home_real = std::fs::canonicalize(home).unwrap_or_else(|_| home.clone());
    let home_ci = fsys::case_insensitive(if home_real.exists() { &home_real } else { home });
    let home_s = fsys::to_str(home);
    let home_real_s = fsys::to_str(&home_real);
    let home_paths = [(home_s.as_str(), home_ci), (home_real_s.as_str(), home_ci)];

    let mut root_meta: Vec<(&Ws, String, bool)> = Vec::new();
    for ws in &env.world.wss {
        for r in &ws.roots {
            root_meta.push((ws, r.path.clone(), r.ci));
        }
    }
    let root_refs: Vec<(&str, bool)> = root_meta.iter().map(|(_, path, ci)| (path.as_str(), *ci)).collect();

    let hit = protect::check_parsed(p, user_home, real_dir, &home_paths, &root_refs)?;
    let v = Viewer::new(&env.cwd, env.now);
    match hit {
        ProtectedHit::Home { path } => Some(Refusal {
            rule: "config",
            reason: crate::text::config_file(&v.tilde(&path), "part of tcas's own configuration and data"),
            ws: None,
            repo: None,
        }),
        ProtectedHit::WorkspaceConfig { path, root_idx } => {
            let (ws, _, _) = root_meta[root_idx];
            let co = Path::new(&path).parent().and_then(|d| checkout_of(env, &fsys::to_str(d)));
            Some(Refusal {
                rule: "config",
                reason: crate::text::config_file(&v.path(&path, false), "tcas's configuration for this workspace"),
                ws: Some(ws.row.id.clone()),
                repo: co.as_ref().map(Checkout::shown),
            })
        }
    }
}

const TELL_USER: &str = "If it needs doing, tell the user.";

fn hook_config_refusal(ws_id: Option<String>, repo: Option<String>) -> Refusal {
    Refusal {
        rule: "git_config",
        reason: format!(
            "tcas: overriding or modifying git hook configuration (core.hooksPath, hook.*, include.path or dynamic -c) \
             is refused in a managed workspace. {TELL_USER}"
        ),
        ws: ws_id,
        repo,
    }
}

fn check_git(env: &Env, sid: &str, call: &GitCall) -> R<Option<Refusal>> {
    // The checkout it acts on. `--git-dir`/`--work-tree` written out name it;
    // a computed one is a dynamic command.
    let dir = real_dir(&call.work_dir());
    let co_opt = checkout_of(env, &dir);
    if guard::overrides_git_hooks(call) || matches!(guard::classify(call), Action::HookConfig) {
        let ws_id = co_opt
            .as_ref()
            .map(|c| c.ws.row.id.clone())
            .or_else(|| env.world.root_of(&dir).map(|(w, _)| w.row.id.clone()))
            .or_else(|| (!call.dir_known).then(|| env.world.by_cwd(&env.cwd).map(|w| w.row.id.clone())).flatten());
        if ws_id.is_some() {
            return Ok(Some(hook_config_refusal(ws_id, co_opt.as_ref().map(Checkout::shown))));
        }
    }
    let Some(co) = co_opt else {
        if !call.dir_known
            && let Some(ws) = env.world.by_cwd(&env.cwd)
            && ws.cfg.bash.git_guard
        {
            let others: Vec<LeaseRow> = store::leases_ws(env.c, &ws.row.id)?
                .into_iter()
                .filter(|l| l.session != sid)
                .collect();
            if !others.is_empty() {
                return Ok(Some(Refusal {
                    rule: "dynamic",
                    reason: format!(
                        "tcas: A git command whose directory is computed is refused in workspace \"{}\": other \
                         sessions hold leases there ({}).\nWrite it out explicitly, so it can be checked.",
                        ws.row.name,
                        holders(&others)
                    ),
                    ws: Some(ws.row.id.clone()),
                    repo: None,
                }));
            }
        }
        return Ok(None);
    };
    let others = others_in(env, &co, sid)?;
    if others.is_empty() {
        match guard::classify(call) {
            Action::WorktreeRemove(t) | Action::WorktreeMove(t) => return worktree_target(env, sid, &t, call),
            Action::Submodule(k) => {
                let nested = others_under(env, &co, sid)?;
                if !nested.is_empty() {
                    return Ok(Some(refuse(
                        "submodule",
                        &co,
                        &nested,
                        &format!("git submodule {k}"),
                        &format!("It rewrites files in the submodules. {TELL_USER}"),
                    )));
                }
            }
            _ => {}
        }
        return Ok(None);
    }
    let mut call = call.clone();
    for _ in 0..8 {
        let action = if call.hook_config_override {
            Action::HookConfig
        } else if !call.dir_known {
            Action::Dynamic
        } else {
            guard::classify(&call)
        };
        let r = match action {
            Action::Allow => None,
            Action::HookConfig => Some(hook_config_refusal(Some(co.ws.row.id.clone()), Some(co.shown()))),
            Action::AddAll => Some(refuse(
                "add_all",
                &co,
                &others,
                "git add -A / --all / -u / .",
                "Add only the files you changed:  git add <path>…   or commit them with:  tcas commit -m \"…\"",
            )),
            Action::AddPaths(ps) => {
                let keys = pathspec_keys(&co, &call.dir, &ps);
                let cand: Vec<&LeaseRow> = overlapping(&others, &keys);
                let non_prefix: Vec<&LeaseRow> = cand.iter().copied().filter(|l| !l.is_prefix).collect();
                let dirty = engine::dirty_of(env, co.ws, &non_prefix);
                let hit: Vec<&LeaseRow> = cand
                    .into_iter()
                    .filter(|l| {
                        // A directory lease held by another session is always protected;
                        // a specific file path named in `git add <file>` is protected if leased;
                        // a directory `git add <dir>/` is blocked when a file lease under it is dirty.
                        if l.is_prefix {
                            return true;
                        }
                        let named_directly = keys.iter().any(|(k, is_dir)| !*is_dir && lease::covers(&l.path_key, l.is_prefix, k, false));
                        named_directly || dirty.contains(&(l.root.clone(), l.path_key.clone()))
                    })
                    .collect();
                (!hit.is_empty()).then(|| {
                    let shown = co.shown();
                    Refusal {
                        rule: "add_dir",
                        reason: format!(
                            "tcas: git add of these paths is refused in {shown}: they overlap paths other sessions hold:\n{}\n\
                             Add only the files you changed:  git add <path>…   or commit them with:  tcas commit -m \"…\"",
                            path_list(env, &co, &hit)
                        ),
                        ws: Some(co.ws.row.id.clone()),
                        repo: Some(shown),
                    }
                })
            }
            Action::CommitAll => Some(refuse(
                "commit_all",
                &co,
                &others,
                "git commit -a / --all",
                "It would commit their uncommitted work too. Commit only your own files:  tcas commit -m \"…\"",
            )),
            Action::CommitNoVerify => Some(refuse(
                "no_verify",
                &co,
                &others,
                "git commit --no-verify / -n",
                "It skips the check that keeps other sessions' files out of your commit. Remove it, or use:  tcas commit -m \"…\"",
            )),
            Action::CommitStaged { .. } => {
                let mine = store::leases_session(env.c, sid)?;
                let ci = co.ws.ci(&co.root);
                let staged = env.d.git.staged(&co.abs);
                let foreign: Vec<String> = staged
                    .iter()
                    .filter(|p| {
                        let k = relpath::key(&relpath::join(&co.dir, p), ci);
                        !mine.iter().any(|l| l.workspace == co.ws.row.id && l.root == co.root && lease::covers(&l.path_key, l.is_prefix, &k, false))
                    })
                    .cloned()
                    .collect();
                (!foreign.is_empty()).then(|| {
                    let shown = co.shown();
                    Refusal {
                        rule: "commit_staged",
                        reason: format!(
                            "tcas: git commit without paths is refused in {shown}: the index holds files that are not under \
                             this session's leases ({}), and other sessions are working there ({}). Commit only your own \
                             files:  tcas commit -m \"…\"",
                            foreign.iter().take(5).cloned().collect::<Vec<_>>().join(", "),
                            holders(&others)
                        ),
                        ws: Some(co.ws.row.id.clone()),
                        repo: Some(shown),
                    }
                })
            }
            Action::CommitPaths(ps) => {
                let keys = pathspec_keys(&co, &call.dir, &ps);
                let mine = store::leases_session(env.c, sid)?;
                let outside_mine = keys.iter().any(|(k, is_dir)| {
                    !mine.iter().any(|l| l.workspace == co.ws.row.id && l.root == co.root && lease::covers(&l.path_key, l.is_prefix, k, *is_dir))
                });
                let hit = overlapping(&others, &keys);
                (outside_mine || !hit.is_empty()).then(|| {
                    let shown = co.shown();
                    Refusal {
                        rule: "commit_paths",
                        reason: format!(
                            "tcas: git commit of these paths is refused in {shown}: they cover files that are not under \
                             this session's leases{}.\nCommit only your own files:  tcas commit -m \"…\"",
                            if hit.is_empty() { String::new() } else { format!(":\n{}", path_list(env, &co, &hit)) }
                        ),
                        ws: Some(co.ws.row.id.clone()),
                        repo: Some(shown),
                    }
                })
            }
            Action::StashSave => Some(refuse(
                "stash",
                &co,
                &others,
                "git stash",
                "It would take their uncommitted changes out of the working tree too. Leave the changes where they are.",
            )),
            Action::ResetHard => Some(refuse(
                "reset_hard",
                &co,
                &others,
                "git reset --hard / --merge / --keep",
                "It would discard their uncommitted changes. To undo your own changes:  git restore <path>…",
            )),
            Action::RestorePaths(ps) => {
                let keys = pathspec_keys(&co, &call.dir, &ps);
                let mine = store::leases_session(env.c, sid)?;
                let outside_mine = keys.iter().any(|(k, is_dir)| {
                    !mine.iter().any(|l| l.workspace == co.ws.row.id && l.root == co.root && lease::covers(&l.path_key, l.is_prefix, k, *is_dir))
                });
                let hit = overlapping(&others, &keys);
                (outside_mine || !hit.is_empty()).then(|| {
                    let shown = co.shown();
                    Refusal {
                        rule: "restore",
                        reason: format!(
                            "tcas: restoring these paths is refused in {shown}: they cover files that are not under this \
                             session's leases{}.\nRestore only paths you hold:  git restore <path>…",
                            if hit.is_empty() { String::new() } else { format!(":\n{}", path_list(env, &co, &hit)) }
                        ),
                        ws: Some(co.ws.row.id.clone()),
                        repo: Some(shown),
                    }
                })
            }
            Action::TouchPaths { sub, paths } => {
                let keys = pathspec_keys(&co, &call.dir, &paths);
                let mine = store::leases_session(env.c, sid)?;
                let outside_mine = keys.iter().any(|(k, is_dir)| {
                    !mine.iter().any(|l| l.workspace == co.ws.row.id && l.root == co.root && lease::covers(&l.path_key, l.is_prefix, k, *is_dir))
                });
                let hit = overlapping(&others, &keys);
                (outside_mine || !hit.is_empty()).then(|| {
                    let shown = co.shown();
                    Refusal {
                        rule: "modify_paths",
                        reason: format!(
                            "tcas: git {sub} on these paths is refused in {shown}: they cover files that are not under \
                             this session's leases{}.\nAcquire leases on the paths first:  tcas lease acquire <path>…",
                            if hit.is_empty() { String::new() } else { format!(":\n{}", path_list(env, &co, &hit)) }
                        ),
                        ws: Some(co.ws.row.id.clone()),
                        repo: Some(shown),
                    }
                })
            }
            Action::Discard => Some(refuse("discard", &co, &others, "git checkout -f / switch --discard-changes", TELL_USER)),
            Action::Clean => Some(refuse(
                "clean",
                &co,
                &others,
                "git clean",
                "It would delete files other sessions created. Delete your own new files by name.",
            )),
            Action::Switch => Some(refuse(
                "switch",
                &co,
                &others,
                "Switching branches",
                &format!("It changes the files they are working on. {TELL_USER}"),
            )),
            Action::CheckoutPaths { first, paths } => {
                // `git checkout <tree-ish> <paths>`, or every word a path.
                let mut args = vec![tcas_core::shell::Word::Lit("--".into())];
                if !env.d.git.is_commit(&co.abs, &first) {
                    args.push(tcas_core::shell::Word::Lit(first));
                }
                args.extend(paths.into_iter().map(tcas_core::shell::Word::Lit));
                call.args = args;
                continue;
            }
            Action::CheckoutName(n) => {
                if env.d.git.is_commit(&co.abs, &n) {
                    Some(refuse(
                        "switch",
                        &co,
                        &others,
                        "Switching branches",
                        &format!("It changes the files they are working on. {TELL_USER}"),
                    ))
                } else {
                    call.args = vec![tcas_core::shell::Word::Lit("--".into()), tcas_core::shell::Word::Lit(n)];
                    continue;
                }
            }
            Action::Rewrite(sub) => Some(refuse(
                "rewrite",
                &co,
                &others,
                &format!("git {sub}"),
                &format!("It rewrites files they are working on. {TELL_USER}"),
            )),
            Action::WorktreeRemove(t) | Action::WorktreeMove(t) => return worktree_target(env, sid, &t, &call),
            Action::Submodule(k) => Some(refuse(
                "submodule",
                &co,
                &others,
                &format!("git submodule {k}"),
                &format!("It rewrites files in the submodules. {TELL_USER}"),
            )),
            Action::Dynamic => Some(refuse(
                "dynamic",
                &co,
                &others,
                "A git command whose subcommand, paths or directory are computed",
                "Write it out explicitly (no variables, $(…), xargs or eval), so it can be checked.",
            )),
            Action::Unknown(name) => {
                let def = guard::alias_in_config(&call, &name)
                    .map(str::to_string)
                    .or_else(|| env.d.git.config_get(&co.abs, &format!("alias.{name}")));
                match def {
                    None => None,
                    Some(d) => match guard::expand_alias(&call, &d) {
                        Some(next) => {
                            call = next;
                            continue;
                        }
                        None => Some(refuse(
                            "dynamic",
                            &co,
                            &others,
                            &format!("The git alias {name} (a shell command)"),
                            "Write out the git commands it runs, so they can be checked.",
                        )),
                    },
                }
            }
        };
        return Ok(r);
    }
    Ok(Some(refuse("dynamic", &co, &others, "This git alias", "Write out the git command it stands for.")))
}

/// `git worktree remove/move <dir>`: refused when the target checkout holds
/// other sessions' leases, wherever the command runs from.
fn worktree_target(env: &Env, sid: &str, target: &str, call: &GitCall) -> R<Option<Refusal>> {
    let abs = shell::join_dir(&call.dir, target);
    let abs = std::fs::canonicalize(&abs).map(|p| fsys::to_str(&p)).unwrap_or(abs);
    let Some(co) = checkout_of(env, &abs) else { return Ok(None) };
    let ci = co.ws.ci(&co.root);
    let target = fsys::to_str(&co.abs);
    // Judged by the target, even when it is the checkout the command runs in.
    if !(abspath::contains(&target, &abs, ci) && abspath::contains(&abs, &target, ci)) {
        return Ok(None);
    }
    let others = others_in(env, &co, sid)?;
    Ok((!others.is_empty()).then(|| {
        refuse(
            "worktree",
            &co,
            &others,
            "Removing or moving this worktree",
            &format!("Other sessions are working in it. {TELL_USER}"),
        )
    }))
}

/// Records a refusal.
pub fn record(env: &Env, sid: &str, r: &Refusal, command: &str) -> R<()> {
    let ws = r.ws.clone().or_else(|| env.world.by_cwd(&env.cwd).map(|w| w.row.id.clone()));
    let one: String = command.chars().take(500).collect();
    let mut payload = json!({ "rule": r.rule, "command": one });
    if let Some(repo) = &r.repo {
        payload["repo"] = json!(repo);
    }
    env.event(ws.as_deref(), Some(sid), "bash.blocked", payload)
}
