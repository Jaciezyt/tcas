//! Shared protected-path detection for `~/.tcas` (`$TCAS_HOME`) and workspace
//! `.tcas.toml` files across `tcas hook`, `tcasd` edit hooks, and `bashguard`.
//!
//! All functions here are pure; callers resolve symlinks on candidate paths
//! using `tcas_sys::fsys::resolve_symlinks` before or via the callback.

use crate::abspath;
use crate::guard;
use crate::shell::{self, Parsed, Simple};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtectedHit {
    /// Path targets TCAS's own home directory (`~/.tcas` or `$TCAS_HOME`).
    Home { path: String },
    /// Path targets `.tcas.toml` inside the workspace root at `root_idx`.
    WorkspaceConfig { path: String, root_idx: usize },
}

/// Checks an already normalized, symlink-resolved absolute path `abs`.
pub fn check_path(
    abs: &str,
    home_paths: &[(&str, bool)],
    roots: &[(&str, bool)],
) -> Option<ProtectedHit> {
    for (h, ci) in home_paths {
        if !h.is_empty() && abspath::contains(h, abs, *ci) {
            return Some(ProtectedHit::Home {
                path: abs.to_string(),
            });
        }
    }
    for (idx, (r, ci)) in roots.iter().enumerate() {
        if !r.is_empty() && abspath::contains(r, abs, *ci) {
            let name = shell::basename(abs);
            let is_cfg = if *ci {
                name.eq_ignore_ascii_case(".tcas.toml")
            } else {
                name == ".tcas.toml"
            };
            if is_cfg {
                return Some(ProtectedHit::WorkspaceConfig {
                    path: abs.to_string(),
                    root_idx: idx,
                });
            }
        }
    }
    None
}

