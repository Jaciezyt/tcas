#!/bin/sh
# Standalone clean uninstaller for TCAS.
#
# Execution order (strictly ordered so no broken git hooks or stale harness
# plugin registrations remain):
#   1. Discover all registered workspaces/repositories and remove TCAS git hooks.
#   2. Uninstall Claude Code, AGY, and Codex plugins, caches, and config entries.
#   3. Stop running `tcasd` daemon.
#   4. Remove `$TCAS_HOME` (default: `~/.tcas`).
#   5. Remove `tcas` and `tcasd` binaries across standard install locations.
#   6. Print cleanup summary.

set -eu

usage() {
  cat <<'EOF'
Usage: uninstall.sh [OPTIONS]

Completely remove TCAS git hooks, harness plugins, background daemon, state
directory (`$TCAS_HOME`), and installed `tcas` / `tcasd` binaries.

Options:
  -y, --yes                   Skip interactive confirmation prompt.
  --purge-workspace-config    Also delete `.tcas.toml` files in managed workspace roots
                              (by default `.tcas.toml` files in user repos are preserved).
  -h, --help                  Show this help message.

Environment variables:
  TCAS_HOME          TCAS state directory to remove (default: ~/.tcas)
  TCAS_INSTALL_DIR   Custom binary installation directory to clean
EOF
}

log() {
  printf '==> %s\n' "$*"
}

warn() {
  printf 'warning: %s\n' "$*" >&2
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

if [ -n "${TCAS_SESSION:-}" ] || [ -n "${CLAUDE_CODE_SESSION_ID:-}" ] || [ -n "${ANTIGRAVITY_CONVERSATION_ID:-}" ] || [ -n "${ANTIGRAVITY_AGENT:-}" ] || [ -n "${CODEX_SESSION_ID:-}" ] || [ -n "${CODEX_THREAD_ID:-}" ]; then
  printf 'error: uninstall.sh is only for the user and cannot be run inside an agent session.\n' >&2
  exit 6
fi

[ -n "${HOME:-}" ] || die "HOME environment variable is not set"

expand_tilde() {
  case "$1" in
    "~") printf '%s\n' "${HOME}" ;;
    "~/"*) printf '%s/%s\n' "${HOME}" "${1#~/}" ;;
    *) printf '%s\n' "$1" ;;
  esac
}

ASSUME_YES=0
PURGE_WS_CONFIG=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    -y|--yes)
      ASSUME_YES=1
      shift
      ;;
    --purge-workspace-config)
      PURGE_WS_CONFIG=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option '$1' (run with --help for usage)"
      ;;
  esac
done

TCAS_HOME_DIR="$(expand_tilde "${TCAS_HOME:-${HOME}/.tcas}")"
TCAS_HOME_DIR="${TCAS_HOME_DIR%/}"
[ -n "${TCAS_HOME_DIR}" ] || die "resolved TCAS_HOME is empty"
[ "${TCAS_HOME_DIR}" != "/" ] || die "refusing to remove '/' as TCAS_HOME"
HOME_NORM="${HOME%/}"
[ "${TCAS_HOME_DIR}" != "${HOME_NORM}" ] || die "refusing to remove HOME ('${HOME}') as TCAS_HOME"

TCAS_HOME="${TCAS_HOME_DIR}"
export TCAS_HOME

SYSTEM_BIN_DIR="${TCAS_SYSTEM_BIN_DIR:-/usr/local/bin}"

if [ "${ASSUME_YES}" -eq 0 ]; then
  if [ ! -t 0 ]; then
    die "non-interactive stdin detected; pass --yes to confirm uninstallation"
  fi
  printf 'This will remove TCAS git hooks, Claude/AGY/Codex plugins, stop tcasd, delete %s, and remove tcas/tcasd binaries.\n' "${TCAS_HOME_DIR}"
  if [ "${PURGE_WS_CONFIG}" -eq 1 ]; then
    printf 'Workspace .tcas.toml files in registered roots will ALSO be deleted (--purge-workspace-config).\n'
  else
    printf 'Workspace .tcas.toml files in user repositories will be preserved.\n'
  fi
  printf 'Proceed with TCAS uninstallation? [y/N]: '
  read -r answer || answer=""
  case "${answer}" in
    y|Y|yes|YES) ;;
    *)
      printf 'Aborted.\n'
      exit 0
      ;;
  esac
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/tcas-uninstall.XXXXXX")"
trap 'rm -rf "${TMP_DIR}"' EXIT INT TERM

