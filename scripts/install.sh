#!/bin/sh
set -eu

# Install bp from GitHub Releases with SHA-256 verification.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/xiaoxiunique/bypass/main/scripts/install.sh | sh
# Optional env vars:
#   BP_VERSION        Release tag (default: latest release)
#   BP_INSTALL_DIR    Install directory (default: ~/.local/bin)
#   BP_REPO           GitHub repo (default: xiaoxiunique/bypass)
#   BP_DOWNLOAD_BASE  Override download base URL (for mirrors / tests)

REPO="${BP_REPO:-xiaoxiunique/bypass}"
INSTALL_DIR="${BP_INSTALL_DIR:-$HOME/.local/bin}"

say() {
  printf '%s\n' "$*"
}

err() {
  printf 'bp install error: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || err "required command not found: $1"
}

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Darwin:arm64 | Darwin:aarch64)
      printf '%s\n' "aarch64-apple-darwin"
      ;;
    Darwin:x86_64)
      printf '%s\n' "x86_64-apple-darwin"
      ;;
    Linux:x86_64 | Linux:amd64)
      printf '%s\n' "x86_64-unknown-linux-gnu"
      ;;
    Linux:aarch64 | Linux:arm64)
      printf '%s\n' "aarch64-unknown-linux-gnu"
      ;;
    *)
      err "unsupported platform: ${os}/${arch} (build from source with cargo install --path crates/bp-cli --locked)"
      ;;
  esac
}

resolve_version() {
  if [ -n "${BP_VERSION:-}" ]; then
    printf '%s\n' "${BP_VERSION}"
    return
  fi
  api="https://api.github.com/repos/${REPO}/releases/latest"
  tag="$(curl -fsSL -H 'Accept: application/vnd.github+json' "${api}" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
    | head -n 1)"
  [ -n "${tag}" ] || err "could not resolve latest release tag from ${api}; set BP_VERSION=vX.Y.Z"
  printf '%s\n' "${tag}"
}

verify_sha256() {
  file="$1"
  sha_file="$2"
  expected="$(awk '{print $1}' "${sha_file}")"
  [ -n "${expected}" ] || err "empty sha256 file: ${sha_file}"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "${file}" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "${file}" | awk '{print $1}')"
  else
    err "neither sha256sum nor shasum found to verify download integrity"
  fi
  if [ "${actual}" != "${expected}" ]; then
    err "SHA-256 mismatch for ${file}: expected ${expected}, got ${actual}"
  fi
}

main() {
  need_cmd curl
  need_cmd tar
  need_cmd awk
  need_cmd sed

  target="$(detect_target)"
  version="$(resolve_version)"
  archive="bp-${version}-${target}.tar.gz"
  base_url="${BP_DOWNLOAD_BASE:-https://github.com/${REPO}/releases/download/${version}}"

  tmpdir="$(mktemp -d)"
  trap 'rm -rf "${tmpdir}"' EXIT INT TERM

  say "Downloading bp ${version} (${target})..."
  curl -fsSL "${base_url}/${archive}" -o "${tmpdir}/${archive}"
  curl -fsSL "${base_url}/${archive}.sha256" -o "${tmpdir}/${archive}.sha256"

  verify_sha256 "${tmpdir}/${archive}" "${tmpdir}/${archive}.sha256"

  tar -xzf "${tmpdir}/${archive}" -C "${tmpdir}"
  src="${tmpdir}/bp-${version}-${target}/bp"
  [ -f "${src}" ] || err "archive did not contain expected binary: bp-${version}-${target}/bp"

  mkdir -p "${INSTALL_DIR}"
  cp "${src}" "${INSTALL_DIR}/bp.tmp.$$"
  chmod 0755 "${INSTALL_DIR}/bp.tmp.$$"
  mv "${INSTALL_DIR}/bp.tmp.$$" "${INSTALL_DIR}/bp"

  say "Installed bp to ${INSTALL_DIR}/bp"
  "${INSTALL_DIR}/bp" --version || true

  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      say ""
      say "Add ${INSTALL_DIR} to your PATH:"
      say "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      ;;
  esac
}

main "$@"
