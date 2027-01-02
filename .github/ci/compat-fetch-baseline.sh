#!/usr/bin/env bash
# Fetch or build cached baseline binaries (`tmated`, `tmate`, `tmate-runner`) for a given
# Epoch 1 git ref. Prints the resolved binary directory path on the final stdout line.
#
# Usage:
#   .github/ci/compat-fetch-baseline.sh <git_ref> [release_tag] [cache_root]
#
# Resolution order:
#   1. Local cache hit: <cache_root>/<commit_sha>/<os>-<arch>/{tmated,tmate,tmate-runner}
#   2. GitHub Release asset download (when <release_tag> is non-empty and reachable)
#   3. Isolated `git worktree` release build (`cargo build --release -p tmated -p tmate -p tmate-runner`)

set -euo pipefail

if [ $# -lt 1 ]; then
  echo "Usage: $0 <git_ref> [release_tag] [cache_root]" >&2
  exit 2
fi

GIT_REF="$1"
RELEASE_TAG="${2:-}"
CACHE_ROOT="${3:-${TMATE_COMPAT_CACHE_DIR:-$HOME/.cache/tmate-compat}}"
REPO_SLUG="${TMATE_COMPAT_REPO:-majian4work/teammate}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

uname_s="$(uname -s | tr '[:upper:]' '[:lower:]')"
uname_m="$(uname -m | tr '[:upper:]' '[:lower:]')"
case "$uname_s" in
  linux*)   OS="linux";   EXT="" ;;
  darwin*)  OS="macos";   EXT="" ;;
  mingw*|msys*|cygwin*) OS="windows"; EXT=".exe" ;;
  *) echo "Unsupported OS: $uname_s" >&2; exit 1 ;;
esac
case "$uname_m" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *) ARCH="$uname_m" ;;
esac

COMMIT_SHA="$(git -C "$REPO_ROOT" rev-parse --verify "${GIT_REF}^{commit}" 2>/dev/null || true)"
if [ -z "$COMMIT_SHA" ]; then
  echo "[compat-fetch] fetching git ref '$GIT_REF' from origin..." >&2
  git -C "$REPO_ROOT" fetch --no-tags origin "$GIT_REF" >&2 || true
  COMMIT_SHA="$(git -C "$REPO_ROOT" rev-parse --verify "${GIT_REF}^{commit}")"
fi

SHORT_SHA="${COMMIT_SHA:0:12}"
BIN_DIR="${CACHE_ROOT}/${COMMIT_SHA}/${OS}-${ARCH}"
REQUIRED_BINS=("tmated${EXT}" "tmate${EXT}" "tmate-runner${EXT}")

has_all_bins() {
  local dir="$1"
  for b in "${REQUIRED_BINS[@]}"; do
    # A truncated (0-byte) binary is a broken cache entry, not a hit: rebuild it.
    [ -f "$dir/$b" ] && [ -s "$dir/$b" ] || return 1
  done
  return 0
}

if has_all_bins "$BIN_DIR"; then
  echo "[compat-fetch] cache hit for ${GIT_REF} (${SHORT_SHA}) -> ${BIN_DIR}" >&2
  printf '%s\n' "$BIN_DIR"
  exit 0
fi

mkdir -p "$BIN_DIR"