ROOTS_RAW="${TMP_DIR}/roots.raw"
REPOS_RAW="${TMP_DIR}/repos.raw"
HOOKS_CLEANED="${TMP_DIR}/hooks.cleaned"
KEPT_TOMLS="${TMP_DIR}/tomls.kept"
PURGED_TOMLS="${TMP_DIR}/tomls.purged"
BINS_REMOVED="${TMP_DIR}/bins.removed"
PLUGINS_CLEANED="${TMP_DIR}/plugins.cleaned"
: > "${ROOTS_RAW}"
: > "${REPOS_RAW}"
: > "${HOOKS_CLEANED}"
: > "${KEPT_TOMLS}"
: > "${PURGED_TOMLS}"
: > "${BINS_REMOVED}"
: > "${PLUGINS_CLEANED}"

find_tcas_bin() {
  if command -v tcas >/dev/null 2>&1; then
    command -v tcas
    return 0
  fi
  for dir in \
    "${TCAS_INSTALL_DIR:-}" \
    "${HOME}/.local/bin" \
    "${HOME}/.cargo/bin" \
    "${HOME}/.atc/bin" \
    "${SYSTEM_BIN_DIR}"
  do
    [ -n "${dir}" ] || continue
    d="$(expand_tilde "${dir}")"
    if [ -x "${d}/tcas" ]; then
      printf '%s\n' "${d}/tcas"
      return 0
    fi
  done
  return 1
}

TCAS_BIN="$(find_tcas_bin || true)"

append_line_if_nonempty() {
  val="$1"
  file="$2"
  if [ -n "${val}" ]; then
    printf '%s\n' "${val}" >> "${file}"
  fi
}

# ---------------------------------------------------------------------------
# Step 1: Discover all registered workspaces/repos & remove TCAS git hooks
# ---------------------------------------------------------------------------
log "Step 1/5: Discovering registered workspaces and removing TCAS git hooks"

WS_LIST_JSON="${TMP_DIR}/workspace_list.json"
if [ -n "${TCAS_BIN}" ] && [ -d "${TCAS_HOME_DIR}" ]; then
  if "${TCAS_BIN}" --json workspace list > "${WS_LIST_JSON}" 2>/dev/null; then
    :
  else
    rm -f "${WS_LIST_JSON}"
  fi
fi

if command -v python3 >/dev/null 2>&1; then
  python3 - "${WS_LIST_JSON}" "${TCAS_HOME_DIR}/workspaces.json" "${TCAS_HOME_DIR}/tcas.db" "${ROOTS_RAW}" "${REPOS_RAW}" <<'PY' || true
import json
import os
import sqlite3
import sys

ws_list_path, ws_json_path, db_path, roots_out, repos_out = sys.argv[1:6]
roots = []
repos = []

if os.path.isfile(ws_list_path):
    try:
        with open(ws_list_path, "r", encoding="utf-8") as f:
            data = json.load(f)
        if isinstance(data, list):
            for ws in data:
                if not isinstance(ws, dict):
                    continue
                for rt in ws.get("roots") or []:
                    if isinstance(rt, dict) and isinstance(rt.get("path"), str):
                        roots.append(rt["path"])
                for rp in ws.get("repos") or []:
                    if isinstance(rp, dict) and isinstance(rp.get("abs"), str):
                        repos.append(rp["abs"])
    except Exception:
        pass

if os.path.isfile(ws_json_path):
    try:
        with open(ws_json_path, "r", encoding="utf-8") as f:
            data = json.load(f)
        if isinstance(data, dict):
            for ws in data.get("workspaces") or []:
                if not isinstance(ws, dict):
                    continue
                for rt in ws.get("roots") or []:
                    if isinstance(rt, dict) and isinstance(rt.get("path"), str):
                        roots.append(rt["path"])
    except Exception:
        pass

