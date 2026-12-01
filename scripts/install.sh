#!/bin/sh
# Standalone installer for TCAS (`tcas` and `tcasd`).
#
# Environment variables:
#   TCAS_INSTALL_DIR       Target directory for binaries (default: ~/.local/bin)
#   TCAS_VERSION           Release tag/version to install (default: latest release)
#   TCAS_RELEASE_BASE_URL  Release asset base URL
#                          (default: https://github.com/Jaciezyt/tcas/releases/download)
#   TCAS_HOME              TCAS runtime home directory (default: ~/.tcas)

set -eu

GITHUB_REPO="${TCAS_GITHUB_REPO:-Jaciezyt/tcas}"
GITHUB_URL="${TCAS_GITHUB_URL:-https://github.com/${GITHUB_REPO}}"
API_BASE_URL="${TCAS_API_BASE_URL:-https://api.github.com/repos/${GITHUB_REPO}}"

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]

Download, verify, and install TCAS (`tcas` and `tcasd`), optionally registering
harness plugins for Claude Code, Antigravity CLI (AGY), and OpenAI Codex CLI.

Options:
  --with-plugins        Auto-detect `claude`, `agy`, and `codex` and install plugins (default).
  --no-plugins          Install binaries only; skip harness plugin setup.
  --install-dir <dir>   Override installation directory (default: $TCAS_INSTALL_DIR or ~/.local/bin).
  --version <ver>       Install a specific version/tag (e.g. v0.1.0 or 0.1.0).
  -h, --help            Show this help message.

Environment variables:
  TCAS_INSTALL_DIR       Target directory for `tcas` and `tcasd` (default: ~/.local/bin)
  TCAS_VERSION           Version or tag to install (default: latest via GitHub release redirect)
  TCAS_RELEASE_BASE_URL  Base URL for release assets
                         (default: https://github.com/Jaciezyt/tcas/releases/download)
  TCAS_HOME              TCAS state directory (default: ~/.tcas)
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
  printf 'error: install.sh is only for the user and cannot be run inside an agent session.\n' >&2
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

WITH_PLUGINS=1
INSTALL_DIR="${TCAS_INSTALL_DIR:-${HOME}/.local/bin}"
REQUESTED_VERSION="${TCAS_VERSION:-}"
RELEASE_BASE_URL="${TCAS_RELEASE_BASE_URL:-${GITHUB_URL}/releases/download}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --with-plugins)
      WITH_PLUGINS=1
      shift
      ;;
    --no-plugins)
      WITH_PLUGINS=0
      shift
      ;;
    --install-dir)
      [ "$#" -ge 2 ] || die "--install-dir requires an argument"
      INSTALL_DIR="$2"
      shift 2
      ;;
    --version)
      [ "$#" -ge 2 ] || die "--version requires an argument"
      REQUESTED_VERSION="$2"
      shift 2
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

INSTALL_DIR="$(expand_tilde "${INSTALL_DIR}")"
RELEASE_BASE_URL="${RELEASE_BASE_URL%/}"
EFFECTIVE_TCAS_HOME="$(expand_tilde "${TCAS_HOME:-${HOME}/.tcas}")"
if [ -n "${TCAS_HOME:-}" ]; then
  TCAS_HOME="${EFFECTIVE_TCAS_HOME}"
  export TCAS_HOME
fi

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Darwin:arm64|Darwin:aarch64) printf 'aarch64-apple-darwin\n' ;;
    Darwin:x86_64|Darwin:amd64)  printf 'x86_64-apple-darwin\n' ;;
    Linux:x86_64|Linux:amd64)    printf 'x86_64-unknown-linux-musl\n' ;;
    Linux:aarch64|Linux:arm64)   printf 'aarch64-unknown-linux-musl\n' ;;
    *) die "unsupported platform: ${os} ${arch} (supported: macOS arm64/x86_64, Linux x86_64/aarch64)" ;;
  esac
}

