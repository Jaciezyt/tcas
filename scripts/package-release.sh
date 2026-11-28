#!/bin/sh
# Package multi-architecture TCAS release archives (`tcas-v<ver>-<target>.tar.gz`)
# and SHA-256 checksums shared by standalone installers and ATC integration.
#
# Official release target triples:
#   - aarch64-apple-darwin        (alias: darwin-arm64)
#   - x86_64-apple-darwin         (alias: darwin-x64)
#   - x86_64-unknown-linux-musl   (alias: linux-x64-musl)
#   - aarch64-unknown-linux-musl  (alias: linux-arm64-musl)
#
# Each archive contains top-level executable `tcas` and `tcasd` (`0755`), accompanied by:
#   - `tcas-v<ver>-<target>.tar.gz.sha256`
#   - `SHA256SUMS`

set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
REPO_ROOT="$(CDPATH= cd -- "${SCRIPT_DIR}/.." && pwd)"

OFFICIAL_TARGETS="aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl"

usage() {
  cat <<'EOF'
Usage: scripts/package-release.sh [OPTIONS]

Build and package TCAS multi-arch release tarballs (`tcas` + `tcasd`) and SHA-256
checksum manifests (`*.tar.gz.sha256` and `SHA256SUMS`).

Options:
  --target <triple|alias>   Target to build/package (repeatable or comma-separated).
                            Aliases: darwin-arm64, darwin-x64, linux-x64-musl,
                            linux-arm64-musl, host, all.
                            Default: host target triple.
  --all                     Build and package all 4 official release targets.
  --version <ver>           Override release version (default: workspace Cargo.toml).
  --out-dir <dir>           Output directory (default: dist/release/v<ver>).
  --builder <tool>          Build driver: auto | cargo | zigbuild | cross (default: auto).
  --locked                  Pass `--locked` to Cargo build commands.
  --offline                 Pass `--offline` to Cargo build commands.
  --skip-build              Skip Cargo compilation; package prebuilt binaries.
  --bin-dir <dir>           Directory containing prebuilt `tcas` and `tcasd` when
                            used with `--skip-build` (single target).
  --dry-run                 Print planned commands without building or writing files.
  -h, --help                Show this help message.

Examples:
  scripts/package-release.sh
  scripts/package-release.sh --all --out-dir dist/release
  scripts/package-release.sh --target linux-x64-musl --target linux-arm64-musl --builder zigbuild
  scripts/package-release.sh --target host --skip-build --bin-dir target/release
EOF
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

read_workspace_version() {
  cargo_toml="${REPO_ROOT}/Cargo.toml"
  ver="$(awk '
    /^\[workspace\.package\]/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[[:space:]]*=/ {
      gsub(/.*=[[:space:]]*"/, "")
      gsub(/".*/, "")
      print
      exit
    }
  ' "${cargo_toml}")"
  [ -n "${ver}" ] || die "failed to read [workspace.package].version from ${cargo_toml}"
  printf '%s\n' "${ver}"
}

detect_host_target() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Darwin:arm64|Darwin:aarch64) printf 'aarch64-apple-darwin\n' ;;
    Darwin:x86_64|Darwin:amd64)  printf 'x86_64-apple-darwin\n' ;;
    Linux:x86_64|Linux:amd64)    printf 'x86_64-unknown-linux-musl\n' ;;
    Linux:aarch64|Linux:arm64)   printf 'aarch64-unknown-linux-musl\n' ;;
    *) die "unsupported host platform: ${os} ${arch}" ;;
  esac
}

normalize_target() {
  case "$1" in
    aarch64-apple-darwin|darwin-arm64)            printf 'aarch64-apple-darwin\n' ;;
    x86_64-apple-darwin|darwin-x64)               printf 'x86_64-apple-darwin\n' ;;
    x86_64-unknown-linux-musl|linux-x64-musl)     printf 'x86_64-unknown-linux-musl\n' ;;
    aarch64-unknown-linux-musl|linux-arm64-musl)  printf 'aarch64-unknown-linux-musl\n' ;;
    host) detect_host_target ;;
    *) die "unsupported target '$1'; expected one of: ${OFFICIAL_TARGETS} (or darwin-arm64, darwin-x64, linux-x64-musl, linux-arm64-musl, host, all)" ;;
  esac
}

append_unique_target() {
  candidate="$1"
  case " ${TARGETS} " in
    *" ${candidate} "*) ;;
    *)
      if [ -z "${TARGETS}" ]; then
        TARGETS="${candidate}"
      else
        TARGETS="${TARGETS} ${candidate}"
      fi
      ;;
  esac
}

count_words() {
  # shellcheck disable=SC2086
  set -- $1
  printf '%d\n' "$#"
}

compute_sha256() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${file}" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${file}" | awk '{print tolower($1)}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "${file}" | awk '{print tolower($NF)}'
  else
    die "no SHA-256 tool found (expected sha256sum, shasum, or openssl)"
  fi
}