if os.path.isfile(db_path):
    try:
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
        cur = conn.cursor()
        try:
            for (p,) in cur.execute("SELECT path FROM root"):
                if isinstance(p, str) and p:
                    roots.append(p)
        except Exception:
            pass
        try:
            q = """
                SELECT CASE
                    WHEN rp.dir = '' OR rp.dir = '.' THEN rt.path
                    WHEN rp.dir LIKE '/%' THEN rp.dir
                    ELSE rt.path || '/' || rp.dir
                END
                FROM repo rp
                JOIN root rt ON rp.workspace = rt.workspace AND rp.root = rt.name
            """
            for (p,) in cur.execute(q):
                if isinstance(p, str) and p:
                    repos.append(p)
        except Exception:
            pass
        conn.close()
    except Exception:
        pass

with open(roots_out, "a", encoding="utf-8") as f:
    for r in roots:
        f.write(r + "\n")

with open(repos_out, "a", encoding="utf-8") as f:
    for r in repos:
        f.write(r + "\n")
PY
else
  if [ -f "${WS_LIST_JSON}" ]; then
    sed -n 's/.*"path"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${WS_LIST_JSON}" >> "${ROOTS_RAW}" || true
    sed -n 's/.*"abs"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${WS_LIST_JSON}" >> "${REPOS_RAW}" || true
  fi
  if [ -f "${TCAS_HOME_DIR}/workspaces.json" ]; then
    # Extract root paths inside workspaces (skip exempt entries which use "dir", not "path").
    sed -n 's/.*"path"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${TCAS_HOME_DIR}/workspaces.json" >> "${ROOTS_RAW}" || true
  fi
fi

if command -v sqlite3 >/dev/null 2>&1 && [ -f "${TCAS_HOME_DIR}/tcas.db" ]; then
  sqlite3 "${TCAS_HOME_DIR}/tcas.db" "SELECT path FROM root;" >> "${ROOTS_RAW}" 2>/dev/null || true
  sqlite3 "${TCAS_HOME_DIR}/tcas.db" "SELECT CASE WHEN rp.dir = '' OR rp.dir = '.' THEN rt.path WHEN rp.dir LIKE '/%' THEN rp.dir ELSE rt.path || '/' || rp.dir END FROM repo rp JOIN root rt ON rp.workspace = rt.workspace AND rp.root = rt.name;" >> "${REPOS_RAW}" 2>/dev/null || true
fi

ROOTS_UNIQ="${TMP_DIR}/roots.uniq"
awk 'NF > 0 && !seen[$0]++' "${ROOTS_RAW}" > "${ROOTS_UNIQ}"

while IFS= read -r root_dir; do
  [ -n "${root_dir}" ] || continue
  if [ -d "${root_dir}" ]; then
    append_line_if_nonempty "${root_dir}" "${REPOS_RAW}"
    if command -v git >/dev/null 2>&1; then
      top="$(git -C "${root_dir}" rev-parse --show-toplevel 2>/dev/null || true)"
      append_line_if_nonempty "${top}" "${REPOS_RAW}"
    fi
  fi
done < "${ROOTS_UNIQ}"

REPOS_UNIQ="${TMP_DIR}/repos.uniq"
awk 'NF > 0 && !seen[$0]++' "${REPOS_RAW}" > "${REPOS_UNIQ}"

HOOKS_GITCONFIG="${TCAS_HOME_DIR}/git-hooks.gitconfig"
REAL_HOOKS_GITCONFIG=""
if [ -d "${TCAS_HOME_DIR}" ]; then
  real_home="$(CDPATH= cd -- "${TCAS_HOME_DIR}" 2>/dev/null && pwd -P || true)"
  if [ -n "${real_home}" ] && [ "${real_home}/git-hooks.gitconfig" != "${HOOKS_GITCONFIG}" ]; then
    REAL_HOOKS_GITCONFIG="${real_home}/git-hooks.gitconfig"
  fi
fi

while IFS= read -r repo_dir; do
  [ -n "${repo_dir}" ] || continue
  [ -d "${repo_dir}" ] || continue
  if command -v git >/dev/null 2>&1 && git -C "${repo_dir}" rev-parse --git-dir >/dev/null 2>&1; then
    had_hook=0
    existing_inc="$(git -C "${repo_dir}" config --local --get-all include.path 2>/dev/null || true)"
    case "
${existing_inc}
" in
      *"
${HOOKS_GITCONFIG}
"*|*"git-hooks.gitconfig
"*)
        had_hook=1
        ;;
    esac
    if [ -n "${REAL_HOOKS_GITCONFIG}" ]; then
      case "