fetch_file() {
  src="$1"
  dst="$2"
  case "${src}" in
    /*)
      [ -f "${src}" ] || return 1
      cp "${src}" "${dst}"
      return 0
      ;;
    file://*)
      local_path="${src#file://}"
      if [ -f "${local_path}" ]; then
        cp "${local_path}" "${dst}"
        return 0
      fi
      ;;
  esac
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "${src}" -o "${dst}"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "${dst}" "${src}"
  else
    die "neither curl nor wget is installed"
  fi
}

resolve_latest_tag() {
  latest_url="${GITHUB_URL%/}/releases/latest"
  tag=""

  if command -v curl >/dev/null 2>&1; then
    effective="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "${latest_url}" 2>/dev/null || true)"
    case "${effective}" in
      */releases/tag/*)
        tag="${effective##*/releases/tag/}"
        tag="${tag%%\?*}"
        tag="${tag%%#*}"
        tag="${tag%/}"
        ;;
    esac
  elif command -v wget >/dev/null 2>&1; then
    loc="$(wget --max-redirect=5 --server-response -O /dev/null "${latest_url}" 2>&1 \
      | awk 'tolower($1) == "location:" { print $2 }' \
      | tr -d '\r' \
      | tail -n 1)"
    case "${loc}" in
      */releases/tag/*)
        tag="${loc##*/releases/tag/}"
        tag="${tag%%\?*}"
        tag="${tag%%#*}"
        tag="${tag%/}"
        ;;
    esac
  fi

  if [ -z "${tag}" ]; then
    api_url="${API_BASE_URL%/}/releases/latest"
    api_tmp="${TMP_DIR}/latest-release.json"
    if fetch_file "${api_url}" "${api_tmp}" 2>/dev/null; then
      tag="$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${api_tmp}" | head -n 1)"
    fi
  fi

  [ -n "${tag}" ] || die "failed to resolve latest TCAS release tag from ${latest_url} or ${API_BASE_URL}/releases/latest (set TCAS_VERSION=v<ver> to specify one explicitly)"
  printf '%s\n' "${tag}"
}

compute_sha256() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${file}" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${file}" | awk '{print tolower($1)}'
  else
    die "no SHA-256 verification tool found (expected sha256sum or shasum)"
  fi
}

is_valid_sha256_hex() {
  val="$1"
  [ "${#val}" -eq 64 ] || return 1
  case "${val}" in
    *[!0-9a-f]*) return 1 ;;
  esac
  return 0
}

stop_running_daemon() {
  helper_tcas="$1"
  if [ -S "${EFFECTIVE_TCAS_HOME}/tcasd.sock" ] || [ -f "${EFFECTIVE_TCAS_HOME}/tcasd.pid" ]; then
    log "Stopping existing tcasd daemon before replacing binaries"
    if [ -x "${INSTALL_DIR}/tcas" ]; then
      "${INSTALL_DIR}/tcas" daemon stop >/dev/null 2>&1 || true
    elif command -v tcas >/dev/null 2>&1; then
      tcas daemon stop >/dev/null 2>&1 || true
    elif [ -x "${helper_tcas}" ]; then
      "${helper_tcas}" daemon stop >/dev/null 2>&1 || true
    fi

    if [ -f "${EFFECTIVE_TCAS_HOME}/tcasd.pid" ]; then
      old_pid="$(tr -d '[:space:]' < "${EFFECTIVE_TCAS_HOME}/tcasd.pid" 2>/dev/null || true)"
      case "${old_pid}" in
        ''|*[!0-9]*) old_pid="" ;;
      esac
      if [ -n "${old_pid}" ] && [ "${old_pid}" -gt 1 ] && kill -0 "${old_pid}" 2>/dev/null; then
        proc_comm="$(ps -p "${old_pid}" -o comm= 2>/dev/null || true)"
        case "${proc_comm}" in
          ""|*tcas*)
            kill -TERM "${old_pid}" 2>/dev/null || true
            i=0
            while [ "${i}" -lt 30 ] && kill -0 "${old_pid}" 2>/dev/null; do
              sleep 0.1 2>/dev/null || sleep 1
              i=$((i + 1))
            done
            ;;
        esac
      fi
    fi
  fi
}

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/tcas-install.XXXXXX")"
trap 'rm -rf "${TMP_DIR}"' EXIT INT TERM