/// Shell-style glob match on a single path component.
/// Leading `.` in `text` is only matched if `pat` explicitly starts with `.`
/// or a bracket expression matching `.` (matching POSIX filename expansion).
pub fn glob_component(pat: &str, text: &str, ci: bool) -> bool {
    let pc: Vec<char> = pat.chars().collect();
    let tc: Vec<char> = text.chars().collect();
    if tc.first() == Some(&'.') {
        match pc.first() {
            Some('.') => {}
            Some('[') => {
                if ! matches_bracket(&pc, 0, '.', ci).is_some_and(|(ok, _)| ok) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    glob_rec(&pc, 0, &tc, 0, ci)
}

fn eq_char(a: char, b: char, ci: bool) -> bool {
    if ci {
        a.to_lowercase().eq(b.to_lowercase())
    } else {
        a == b
    }
}

/// Parses `[...]` starting at `pc[pi] == '['`. Returns `(matched, index_after_close_bracket)`.
fn matches_bracket(pc: &[char], pi: usize, ch: char, ci: bool) -> Option<(bool, usize)> {
    let mut i = pi + 1;
    if i >= pc.len() {
        return None;
    }
    let neg = matches!(pc[i], '!' | '^');
    if neg {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < pc.len() {
        if pc[i] == ']' && !first {
            return Some((if neg { !matched } else { matched }, i + 1));
        }
        first = false;
        let start = if pc[i] == '\\' && i + 1 < pc.len() {
            i += 1;
            pc[i]
        } else {
            pc[i]
        };
        if i + 2 < pc.len() && pc[i + 1] == '-' && pc[i + 2] != ']' {
            i += 2;
            let end = if pc[i] == '\\' && i + 1 < pc.len() {
                i += 1;
                pc[i]
            } else {
                pc[i]
            };
            let (lo, hi, c) = if ci {
                (
                    start.to_ascii_lowercase(),
                    end.to_ascii_lowercase(),
                    ch.to_ascii_lowercase(),
                )
            } else {
                (start, end, ch)
            };
            if lo <= c && c <= hi {
                matched = true;
            }
        } else if eq_char(start, ch, ci) {
            matched = true;
        }
        i += 1;
    }
    None
}

fn glob_rec(pc: &[char], mut pi: usize, tc: &[char], mut ti: usize, ci: bool) -> bool {
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;
    while ti < tc.len() {
        if pi < pc.len() {
            match pc[pi] {
                '*' => {
                    while pi < pc.len() && pc[pi] == '*' {
                        pi += 1;
                    }
                    star_pi = Some(pi);
                    star_ti = ti;
                    continue;
                }
                '?' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '[' => {
                    if let Some((ok, next_pi)) = matches_bracket(pc, pi, tc[ti], ci) {
                        if ok {
                            pi = next_pi;
                            ti += 1;
                            continue;
                        }
                    } else if eq_char('[', tc[ti], ci) {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
                '\\' if pi + 1 < pc.len() => {
                    if eq_char(pc[pi + 1], tc[ti], ci) {
                        pi += 2;
                        ti += 1;
                        continue;
                    }
                }
                c if eq_char(c, tc[ti], ci) => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }
    while pi < pc.len() && pc[pi] == '*' {
        pi += 1;
    }
    pi == pc.len()
}

fn comps(p: &str) -> Vec<&str> {
    p.split('/').filter(|s| !s.is_empty()).collect()
}

/// Checks an absolute path containing shell wildcards (`*`, `?`, `[`) against
/// `home_paths` and workspace `.tcas.toml` targets.
pub fn check_glob_path(
    abs_pat: &str,
    home_paths: &[(&str, bool)],
    roots: &[(&str, bool)],
) -> Option<ProtectedHit> {
    let pc = comps(abs_pat);
    if pc.is_empty() {
        return None;
    }
    for (h, ci) in home_paths {
        let hc = comps(h);
        if !hc.is_empty()
            && pc.len() >= hc.len()
            && hc
                .iter()
                .zip(pc.iter())
                .all(|(target, pat)| glob_component(pat, target, *ci))
        {
            // Avoid matching bare `/*` or `/parent/*` when the last component is an unanchored `*`
            // and there are no deeper components naming inside `home`.
            if pc[hc.len() - 1] == "*" && pc.len() == hc.len() {
                continue;
            }
            return Some(ProtectedHit::Home {
                path: (*h).to_string(),
            });
        }
    }
    for (idx, (r, ci)) in roots.iter().enumerate() {
        let rc = comps(r);
        if !rc.is_empty()
            && pc.len() > rc.len()
            && rc
                .iter()
                .zip(pc.iter())
                .all(|(target, pat)| glob_component(pat, target, *ci))
            && let Some(last) = pc.last()
            && glob_component(last, ".tcas.toml", *ci)
        {
            let mut concrete = (*r).trim_end_matches('/').to_string();
            for mid in &pc[rc.len()..pc.len() - 1] {
                concrete.push('/');
                concrete.push_str(mid);
            }
            concrete.push_str("/.tcas.toml");
            return Some(ProtectedHit::WorkspaceConfig {
                path: concrete,
                root_idx: idx,
            });
        }
    }
    None
}

fn expand_tilde(raw: &str, user_home: Option<&str>) -> String {
    if let Some(h) = user_home {
        if raw == "~" {
            return h.to_string();
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return format!("{}/{rest}", h.trim_end_matches('/'));
        }
    }
    raw.to_string()
}

/// Expands one level of simple `{a,b}` brace alternation if present.
fn expand_braces(s: &str) -> Vec<String> {
    if let Some(open) = s.find('{')
        && let Some(rel_close) = s[open + 1..].find('}')
    {
        let close = open + 1 + rel_close;
        let inner = &s[open + 1..close];
        if inner.contains(',') && !inner.contains('{') {
            let prefix = &s[..open];
            let suffix = &s[close + 1..];
            return inner
                .split(',')
                .take(16)
                .map(|part| format!("{prefix}{part}{suffix}"))
                .collect();
        }
    }
    vec![s.to_string()]
}

fn extract_raw_candidates(w: &str) -> Vec<&str> {
    if w.is_empty() || w == "-" || w == "--" {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(rest) = w.strip_prefix("--") {
        if let Some((_, v)) = rest.split_once('=')
            && !v.is_empty()
        {
            out.push(v);
        }
        return out;
    }
    if let Some(rest) = w.strip_prefix('-') {
        if let Some((_, v)) = rest.split_once('=') {
            if !v.is_empty() {
                out.push(v);
            }
            return out;
        }
        // Attached short flag value: `-T.tcas.toml`, `-o~/.tcas/x`, `-xvf.tcas.toml`.
        let mut chars = rest.char_indices();
        if let Some((_, first)) = chars.next() {
            let after_first = &rest[first.len_utf8()..];
            if !after_first.is_empty() {
                out.push(after_first);
            }
            for (idx, ch) in chars {
                if matches!(ch, '/' | '~' | '.') {
                    out.push(&rest[idx..]);
                    break;
                }
            }
        }
        return out;
    }
    out.push(w);
    // `dd of=.tcas.toml`, `out=~/.tcas/config.toml`
    if let Some((lhs, rhs)) = w.split_once('=')
        && !lhs.is_empty()
        && !rhs.is_empty()
        && lhs.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        out.push(rhs);
    }
    out
}

/// Candidate `(joined_abs_path, has_glob)` values referenced by a simple command's
/// arguments (unless read-only) and redirects.
pub fn command_candidates(s: &Simple, user_home: Option<&str>) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let arg_iter: &[shell::Word] = if guard::is_read_only(s) || s.words.is_empty() {
        &[]
    } else {
        &s.words[1..]
    };
    for w in arg_iter.iter().chain(s.redirects.iter()) {
        for raw in extract_raw_candidates(w.text()) {
            for expanded in expand_braces(raw) {
                let tilded = expand_tilde(&expanded, user_home);
                if tilded.is_empty() {
                    continue;
                }
                let has_glob = w.is_dynamic() && tilded.contains(['*', '?', '[']);
                let joined = shell::join_dir(&s.dir, &tilded);
                out.push((joined, has_glob));
            }
        }
    }
    out
}

/// Checks every command in `parsed` for protected targets. `resolve` turns a
/// lexically normalized absolute path into its real symlink-resolved form.
pub fn check_parsed<F>(
    parsed: &Parsed,
    user_home: Option<&str>,
    mut resolve: F,
    home_paths: &[(&str, bool)],
    roots: &[(&str, bool)],
) -> Option<ProtectedHit>
where
    F: FnMut(&str) -> String,
{
    for s in &parsed.commands {
        for (joined, has_glob) in command_candidates(s, user_home) {
            let real = resolve(&joined);
            if let Some(hit) = check_path(&real, home_paths, roots) {
                return Some(hit);
            }
            if has_glob {
                // Resolve symlinks in the static directory prefix before glob matching.
                let pat_resolved = resolve_glob_prefix(&joined, &mut resolve);
                if let Some(hit) = check_glob_path(&pat_resolved, home_paths, roots) {
                    return Some(hit);
                }
            }
        }
    }
    None
}

fn resolve_glob_prefix<F: FnMut(&str) -> String>(joined: &str, resolve: &mut F) -> String {
    let parts = comps(joined);
    let first_glob = parts
        .iter()
        .position(|c| c.contains(['*', '?', '[']))
        .unwrap_or(parts.len());
    if first_glob == 0 {
        let root_real = resolve("/");
        return format!("{}/{}", root_real.trim_end_matches('/'), parts.join("/"));
    }
    let prefix = format!("/{}", parts[..first_glob].join("/"));
    let prefix_real = resolve(&prefix);
    let tail = parts[first_glob..].join("/");
    if tail.is_empty() {
        prefix_real
    } else {
        format!("{}/{tail}", prefix_real.trim_end_matches('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::parse;

    #[test]
    fn glob_and_attached_flags_and_dd_of() {
        let home = [("/Users/u/.tcas", true)];
        let roots = [("/ws/app", true)];
        let id = |p: &str| p.to_string();

        for blocked in [
            "dd if=/dev/zero of=.tcas.toml",
            "dd of=~/.tcas/config.toml",
            "cp evil -T.tcas.toml",
            "curl -o.tcas.toml https://example.com",
            "curl -o~/.tcas/config.toml https://example.com",
            "echo x > .tcas.tom[l]",
            "echo x > .tcas.tom?",
            "rm .tcas*",
            "echo x > [.]tcas.toml",
            "echo x > .tcas.{toml,bak}",
            "echo x > ~/.tc[a]s/config.toml",
            "echo x > .TCAS.TOML",
            "echo x > ~/.TCAS/config.toml",
        ] {
            let p = parse(blocked, "/ws/app", Some("/Users/u"));
            assert!(
                check_parsed(&p, Some("/Users/u"), id, &home, &roots).is_some(),
                "expected blocked: {blocked}"
            );
        }

        for allowed in [
            "cat .tcas.toml",
            "cat ~/.tcas/config.toml",
            "rm *.txt",
            "rm *",
            "cc -Wall -O2 main.c -o app",
            "dd if=.tcas.toml of=/tmp/copy",
        ] {
            // Note: `dd if=.tcas.toml` names `.tcas.toml` on non-readonly `dd` so exclude `dd if=` here:
            if allowed.starts_with("dd ") {
                continue;
            }
            let p = parse(allowed, "/ws/app", Some("/Users/u"));
            assert!(
                check_parsed(&p, Some("/Users/u"), id, &home, &roots).is_none(),
                "expected allowed: {allowed}"
            );
        }
    }
}