${existing_inc}
" in
        *"
${REAL_HOOKS_GITCONFIG}
"*)
          had_hook=1
          ;;
      esac
    fi

    if [ -n "${TCAS_BIN}" ]; then
      "${TCAS_BIN}" git-hooks remove "${repo_dir}" >/dev/null 2>&1 || true
    fi
    git -C "${repo_dir}" config --local --fixed-value --unset-all include.path "${HOOKS_GITCONFIG}" >/dev/null 2>&1 || true
    if [ -n "${REAL_HOOKS_GITCONFIG}" ]; then
      git -C "${repo_dir}" config --local --fixed-value --unset-all include.path "${REAL_HOOKS_GITCONFIG}" >/dev/null 2>&1 || true
    fi

    if [ "${had_hook}" -eq 1 ]; then
      append_line_if_nonempty "${repo_dir}" "${HOOKS_CLEANED}"
    fi
  fi
done < "${REPOS_UNIQ}"

while IFS= read -r root_dir; do
  [ -n "${root_dir}" ] || continue
  toml_file="${root_dir}/.tcas.toml"
  if [ -f "${toml_file}" ]; then
    if [ "${PURGE_WS_CONFIG}" -eq 1 ]; then
      if rm -f "${toml_file}"; then
        append_line_if_nonempty "${toml_file}" "${PURGED_TOMLS}"
      else
        warn "failed to remove ${toml_file}"
      fi
    else
      append_line_if_nonempty "${toml_file}" "${KEPT_TOMLS}"
    fi
  fi
done < "${ROOTS_UNIQ}"

# ---------------------------------------------------------------------------
# Step 2: Uninstall all agent plugins (CLI + directory & config fallback)
# ---------------------------------------------------------------------------
log "Step 2/5: Uninstalling Claude Code, AGY, and Codex plugins"

CODEX_HOME_DIR="$(expand_tilde "${CODEX_HOME:-${HOME}/.codex}")"
CODEX_HOME_DIR="${CODEX_HOME_DIR%/}"

if [ -n "${TCAS_BIN}" ]; then
  if CODEX_HOME="${CODEX_HOME_DIR}" "${TCAS_BIN}" plugin uninstall all >/dev/null 2>&1; then
    append_line_if_nonempty "tcas plugin uninstall all" "${PLUGINS_CLEANED}"
  fi
else
  if command -v claude >/dev/null 2>&1; then
    claude plugin uninstall tcas@tcas >/dev/null 2>&1 || true
    claude plugin marketplace remove tcas >/dev/null 2>&1 || true
  fi
  if command -v agy >/dev/null 2>&1; then
    agy plugin uninstall tcas >/dev/null 2>&1 || true
  fi
  if command -v codex >/dev/null 2>&1; then
    CODEX_HOME="${CODEX_HOME_DIR}" codex plugin remove tcas@tcas --json >/dev/null 2>&1 || true
    CODEX_HOME="${CODEX_HOME_DIR}" codex plugin marketplace remove tcas --json >/dev/null 2>&1 || true
  fi
fi

for pdir in \
  "${TCAS_HOME_DIR}/plugins/claude" \
  "${TCAS_HOME_DIR}/plugins/.claude-plugin" \
  "${TCAS_HOME_DIR}/plugins/tcas" \
  "${TCAS_HOME_DIR}/plugins/codex" \
  "${TCAS_HOME_DIR}/plugins/codex-marketplace" \
  "${HOME}/.claude/plugins/cache/tcas" \
  "${HOME}/.claude/plugins/marketplaces/tcas" \
  "${HOME}/.gemini/config/plugins/tcas" \
  "${CODEX_HOME_DIR}/plugins/cache/tcas" \
  "${CODEX_HOME_DIR}/plugins/marketplaces/tcas"
do
  if [ -e "${pdir}" ] || [ -L "${pdir}" ]; then
    rm -rf "${pdir}"
    append_line_if_nonempty "${pdir}" "${PLUGINS_CLEANED}"
  fi
done

if command -v python3 >/dev/null 2>&1; then
  python3 - "${HOME}" "${CODEX_HOME_DIR}" "${PLUGINS_CLEANED}" <<'PY' || true
import json
import os
import re
import sys
import tempfile

uhome, codex_dir, cleaned_log = sys.argv[1:4]