TARGET="$(detect_target)"

if [ -z "${REQUESTED_VERSION}" ] || [ "${REQUESTED_VERSION}" = "latest" ]; then
  log "Resolving latest TCAS release version"
  TAG="$(resolve_latest_tag)"
else
  TAG="v${REQUESTED_VERSION#v}"
fi

case "${TAG}" in
  v*[!A-Za-z0-9._+-]*|"v")
    die "invalid release tag '${TAG}'"
    ;;
  v*)
    ;;
  *)
    TAG="v${TAG}"
    ;;
esac

ARCHIVE_NAME="tcas-${TAG}-${TARGET}.tar.gz"
ARCHIVE_URL="${RELEASE_BASE_URL}/${TAG}/${ARCHIVE_NAME}"
SUMS_URL="${RELEASE_BASE_URL}/${TAG}/SHA256SUMS"
SINGLE_SHA_URL="${RELEASE_BASE_URL}/${TAG}/${ARCHIVE_NAME}.sha256"

ARCHIVE_FILE="${TMP_DIR}/${ARCHIVE_NAME}"
SUMS_FILE="${TMP_DIR}/SHA256SUMS"
SINGLE_SHA_FILE="${TMP_DIR}/${ARCHIVE_NAME}.sha256"

log "Downloading ${ARCHIVE_NAME} (${TAG}, ${TARGET})"
fetch_file "${ARCHIVE_URL}" "${ARCHIVE_FILE}" || die "failed to download ${ARCHIVE_URL}"

