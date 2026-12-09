#!/usr/bin/env bash
set -euo pipefail

# Render Formula/bypass.rb from release tarball .sha256 files.
# Usage: scripts/render-formula.sh <tag> [dist_dir] [repo]
# Example: scripts/render-formula.sh v0.1.0 dist xiaoxiunique/bypass

TAG="${1:-}"
DIST_DIR="${2:-dist}"
REPO="${3:-xiaoxiunique/bypass}"

if [[ -z "${TAG}" ]]; then
  echo "usage: $0 <tag> [dist_dir] [repo]" >&2
  exit 1
fi

VERSION="${TAG#v}"

sha_of() {
  local target="$1"
  local f="${DIST_DIR}/bp-${TAG}-${target}.tar.gz.sha256"
  if [[ -f "${f}" ]]; then
    awk '{print $1}' "${f}"
  fi
}

SHA_DARWIN_ARM64="$(sha_of aarch64-apple-darwin)"
SHA_DARWIN_X86_64="$(sha_of x86_64-apple-darwin)"
SHA_LINUX_ARM64="$(sha_of aarch64-unknown-linux-gnu)"
SHA_LINUX_X86_64="$(sha_of x86_64-unknown-linux-gnu)"

if [[ -z "${SHA_DARWIN_ARM64}${SHA_DARWIN_X86_64}${SHA_LINUX_ARM64}${SHA_LINUX_X86_64}" ]]; then
  echo "error: no bp-${TAG}-*.tar.gz.sha256 files found in ${DIST_DIR}" >&2
  exit 1
fi

cat <<EOF
class Bypass < Formula
  desc "Fast, low-footprint Rust coding agent for the terminal"
  homepage "https://github.com/${REPO}"
  version "${VERSION}"
  license "MIT"
EOF

if [[ -n "${SHA_DARWIN_ARM64}" || -n "${SHA_DARWIN_X86_64}" ]]; then
  echo ""
  echo "  on_macos do"
  if [[ -n "${SHA_DARWIN_ARM64}" ]]; then
    cat <<EOF
    on_arm do
      url "https://github.com/${REPO}/releases/download/${TAG}/bp-${TAG}-aarch64-apple-darwin.tar.gz"
      sha256 "${SHA_DARWIN_ARM64}"
    end
EOF
  fi
  if [[ -n "${SHA_DARWIN_X86_64}" ]]; then
    cat <<EOF
    on_intel do
      url "https://github.com/${REPO}/releases/download/${TAG}/bp-${TAG}-x86_64-apple-darwin.tar.gz"
      sha256 "${SHA_DARWIN_X86_64}"
    end
EOF
  fi
  echo "  end"
fi

if [[ -n "${SHA_LINUX_ARM64}" || -n "${SHA_LINUX_X86_64}" ]]; then
  echo ""
  echo "  on_linux do"
  if [[ -n "${SHA_LINUX_ARM64}" ]]; then
    cat <<EOF
    on_arm do
      url "https://github.com/${REPO}/releases/download/${TAG}/bp-${TAG}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "${SHA_LINUX_ARM64}"
    end
EOF
  fi
  if [[ -n "${SHA_LINUX_X86_64}" ]]; then
    cat <<EOF
    on_intel do
      url "https://github.com/${REPO}/releases/download/${TAG}/bp-${TAG}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "${SHA_LINUX_X86_64}"
    end
EOF
  fi
  echo "  end"
fi

cat <<'EOF'

  def install
    bin.install "bp"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/bp --version")
  end
end
EOF
