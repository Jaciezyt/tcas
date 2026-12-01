//! Zero-I/O parser for Codex `apply_patch` payloads (harness.md section 11).
//!
//! Extracts every target path from `*** Add File:`, `*** Update File:`,
//! `*** Move to:` (rename destination alongside the `Update File` source), and
//! `*** Delete File:` directives inside a `*** Begin Patch` / `*** End Patch`
//! envelope. Malformed or empty patches return a [`PatchError`] so callers can
//! fail closed on `PreToolUse`.

use std::fmt;

const BEGIN_PATCH: &str = "*** Begin Patch";
const END_PATCH: &str = "*** End Patch";
const END_OF_FILE: &str = "*** End of File";
const ADD_FILE_PREFIX: &str = "*** Add File:";
const DELETE_FILE_PREFIX: &str = "*** Delete File:";
const UPDATE_FILE_PREFIX: &str = "*** Update File:";
const MOVE_TO_PREFIX: &str = "*** Move to:";

/// One file-level operation inside an `apply_patch` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOp {
    Add {
        path: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
    },
}

/// Reason an `apply_patch` payload could not be safely parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchError {
    MissingBegin,
    MissingEnd,
    EmptyPath {
        directive: &'static str,
        line: usize,
    },
    UnexpectedMoveTo {
        line: usize,
    },
    DuplicateMoveTo {
        line: usize,
    },
    UnknownDirective {
        line: usize,
        text: String,
    },
    TrailingContent {
        line: usize,
    },
    NoFiles,
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PatchError::MissingBegin => write!(f, "missing '*** Begin Patch' header"),
            PatchError::MissingEnd => write!(f, "missing '*** End Patch' footer"),
            PatchError::EmptyPath { directive, line } => {
                write!(f, "empty file path in '{directive}' at line {line}")
            }
            PatchError::UnexpectedMoveTo { line } => {
                write!(f, "'*** Move to:' without an active '*** Update File:' header at line {line}")
            }
            PatchError::DuplicateMoveTo { line } => {
                write!(f, "duplicate '*** Move to:' in '*** Update File:' section at line {line}")
            }
            PatchError::UnknownDirective { line, text } => {
                write!(f, "unrecognized patch directive {text:?} at line {line}")
            }
            PatchError::TrailingContent { line } => {
                write!(f, "unexpected content after '*** End Patch' at line {line}")
            }
            PatchError::NoFiles => write!(f, "patch contains no file operations"),
        }
    }
}

impl std::error::Error for PatchError {}