def edit_json(path, mutator):
    if not os.path.isfile(path):
        return
    try:
        with open(path, "r", encoding="utf-8") as f:
            data = json.load(f)
    except Exception:
        return
    if not mutator(data):
        return
    parent = os.path.dirname(path) or "."
    fd, tmp_path = tempfile.mkstemp(prefix=".tcas-clean-", dir=parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(data, f, indent=2)
            f.write("\n")
        os.replace(tmp_path, path)
        with open(cleaned_log, "a", encoding="utf-8") as logf:
            logf.write(path + "\n")
    except Exception:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass

def clean_installed(v):
    changed = False
    if isinstance(v, dict):
        if "tcas@tcas" in v:
            del v["tcas@tcas"]
            changed = True
        plugins = v.get("plugins")
        if isinstance(plugins, dict):
            for k in ("tcas@tcas", "tcas"):
                if k in plugins:
                    del plugins[k]
                    changed = True
        elif isinstance(plugins, list):
            before = len(plugins)
            plugins[:] = [
                it for it in plugins
                if not (
                    isinstance(it, dict)
                    and (
                        it.get("id") in ("tcas@tcas", "tcas")
                        or (it.get("name") == "tcas" and it.get("marketplace") == "tcas")
                    )
                )
            ]
            if len(plugins) != before:
                changed = True
    elif isinstance(v, list):
        before = len(v)
        v[:] = [
            it for it in v
            if not (
                isinstance(it, dict)
                and (
                    it.get("id") in ("tcas@tcas", "tcas")
                    or (it.get("name") == "tcas" and it.get("marketplace") == "tcas")
                )
            )
        ]
        if len(v) != before:
            changed = True
    return changed

def clean_known_mkts(v):
    changed = False
    if isinstance(v, dict):
        if "tcas" in v:
            del v["tcas"]
            changed = True
        mkts = v.get("marketplaces")
        if isinstance(mkts, dict) and "tcas" in mkts:
            del mkts["tcas"]
            changed = True
        elif isinstance(mkts, list):
            before = len(mkts)
            mkts[:] = [it for it in mkts if not (isinstance(it, dict) and it.get("name") == "tcas")]
            if len(mkts) != before:
                changed = True
    elif isinstance(v, list):
        before = len(v)
        v[:] = [it for it in v if not (isinstance(it, dict) and it.get("name") == "tcas")]
        if len(v) != before:
            changed = True
    return changed

def clean_claude_settings(v):
    if not isinstance(v, dict):
        return False
    changed = False
    extra = v.get("extraKnownMarketplaces")
    if isinstance(extra, dict):
        for k in ("tcas", "tcas@tcas"):
            if k in extra:
                del extra[k]
                changed = True
    enabled = v.get("enabledPlugins")
    if isinstance(enabled, dict):
        for k in ("tcas@tcas", "tcas"):
            if k in enabled:
                del enabled[k]
                changed = True
    elif isinstance(enabled, list):
        before = len(enabled)
        enabled[:] = [it for it in enabled if it not in ("tcas@tcas", "tcas")]
        if len(enabled) != before:
            changed = True
    return changed

def clean_agy_cfg(v):
    if not isinstance(v, dict):
        return False
    plugins = v.get("plugins")
    if isinstance(plugins, dict) and "tcas" in plugins:
        del plugins["tcas"]
        return True
    return False

claude_dir = os.path.join(uhome, ".claude")
edit_json(os.path.join(claude_dir, "plugins", "installed_plugins.json"), clean_installed)
edit_json(os.path.join(claude_dir, "plugins", "known_marketplaces.json"), clean_known_mkts)
edit_json(os.path.join(claude_dir, "settings.json"), clean_claude_settings)
edit_json(os.path.join(uhome, ".gemini", "config", "config.json"), clean_agy_cfg)

def clean_codex_hooks_json(v):
    if not isinstance(v, dict):
        return False
    hooks = v.get("hooks")
    if not isinstance(hooks, dict):
        return False
    changed = False
    for ev in list(hooks.keys()):
        groups = hooks.get(ev)
        if not isinstance(groups, list):
            continue
        new_groups = []
        for g in groups:
            if not isinstance(g, dict) or not isinstance(g.get("hooks"), list):
                new_groups.append(g)
                continue
            hs = g["hooks"]
            kept = [
                h for h in hs
                if not (
                    isinstance(h, dict)
                    and isinstance(h.get("command"), str)
                    and "hook codex" in h["command"]
                    and "tcas" in h["command"]
                )
            ]
            if len(kept) != len(hs):
                changed = True
            if kept:
                g2 = dict(g)
                g2["hooks"] = kept
                new_groups.append(g2)
            else:
                changed = True
        if new_groups:
            hooks[ev] = new_groups
        else:
            del hooks[ev]
            changed = True
    return changed

def clean_codex_config_toml(path):
    if not os.path.isfile(path):
        return
    try:
        with open(path, "r", encoding="utf-8") as f:
            raw = f.read()
    except Exception:
        return
    header_re = re.compile(r"^\s*\[([^\]]+)\]\s*(?:#.*)?$")
    drop_re = re.compile(
        r'^(?:marketplaces\.tcas|marketplaces\."tcas"|plugins\."tcas@tcas"|plugins\.tcas|plugins\."tcas"|hooks\.state\."tcas@tcas:[^"]*")\s*$'
    )
    out_lines = []
    skip = False
    changed = False
    for line in raw.splitlines(keepends=True):
        m = header_re.match(line)
        if m is not None:
            sec = m.group(1).strip()
            if drop_re.match(sec):
                skip = True
                changed = True
                continue
            skip = False
        if not skip:
            out_lines.append(line)
    if not changed:
        return
    updated = "".join(out_lines)
    parent = os.path.dirname(path) or "."
    fd, tmp_path = tempfile.mkstemp(prefix=".tcas-clean-", dir=parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(updated)
        os.replace(tmp_path, path)
        with open(cleaned_log, "a", encoding="utf-8") as logf:
            logf.write(path + "\n")
    except Exception:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass

if codex_dir:
    edit_json(os.path.join(codex_dir, "hooks.json"), clean_codex_hooks_json)
    clean_codex_config_toml(os.path.join(codex_dir, "config.toml"))
PY
fi

# ---------------------------------------------------------------------------
# Step 3: Stop running `tcasd`
# ---------------------------------------------------------------------------
log "Step 3/5: Stopping tcasd daemon"

DAEMON_STOPPED=0
PID_FILE="${TCAS_HOME_DIR}/tcasd.pid"
DAEMON_PID=""
if [ -f "${PID_FILE}" ]; then
  DAEMON_PID="$(tr -d '[:space:]' < "${PID_FILE}" 2>/dev/null || true)"
  case "${DAEMON_PID}" in
    ''|*[!0-9]*) DAEMON_PID="" ;;
  esac
fi

if [ -n "${TCAS_BIN}" ] && [ -S "${TCAS_HOME_DIR}/tcasd.sock" ]; then
  if "${TCAS_BIN}" daemon stop >/dev/null 2>&1; then
    DAEMON_STOPPED=1
  fi
fi

if [ -n "${DAEMON_PID}" ] && [ "${DAEMON_PID}" -gt 1 ] && kill -0 "${DAEMON_PID}" 2>/dev/null; then
  proc_comm="$(ps -p "${DAEMON_PID}" -o comm= 2>/dev/null || true)"
  case "${proc_comm}" in
    ""|*tcas*)
      kill -TERM "${DAEMON_PID}" 2>/dev/null || true
      i=0
      while [ "${i}" -lt 30 ] && kill -0 "${DAEMON_PID}" 2>/dev/null; do
        sleep 0.1 2>/dev/null || sleep 1
        i=$((i + 1))
      done
      if kill -0 "${DAEMON_PID}" 2>/dev/null; then
        kill -KILL "${DAEMON_PID}" 2>/dev/null || true
      fi
      DAEMON_STOPPED=1
      ;;
  esac