# Step 2: Prefer published GitHub Release archive when a release tag is configured. The server
# bundle (`tmated`, `tmate`, `tmate-runner`) is named as in .github/workflows/release.yml.
if [ -n "$RELEASE_TAG" ]; then
  if [ "$OS" = "windows" ]; then
    ARCHIVE_NAME="tmate-server-${RELEASE_TAG}-${OS}-${ARCH}.zip"
  else
    ARCHIVE_NAME="tmate-server-${RELEASE_TAG}-${OS}-${ARCH}.tar.gz"
  fi
  DOWNLOAD_URL="https://github.com/${REPO_SLUG}/releases/download/${RELEASE_TAG}/${ARCHIVE_NAME}"
  TMP_DL="$(mktemp -d "${TMPDIR:-/tmp}/tmate-compat-dl-XXXXXX")"
  trap 'rm -rf "$TMP_DL"' EXIT
  echo "[compat-fetch] probing release asset ${DOWNLOAD_URL}..." >&2
  if curl -fsSL --retry 2 --connect-timeout 10 -o "$TMP_DL/$ARCHIVE_NAME" "$DOWNLOAD_URL" 2>/dev/null; then
    if [ "$OS" = "windows" ]; then
      unzip -q -o "$TMP_DL/$ARCHIVE_NAME" -d "$TMP_DL/extract" || true
    else
      mkdir -p "$TMP_DL/extract"
      tar -xzf "$TMP_DL/$ARCHIVE_NAME" -C "$TMP_DL/extract" || true
    fi
    for b in "${REQUIRED_BINS[@]}"; do
      found="$(find "$TMP_DL/extract" -type f -name "$b" | head -n 1 || true)"
      if [ -n "$found" ]; then
        cp -f "$found" "$BIN_DIR/$b.tmp"
        chmod 755 "$BIN_DIR/$b.tmp" 2>/dev/null || true
        mv -f "$BIN_DIR/$b.tmp" "$BIN_DIR/$b"
      fi
    done
    if has_all_bins "$BIN_DIR"; then
      echo "[compat-fetch] downloaded release assets for ${RELEASE_TAG} -> ${BIN_DIR}" >&2
      printf '%s\n' "$BIN_DIR"
      exit 0
    fi
  else
    echo "[compat-fetch] release asset not available; falling back to worktree build" >&2
  fi
  rm -rf "$TMP_DL"
  trap - EXIT
fi

# Step 3: Build baseline binaries in an isolated detached git worktree.
TMP_WT="$(mktemp -d "${TMPDIR:-/tmp}/tmate-compat-wt-${SHORT_SHA}-XXXXXX")"
TMP_TARGET=""
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  # Never build into "$CARGO_TARGET_DIR/release" itself: run-compat-matrix.sh has already
  # built the HEAD binaries there, and the baseline build would silently overwrite them so the
  # matrix ends up testing the baseline against itself. A per-baseline subdirectory keeps the
  # caller's incremental cache benefit without sharing the output directory.
  TARGET_DIR="${CARGO_TARGET_DIR%/}/compat-baseline-${SHORT_SHA}"
else
  # Keep Cargo's build directory strictly outside CACHE_ROOT so CI caches only the 3 binaries.
  TMP_TARGET="$(mktemp -d "${TMPDIR:-/tmp}/tmate-compat-target-${SHORT_SHA}-XXXXXX")"
  TARGET_DIR="$TMP_TARGET"
fi
cleanup_wt() {
  git -C "$REPO_ROOT" worktree remove --force "$TMP_WT" >/dev/null 2>&1 || true
  rm -rf "$TMP_WT" >/dev/null 2>&1 || true
  if [ -n "$TMP_TARGET" ]; then
    rm -rf "$TMP_TARGET" >/dev/null 2>&1 || true
  fi
}
trap cleanup_wt EXIT

echo "[compat-fetch] building ${GIT_REF} (${SHORT_SHA}) in isolated worktree ${TMP_WT}..." >&2
git -C "$REPO_ROOT" worktree add --detach --quiet "$TMP_WT" "$COMMIT_SHA" >&2

(
  cd "$TMP_WT"
  CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release -p tmated -p tmate -p tmate-runner >&2
)

for b in "${REQUIRED_BINS[@]}"; do
  src="${TARGET_DIR}/release/${b}"
  if [ ! -f "$src" ]; then
    echo "[compat-fetch] expected built binary missing: $src" >&2
    exit 1
  fi
  cp -f "$src" "$BIN_DIR/$b.tmp"
  chmod 755 "$BIN_DIR/$b.tmp" 2>/dev/null || true
  mv -f "$BIN_DIR/$b.tmp" "$BIN_DIR/$b"
done

echo "[compat-fetch] built & cached ${GIT_REF} (${SHORT_SHA}) -> ${BIN_DIR}" >&2
printf '%s\n' "$BIN_DIR"