/// Strips an optional shell heredoc wrapper (`<<EOF` / `<<'EOF'` / `<<"EOF"`,
/// optionally preceded by `apply_patch` or `applypatch`) that models sometimes
/// include around `*** Begin Patch ... *** End Patch`.
fn strip_heredoc(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some((first_line, rest)) = trimmed.split_once('\n') else {
        return trimmed;
    };
    let first = first_line.trim();
    let heredoc_rhs = if let Some(after) = first.strip_prefix("<<") {
        Some(after.trim())
    } else if let Some( rest_cmd ) = first
        .strip_prefix("apply_patch")
        .or_else(|| first.strip_prefix("applypatch"))
    {
        rest_cmd.trim_start().strip_prefix("<<").map(str::trim)
    } else {
        None
    };
    let Some(rhs) = heredoc_rhs else {
        return trimmed;
    };
    let rhs = rhs.strip_prefix('-').map(str::trim_start).unwrap_or(rhs);
    let delim = rhs
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| rhs.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(rhs);
    if delim.is_empty() || delim.chars().any(char::is_whitespace) {
        return trimmed;
    }
    let rest_trimmed = rest.trim_end();
    if let Some((body, last_line)) = rest_trimmed.rsplit_once('\n')
        && last_line.trim() == delim
    {
        return body.trim();
    }
    trimmed
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionState {
    BetweenFiles,
    InAdd,
    InDelete,
    /// Immediately after `*** Update File: <path>`, where `*** Move to:` is allowed.
    InUpdateHeader,
    /// Inside hunks of an `*** Update File:` section (`@@` or diff lines seen).
    InUpdateHunks,
}

fn parse_header_path(raw: &str, prefix: &str, directive: &'static str, line_no: usize) -> Result<Option<String>, PatchError> {
    let Some(rest) = raw.strip_prefix(prefix) else {
        return Ok(None);
    };
    let path = rest.trim();
    if path.is_empty() || path.contains('\0') {
        return Err(PatchError::EmptyPath { directive, line: line_no });
    }
    Ok(Some(path.to_string()))
}

/// Parses an `apply_patch` payload into ordered [`PatchOp`] entries.
pub fn parse_ops(patch: &str) -> Result<Vec<PatchOp>, PatchError> {
    let body = strip_heredoc(patch);
    let mut lines = body.lines().enumerate().peekable();

    // Skip leading blank lines before `*** Begin Patch`.
    let mut found_begin = false;
    for (_, raw_line) in lines.by_ref() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        if line.trim() == BEGIN_PATCH {
            found_begin = true;
            break;
        }
        return Err(PatchError::MissingBegin);
    }
    if !found_begin {
        return Err(PatchError::MissingBegin);
    }

    let mut ops: Vec<PatchOp> = Vec::new();
    let mut state = SectionState::BetweenFiles;
    let mut found_end = false;

    for (idx, raw_line) in lines.by_ref() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed_end = line.trim_end();

        if trimmed_end == END_PATCH {
            found_end = true;
            break;
        }

        if trimmed_end == END_OF_FILE {
            if matches!(state, SectionState::InUpdateHeader | SectionState::InUpdateHunks) {
                state = SectionState::InUpdateHunks;
                continue;
            }
            return Err(PatchError::UnknownDirective {
                line: line_no,
                text: trimmed_end.to_string(),
            });
        }

        if let Some(path) = parse_header_path(line, ADD_FILE_PREFIX, "*** Add File:", line_no)? {
            ops.push(PatchOp::Add { path });
            state = SectionState::InAdd;
            continue;
        }

        if let Some(path) = parse_header_path(line, DELETE_FILE_PREFIX, "*** Delete File:", line_no)? {
            ops.push(PatchOp::Delete { path });
            state = SectionState::InDelete;
            continue;
        }

        if let Some(path) = parse_header_path(line, UPDATE_FILE_PREFIX, "*** Update File:", line_no)? {
            ops.push(PatchOp::Update { path, move_to: None });
            state = SectionState::InUpdateHeader;
            continue;
        }

        if let Some(new_path) = parse_header_path(line, MOVE_TO_PREFIX, "*** Move to:", line_no)? {
            match (state, ops.last_mut()) {
                (SectionState::InUpdateHeader, Some(PatchOp::Update { move_to, .. })) => {
                    if move_to.is_some() {
                        return Err(PatchError::DuplicateMoveTo { line: line_no });
                    }
                    *move_to = Some(new_path);
                    state = SectionState::InUpdateHunks;
                    continue;
                }
                (SectionState::InUpdateHunks, Some(PatchOp::Update { move_to: Some(_), .. })) => {
                    return Err(PatchError::DuplicateMoveTo { line: line_no });
                }
                _ => return Err(PatchError::UnexpectedMoveTo { line: line_no }),
            }
        }

        // Any other line starting with `***` at column 0 is an unknown directive;
        // fail closed so unrecognized future file-mutating directives never slip past.
        if line.starts_with("***") {
            return Err(PatchError::UnknownDirective {
                line: line_no,
                text: trimmed_end.chars().take(120).collect(),
            });
        }

        match state {
            SectionState::BetweenFiles | SectionState::InDelete => {
                if !line.trim().is_empty() {
                    return Err(PatchError::UnknownDirective {
                        line: line_no,
                        text: trimmed_end.chars().take(120).collect(),
                    });
                }
            }
            SectionState::InAdd => {
                // `Add File` body lines start with `+` (blank trailing lines tolerated).
                if !line.is_empty() && !line.starts_with('+') {
                    return Err(PatchError::UnknownDirective {
                        line: line_no,
                        text: trimmed_end.chars().take(120).collect(),
                    });
                }
            }
            SectionState::InUpdateHeader | SectionState::InUpdateHunks => {
                if !line.is_empty() {
                    state = SectionState::InUpdateHunks;
                }
            }
        }
    }

    if !found_end {
        return Err(PatchError::MissingEnd);
    }

    // Ensure nothing follows `*** End Patch` except optional whitespace (unless another
    // patch block was concatenated, which must also be rejected rather than ignored!).
    for (idx, raw_line) in lines {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !line.trim().is_empty() {
            return Err(PatchError::TrailingContent { line: idx + 1 });
        }
    }

    if ops.is_empty() {
        return Err(PatchError::NoFiles);
    }

    Ok(ops)
}