fi

# ---------------------------------------------------------------------------
# Step 4: Remove `$TCAS_HOME`
# ---------------------------------------------------------------------------
log "Step 4/5: Removing TCAS state directory (${TCAS_HOME_DIR})"

HOME_REMOVED=0
if [ -e "${TCAS_HOME_DIR}" ] || [ -L "${TCAS_HOME_DIR}" ]; then
  rm -rf "${TCAS_HOME_DIR}"
  HOME_REMOVED=1
fi

# ---------------------------------------------------------------------------
# Step 5: Remove `tcas` and `tcasd` binaries
# ---------------------------------------------------------------------------
log "Step 5/5: Removing tcas and tcasd binaries"

remove_bin_file() {
  bin_path="$1"
  [ -n "${bin_path}" ] || return 0
  if [ -f "${bin_path}" ] || [ -L "${bin_path}" ]; then
    if rm -f "${bin_path}" 2>/dev/null; then
      append_line_if_nonempty "${bin_path}" "${BINS_REMOVED}"
    else
      warn "permission denied removing ${bin_path} (re-run with sudo or remove manually: sudo rm -f '${bin_path}')"
      return 1
    fi
  fi
  return 0
}

for dir in \
  "${TCAS_INSTALL_DIR:-}" \
  "${HOME}/.local/bin" \
  "${HOME}/.cargo/bin" \
  "${HOME}/.atc/bin" \
  "${SYSTEM_BIN_DIR}"