select_builder_for_target() {
  target="$1"
  host_target="$2"
  requested="$3"

  if [ "${requested}" != "auto" ]; then
    printf '%s\n' "${requested}"
    return 0
  fi

  if [ "${target}" = "${host_target}" ]; then
    printf 'cargo\n'
    return 0
  fi

  case "${host_target}:${target}" in
    *-apple-darwin:*-apple-darwin)
      printf 'cargo\n'
      return 0
      ;;
    *:*-unknown-linux-musl)
      if command -v cargo-zigbuild >/dev/null 2>&1; then
        printf 'zigbuild\n'
        return 0
      elif command -v cross >/dev/null 2>&1; then
        printf 'cross\n'
        return 0
      fi
      ;;
  esac

  printf 'cargo\n'
}

VERSION="${TCAS_RELEASE_VERSION:-}"
OUT_DIR=""
BUILDER="auto"
CARGO_LOCKED=0
CARGO_OFFLINE=0
SKIP_BUILD=0
BIN_DIR=""
DRY_RUN=0
TARGETS=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --target)
      [ "$#" -ge 2 ] || die "--target requires an argument"
      old_ifs="${IFS}"
      IFS=','
      # shellcheck disable=SC2086
      set -f
      for t in $2; do
        set +f
        IFS="${old_ifs}"
        if [ "${t}" = "all" ]; then
          for ot in ${OFFICIAL_TARGETS}; do
            append_unique_target "${ot}"
          done
        elif [ -n "${t}" ]; then
          append_unique_target "$(normalize_target "${t}")"
        fi
      done
      set +f
      IFS="${old_ifs}"
      shift 2
      ;;
    --all)
      for ot in ${OFFICIAL_TARGETS}; do
        append_unique_target "${ot}"
      done
      shift
      ;;
    --version)
      [ "$#" -ge 2 ] || die "--version requires an argument"
      VERSION="$2"
      shift 2
      ;;
    --out-dir)
      [ "$#" -ge 2 ] || die "--out-dir requires an argument"
      OUT_DIR="$2"
      shift 2
      ;;
    --builder)
      [ "$#" -ge 2 ] || die "--builder requires an argument"
      case "$2" in
        auto|cargo|zigbuild|cross) BUILDER="$2" ;;
        *) die "invalid --builder '$2'; expected auto, cargo, zigbuild, or cross" ;;
      esac
      shift 2
      ;;
    --locked)
      CARGO_LOCKED=1
      shift
      ;;
    --offline)
      CARGO_OFFLINE=1
      shift
      ;;
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --bin-dir)
      [ "$#" -ge 2 ] || die "--bin-dir requires an argument"
      BIN_DIR="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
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

if [ -z "${VERSION}" ]; then
  VERSION="$(read_workspace_version)"
fi
VERSION="${VERSION#v}"

HOST_TARGET="$(detect_host_target)"
if [ -z "${TARGETS}" ]; then
  TARGETS="${HOST_TARGET}"
fi

TARGET_COUNT="$(count_words "${TARGETS}")"
if [ -n "${BIN_DIR}" ] && [ "${TARGET_COUNT}" -gt 1 ]; then
  die "--bin-dir can only be used with a single target"
fi

if [ -z "${OUT_DIR}" ]; then
  OUT_DIR="${REPO_ROOT}/dist/release/v${VERSION}"
fi

printf '==> Release version: v%s\n' "${VERSION}"
printf '==> Targets: %s\n' "${TARGETS}"
printf '==> Output dir: %s\n' "${OUT_DIR}"

if [ "${DRY_RUN}" -eq 0 ]; then
  mkdir -p "${OUT_DIR}"
fi

EXTRA_CARGO_ARGS=""
if [ "${CARGO_LOCKED}" -eq 1 ]; then
  EXTRA_CARGO_ARGS="${EXTRA_CARGO_ARGS} --locked"
fi
if [ "${CARGO_OFFLINE}" -eq 1 ]; then
  EXTRA_CARGO_ARGS="${EXTRA_CARGO_ARGS} --offline"
fi