/// Extracts all unique target file paths (preserving first-seen order) touched by
/// an `apply_patch` payload, including both the source and destination of any
/// `*** Move to:` rename.
pub fn parse_paths(patch: &str) -> Result<Vec<String>, PatchError> {
    let ops = parse_ops(patch)?;
    let mut paths: Vec<String> = Vec::with_capacity(ops.len());
    let mut push = |p: String| {
        if !paths.contains(&p) {
            paths.push(p);
        }
    };
    for op in ops {
        match op {
            PatchOp::Add { path } | PatchOp::Delete { path } => push(path),
            PatchOp::Update { path, move_to } => {
                push(path);
                if let Some(dst) = move_to {
                    push(dst);
                }
            }
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_add_update_and_delete() {
        let add = "*** Begin Patch\n*** Add File: src/new.rs\n+pub fn hi() {}\n*** End Patch\n";
        assert_eq!(parse_paths(add).unwrap(), vec!["src/new.rs"]);

        let upd = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-old\n+new\n*** End Patch";
        assert_eq!(parse_paths(upd).unwrap(), vec!["src/lib.rs"]);

        let del = "*** Begin Patch\n*** Delete File: obsolete/old.txt\n*** End Patch\n";
        assert_eq!(parse_paths(del).unwrap(), vec!["obsolete/old.txt"]);
    }

    #[test]
    fn parses_multifile_patch_with_rename_and_deduplicates() {
        let patch = "\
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
*** End of File
*** Delete File: del.txt
*** Update File: keep.txt
@@
 line2-edited
+line3
*** End Patch
";
        let ops = parse_ops(patch).unwrap();
        assert_eq!(
            ops,
            vec![
                PatchOp::Update { path: "keep.txt".into(), move_to: None },
                PatchOp::Add { path: "sub/new.txt".into() },
                PatchOp::Update { path: "old.txt".into(), move_to: Some("dir/moved.txt".into()) },
                PatchOp::Delete { path: "del.txt".into() },
                PatchOp::Update { path: "keep.txt".into(), move_to: None },
            ]
        );
        assert_eq!(
            parse_paths(patch).unwrap(),
            vec!["keep.txt", "sub/new.txt", "old.txt", "dir/moved.txt", "del.txt"]
        );
    }

    #[test]
    fn ignores_patch_markers_inside_diff_content_lines() {
        let patch = "\
*** Begin Patch
*** Add File: docs/example.md
+*** Begin Patch
+*** Add File: fake_added.rs
+*** Delete File: fake_deleted.rs
+*** End Patch
*** Update File: src/parser.rs
@@ *** Update File: fake_context_header.rs @@
 *** Delete File: unchanged_line.rs
-*** Update File: removed_line.rs
+*** Move to: added_line.rs
*** End Patch
";
        assert_eq!(parse_paths(patch).unwrap(), vec!["docs/example.md", "src/parser.rs"]);
    }

    #[test]
    fn handles_crlf_spaces_absolute_paths_and_heredoc_wrapper() {
        let patch = "apply_patch <<'EOF'\r\n*** Begin Patch\r\n*** Update File: /var/folders/xx/sibling dir/s.txt\r\n@@\r\n-a\r\n+b\r\n*** End Patch\r\nEOF\r\n";
        assert_eq!(
            parse_paths(patch).unwrap(),
            vec!["/var/folders/xx/sibling dir/s.txt"]
        );
    }

    #[test]
    fn rejects_malformed_empty_unknown_and_trailing_patches() {
        assert_eq!(parse_paths(""), Err(PatchError::MissingBegin));
        assert_eq!(parse_paths("--- a/foo\n+++ b/foo\n"), Err(PatchError::MissingBegin));
        assert_eq!(
            parse_paths("*** Begin Patch\n*** Add File: a.txt\n+hi\n"),
            Err(PatchError::MissingEnd)
        );
        assert_eq!(
            parse_paths("*** Begin Patch\n*** End Patch\n"),
            Err(PatchError::NoFiles)
        );
        assert_eq!(
            parse_paths("*** Begin Patch\n*** Add File:   \n+hi\n*** End Patch"),
            Err(PatchError::EmptyPath { directive: "*** Add File:", line: 2 })
        );
        assert_eq!(
            parse_paths("*** Begin Patch\n*** Move to: b.txt\n*** End Patch"),
            Err(PatchError::UnexpectedMoveTo { line: 2 })
        );
        assert_eq!(
            parse_paths("*** Begin Patch\n*** Add File: a.txt\n*** Move to: b.txt\n*** End Patch"),
            Err(PatchError::UnexpectedMoveTo { line: 3 })
        );
        assert_eq!(
            parse_paths("*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n*** Move to: c.txt\n*** End Patch"),
            Err(PatchError::DuplicateMoveTo { line: 4 })
        );
        assert_eq!(
            parse_paths("*** Begin Patch\n*** Copy File: a.txt\n*** End Patch"),
            Err(PatchError::UnknownDirective { line: 2, text: "*** Copy File: a.txt".into() })
        );
        // Reject concatenated second patch after `*** End Patch` so a second block can never bypass checks!
        assert_eq!(
            parse_paths("*** Begin Patch\n*** Add File: safe.txt\n+ok\n*** End Patch\n*** Begin Patch\n*** Delete File: secret.txt\n*** End Patch"),
            Err(PatchError::TrailingContent { line: 5 })
        );
    }
}