do
  [ -n "${dir}" ] || continue
  d="$(expand_tilde "${dir}")"
  d="${d%/}"
  [ -n "${d}" ] || continue
  remove_bin_file "${d}/tcas" || true
  remove_bin_file "${d}/tcasd" || true
done

for prog in tcas tcasd; do
  tries=0
  while [ "${tries}" -lt 10 ]; do
    found="$(command -v "${prog}" 2>/dev/null || true)"
    case "${found}" in
      /*)
        if ! remove_bin_file "${found}"; then
          break
        fi
        hash -r 2>/dev/null || true
        ;;
      *)
        break
        ;;
    esac
    tries=$((tries + 1))
  done
done

# ---------------------------------------------------------------------------
# Step 6: Print clear cleanup summary
# ---------------------------------------------------------------------------
HOOKS_COUNT="$(awk 'NF > 0 && !seen[$0]++' "${HOOKS_CLEANED}" | wc -l | tr -d '[:space:]')"
BINS_UNIQ="${TMP_DIR}/bins.uniq"
awk 'NF > 0 && !seen[$0]++' "${BINS_REMOVED}" > "${BINS_UNIQ}"
BINS_COUNT="$(wc -l < "${BINS_UNIQ}" | tr -d '[:space:]')"
PLUGINS_UNIQ="${TMP_DIR}/plugins.uniq"
awk 'NF > 0 && !seen[$0]++' "${PLUGINS_CLEANED}" > "${PLUGINS_UNIQ}"
PLUGINS_COUNT="$(wc -l < "${PLUGINS_UNIQ}" | tr -d '[:space:]')"

printf '\nTCAS uninstallation complete:\n'
printf '  - Git hooks cleaned: %s repository(s)\n' "${HOOKS_COUNT}"
if [ "${HOOKS_COUNT}" -gt 0 ]; then
  awk 'NF > 0 && !seen[$0]++ { printf "      %s\n", $0 }' "${HOOKS_CLEANED}"
fi

printf '  - Plugins and harness configs cleaned: %s item(s)\n' "${PLUGINS_COUNT}"

if [ "${DAEMON_STOPPED}" -eq 1 ]; then
  printf '  - Daemon tcasd: stopped\n'
else
  printf '  - Daemon tcasd: was not running\n'
fi

if [ "${HOME_REMOVED}" -eq 1 ]; then
  printf '  - State directory: removed %s\n' "${TCAS_HOME_DIR}"
else
  printf '  - State directory: %s was not present\n' "${TCAS_HOME_DIR}"
fi

printf '  - Binaries removed: %s\n' "${BINS_COUNT}"
if [ "${BINS_COUNT}" -gt 0 ]; then
  while IFS= read -r b; do
    printf '      %s\n' "${b}"
  done < "${BINS_UNIQ}"
fi

if [ -s "${PURGED_TOMLS}" ]; then
  printf '  - Workspace config files deleted (--purge-workspace-config):\n'
  awk 'NF > 0 && !seen[$0]++ { printf "      %s\n", $0 }' "${PURGED_TOMLS}"
fi

if [ -s "${KEPT_TOMLS}" ]; then
  printf '  - Workspace config files preserved (pass --purge-workspace-config or delete manually if unwanted):\n'
  awk 'NF > 0 && !seen[$0]++ { printf "      %s\n", $0 }' "${KEPT_TOMLS}"
fi