for target in ${TARGETS}; do
  archive_name="tcas-v${VERSION}-${target}.tar.gz"
  archive_path="${OUT_DIR}/${archive_name}"
  sha_path="${archive_path}.sha256"

  build_driver="$(select_builder_for_target "${target}" "${HOST_TARGET}" "${BUILDER}")"
  target_bin_dir=""

  if [ "${SKIP_BUILD}" -eq 0 ]; then
    printf '==> Building %s (driver: %s)\n' "${target}" "${build_driver}"
    merged_rustflags="${RUSTFLAGS:-}"
    case "${target}" in
      *-unknown-linux-musl)
        case "${merged_rustflags}" in
          *crt-static*) ;;
          "") merged_rustflags="-C target-feature=+crt-static" ;;
          *) merged_rustflags="${merged_rustflags} -C target-feature=+crt-static" ;;
        esac
        ;;
    esac

    if [ "${DRY_RUN}" -eq 1 ]; then
      case "${build_driver}" in
        cargo)    cmd_preview="cargo build --release --target ${target} -p tcas --bins${EXTRA_CARGO_ARGS}" ;;
        zigbuild) cmd_preview="cargo zigbuild --release --target ${target} -p tcas --bins${EXTRA_CARGO_ARGS}" ;;
        cross)    cmd_preview="cross build --release --target ${target} -p tcas --bins${EXTRA_CARGO_ARGS}" ;;
        *)        die "unknown build driver '${build_driver}'" ;;
      esac
      if [ -n "${merged_rustflags}" ]; then
        printf '[dry-run] (cd "%s" && RUSTFLAGS="%s" %s)\n' "${REPO_ROOT}" "${merged_rustflags}" "${cmd_preview}"
      else
        printf '[dry-run] (cd "%s" && %s)\n' "${REPO_ROOT}" "${cmd_preview}"
      fi
    else
      (
        cd "${REPO_ROOT}"
        if [ -n "${merged_rustflags}" ]; then
          RUSTFLAGS="${merged_rustflags}"
          export RUSTFLAGS
        fi
        # shellcheck disable=SC2086
        case "${build_driver}" in
          cargo)
            cargo build --release --target "${target}" -p tcas --bins ${EXTRA_CARGO_ARGS}
            ;;
          zigbuild)
            cargo zigbuild --release --target "${target}" -p tcas --bins ${EXTRA_CARGO_ARGS}
            ;;
          cross)
            cross build --release --target "${target}" -p tcas --bins ${EXTRA_CARGO_ARGS}
            ;;
          *)
            die "unknown build driver '${build_driver}'"
            ;;
        esac
      )
    fi
    target_bin_dir="${REPO_ROOT}/target/${target}/release"
  else
    if [ -n "${BIN_DIR}" ]; then
      target_bin_dir="${BIN_DIR}"
    elif [ -d "${REPO_ROOT}/target/${target}/release" ]; then
      target_bin_dir="${REPO_ROOT}/target/${target}/release"
    elif [ "${target}" = "${HOST_TARGET}" ] && [ -d "${REPO_ROOT}/target/release" ]; then
      target_bin_dir="${REPO_ROOT}/target/release"
    else
      die "cannot locate prebuilt binaries for ${target} (pass --bin-dir <dir>)"
    fi
  fi

  if [ "${DRY_RUN}" -eq 1 ]; then
    printf '[dry-run] package %s/{tcas,tcasd} -> %s + %s\n' "${target_bin_dir}" "${archive_path}" "${sha_path}"
    continue
  fi

  tcas_bin="${target_bin_dir}/tcas"
  tcasd_bin="${target_bin_dir}/tcasd"
  [ -f "${tcas_bin}" ] || die "missing binary: ${tcas_bin}"
  [ -f "${tcasd_bin}" ] || die "missing binary: ${tcasd_bin}"

  stage_dir="$(mktemp -d "${OUT_DIR}/.stage-${target}.XXXXXX")"
  cp "${tcas_bin}" "${stage_dir}/tcas"
  cp "${tcasd_bin}" "${stage_dir}/tcasd"
  chmod 0755 "${stage_dir}/tcas" "${stage_dir}/tcasd"
  if command -v xattr >/dev/null 2>&1; then
    xattr -cr "${stage_dir}" 2>/dev/null || true
  fi

  # Prevent macOS AppleDouble (`._*`) extended attribute sidecars in release tarballs.
  COPYFILE_DISABLE=1 tar -czf "${archive_path}" -C "${stage_dir}" tcas tcasd
  rm -rf "${stage_dir}"

  digest="$(compute_sha256 "${archive_path}")"
  printf '%s  %s\n' "${digest}" "${archive_name}" > "${sha_path}"

  printf '    packaged: %s\n' "${archive_path}"
  printf '    sha256:   %s\n' "${digest}"
done

if [ "${DRY_RUN}" -eq 0 ]; then
  sums_file="${OUT_DIR}/SHA256SUMS"
  sums_tmp="$(mktemp "${OUT_DIR}/.SHA256SUMS.tmp.XXXXXX")"
  for ot in ${OFFICIAL_TARGETS}; do
    cand_name="tcas-v${VERSION}-${ot}.tar.gz"
    cand_path="${OUT_DIR}/${cand_name}"
    if [ -f "${cand_path}" ]; then
      cand_digest="$(compute_sha256 "${cand_path}")"
      printf '%s  %s\n' "${cand_digest}" "${cand_name}" >> "${sums_tmp}"
    fi
  done
  chmod 0644 "${sums_tmp}"
  mv -f "${sums_tmp}" "${sums_file}"
  printf '==> Wrote checksum manifest: %s\n' "${sums_file}"
fi