EXPECTED_SHA=""
if fetch_file "${SUMS_URL}" "${SUMS_FILE}" 2>/dev/null; then
  EXPECTED_SHA="$(awk -v f="${ARCHIVE_NAME}" '
    NF >= 2 {
      name = $2
      sub(/^\*/, "", name)
      sub(/^\.\//, "", name)
      if (name == f) {
        print tolower($1)
        exit
      }
    }
  ' "${SUMS_FILE}")"
fi

if [ -z "${EXPECTED_SHA}" ] && fetch_file "${SINGLE_SHA_URL}" "${SINGLE_SHA_FILE}" 2>/dev/null; then
  EXPECTED_SHA="$(awk 'NR == 1 && NF >= 1 { print tolower($1); exit }' "${SINGLE_SHA_FILE}")"
fi

[ -n "${EXPECTED_SHA}" ] || die "could not obtain SHA-256 checksum for ${ARCHIVE_NAME} from ${SUMS_URL} or ${SINGLE_SHA_URL}"
is_valid_sha256_hex "${EXPECTED_SHA}" || die "malformed expected SHA-256 digest '${EXPECTED_SHA}'"

ACTUAL_SHA="$(compute_sha256 "${ARCHIVE_FILE}")"
if [ "${ACTUAL_SHA}" != "${EXPECTED_SHA}" ]; then
  die "SHA-256 checksum mismatch for ${ARCHIVE_NAME}: expected ${EXPECTED_SHA}, got ${ACTUAL_SHA}"
fi
log "Verified SHA-256 (${ACTUAL_SHA})"

EXTRACT_DIR="${TMP_DIR}/extract"
mkdir -p "${EXTRACT_DIR}"
tar -xzf "${ARCHIVE_FILE}" -C "${EXTRACT_DIR}"

[ -f "${EXTRACT_DIR}/tcas" ] || die "archive ${ARCHIVE_NAME} is missing top-level 'tcas' binary"
[ -f "${EXTRACT_DIR}/tcasd" ] || die "archive ${ARCHIVE_NAME} is missing top-level 'tcasd' binary"
chmod 0755 "${EXTRACT_DIR}/tcas" "${EXTRACT_DIR}/tcasd"

stop_running_daemon "${EXTRACT_DIR}/tcas"

mkdir -p "${INSTALL_DIR}"
STAGE_TCAS="${INSTALL_DIR}/.tcas.tmp.$$"
STAGE_TCASD="${INSTALL_DIR}/.tcasd.tmp.$$"
cp "${EXTRACT_DIR}/tcas" "${STAGE_TCAS}"
cp "${EXTRACT_DIR}/tcasd" "${STAGE_TCASD}"
chmod 0755 "${STAGE_TCAS}" "${STAGE_TCASD}"
mv -f "${STAGE_TCAS}" "${INSTALL_DIR}/tcas"
mv -f "${STAGE_TCASD}" "${INSTALL_DIR}/tcasd"

log "Installed tcas and tcasd (${TAG}) to ${INSTALL_DIR}"

ORIG_PATH="${PATH:-}"
INSTALL_DIR_CANON="$(CDPATH= cd -- "${INSTALL_DIR}" 2>/dev/null && pwd || printf '%s' "${INSTALL_DIR}")"
ON_PATH=0
old_ifs="${IFS}"
IFS=':'
# shellcheck disable=SC2086
set -f
for p in ${ORIG_PATH}; do
  set +f
  IFS="${old_ifs}"
  [ -n "${p}" ] || continue
  p_canon="$(CDPATH= cd -- "${p}" 2>/dev/null && pwd || printf '%s' "${p}")"
  if [ "${p}" = "${INSTALL_DIR}" ] || [ "${p_canon}" = "${INSTALL_DIR_CANON}" ]; then
    ON_PATH=1
    break
  fi
done
set +f
IFS="${old_ifs}"

if [ "${WITH_PLUGINS}" -eq 1 ]; then
  FOUND_HARNESS=0
  if command -v claude >/dev/null 2>&1; then
    FOUND_HARNESS=1
    log "Detected claude CLI; installing TCAS plugin for Claude Code"
    if ! PATH="${INSTALL_DIR}:${ORIG_PATH}" "${INSTALL_DIR}/tcas" plugin install claude; then
      warn "failed to install Claude Code plugin automatically; run 'tcas plugin install claude' manually"
    fi
  fi
  if command -v agy >/dev/null 2>&1; then
    FOUND_HARNESS=1
    log "Detected agy CLI; installing TCAS plugin for Antigravity CLI (AGY)"
    if ! PATH="${INSTALL_DIR}:${ORIG_PATH}" "${INSTALL_DIR}/tcas" plugin install agy; then
      warn "failed to install AGY plugin automatically; run 'tcas plugin install agy' manually"
    fi
  fi
  CODEX_HOME_DIR="$(expand_tilde "${CODEX_HOME:-${HOME}/.codex}")"
  if command -v codex >/dev/null 2>&1; then
    FOUND_HARNESS=1
    log "Detected codex CLI; installing TCAS plugin for Codex"
    if ! CODEX_HOME="${CODEX_HOME_DIR}" PATH="${INSTALL_DIR}:${ORIG_PATH}" "${INSTALL_DIR}/tcas" plugin install codex; then
      warn "failed to install Codex plugin automatically; run 'tcas plugin install codex' manually"
    fi
  elif [ -d "${CODEX_HOME_DIR}" ]; then
    FOUND_HARNESS=1
    log "Detected ${CODEX_HOME_DIR} without codex CLI on PATH; staging TCAS plugin files for Codex"
    PATH="${INSTALL_DIR}:${ORIG_PATH}" "${INSTALL_DIR}/tcas" plugin path codex >/dev/null 2>&1 || true
    warn "codex CLI not found on PATH; run 'tcas plugin install codex' once codex is on PATH"
  fi
  if [ "${FOUND_HARNESS}" -eq 0 ]; then
    log "No claude, agy, or codex CLI detected on PATH; run 'tcas plugin install <claude|agy|codex>' after installing your harness"
  fi
else
  log "Skipped harness plugin installation (--no-plugins)"
fi

if [ "${ON_PATH}" -eq 0 ]; then
  printf '\nNote: %s is not on your PATH. Add it to your shell profile:\n' "${INSTALL_DIR}"
  printf '  export PATH="%s:$PATH"\n\n' "${INSTALL_DIR}"
fi

log "Running tcas doctor"
if [ "${ON_PATH}" -eq 1 ]; then
  "${INSTALL_DIR}/tcas" doctor || true
else
  PATH="${ORIG_PATH}" "${INSTALL_DIR}/tcas" doctor || true
fi
