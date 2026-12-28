#!/usr/bin/env bash
set -euo pipefail

REPO="majian4work/teammate"
BUNDLE="desktop"
VERSION="latest"
BIN_DIR="${HOME}/.local/bin"

usage() {
  cat <<'EOF'
Teammate installer (Linux & macOS)

Usage:
  install.sh [--desktop | --server] [--version <tag>] [--bin-dir <dir>]

Options:
  --desktop         Install full Desktop bundle (tmate-desktop + tmated + tmate-runner + tmate) [default]
  --server          Install headless Server bundle (tmated + tmate-runner + tmate)
  --version <tag>   Release tag to install (e.g. v0.1.0), default: latest
  --bin-dir <dir>   Target installation directory, default: ~/.local/bin
  -h, --help        Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --desktop) BUNDLE="desktop"; shift ;;
    --server)  BUNDLE="server"; shift ;;
    --version) VERSION="${2:?missing value for --version}"; shift 2 ;;
    --bin-dir) BIN_DIR="${2:?missing value for --bin-dir}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 1 ;;
  esac
done

OS_RAW="$(uname -s)"
case "$OS_RAW" in
  Linux)  OS="linux" ;;
  Darwin) OS="macos" ;;
  *) echo "Unsupported OS: $OS_RAW" >&2; exit 1 ;;
esac

ARCH_RAW="$(uname -m)"
case "$ARCH_RAW" in
  x86_64|amd64)  ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *) echo "Unsupported architecture: $ARCH_RAW" >&2; exit 1 ;;
esac

ARCHIVE="tmate-${BUNDLE}-${VERSION}-${OS}-${ARCH}.tar.gz"
if [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading ${ARCHIVE}..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}"
curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMP_DIR}/SHA256SUMS.txt"

echo "Verifying SHA-256 checksum..."
EXPECTED="$(grep "  ${ARCHIVE}\$" "${TMP_DIR}/SHA256SUMS.txt" | awk '{print $1}' | head -n 1)"
if [ -z "$EXPECTED" ]; then
  echo "Checksum entry not found for ${ARCHIVE} in SHA256SUMS.txt" >&2
  exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
else
  echo "Neither sha256sum nor shasum found; cannot verify download." >&2
  exit 1
fi
if [ "$EXPECTED" != "$ACTUAL" ]; then
  echo "Checksum mismatch! expected=${EXPECTED} actual=${ACTUAL}" >&2
  exit 1
fi

mkdir -p "$BIN_DIR" "${TMP_DIR}/extract"
tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}/extract"

for bin in "${TMP_DIR}/extract"/tmate*; do
  if [ -f "$bin" ]; then
    install -m 755 "$bin" "$BIN_DIR/"
  fi
done
# COMPAT(sunset: v0.5.0, scope: storage, reason: clean up retired tmate-supervisor binary from pre-0.4 installs)
rm -f "${BIN_DIR}/tmate-supervisor"

if [ "$BUNDLE" = "desktop" ] && [ "$OS" = "linux" ] && [ -d "${TMP_DIR}/extract/share" ]; then
  DATA_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}"
  mkdir -p "${DATA_DIR}/applications" \
    "${DATA_DIR}/icons/hicolor/scalable/apps" \
    "${DATA_DIR}/icons/hicolor/512x512/apps" \
    "${DATA_DIR}/icons/hicolor/128x128/apps"
  cp -f "${TMP_DIR}/extract/share/icons/hicolor/scalable/apps/dev.tmate.desktop.svg" \
    "${DATA_DIR}/icons/hicolor/scalable/apps/" 2>/dev/null || true
  cp -f "${TMP_DIR}/extract/share/icons/hicolor/512x512/apps/dev.tmate.desktop.png" \
    "${DATA_DIR}/icons/hicolor/512x512/apps/" 2>/dev/null || true
  cp -f "${TMP_DIR}/extract/share/icons/hicolor/128x128/apps/dev.tmate.desktop.png" \
    "${DATA_DIR}/icons/hicolor/128x128/apps/" 2>/dev/null || true
  if [ -f "${TMP_DIR}/extract/share/applications/dev.tmate.desktop.desktop" ]; then
    sed "s|^Exec=.*|Exec=${BIN_DIR}/tmate-desktop|" \
      "${TMP_DIR}/extract/share/applications/dev.tmate.desktop.desktop" \
      > "${DATA_DIR}/applications/dev.tmate.desktop.desktop"
  fi
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${DATA_DIR}/applications" >/dev/null 2>&1 || true
  fi
  if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "${DATA_DIR}/icons/hicolor" >/dev/null 2>&1 || true
  fi
fi

if [ "$BUNDLE" = "desktop" ] && [ "$OS" = "macos" ] && [ -d "${TMP_DIR}/extract/Teammate.app" ]; then
  APP_DIR="${HOME}/Applications"
  mkdir -p "${APP_DIR}"
  rm -rf "${APP_DIR}/Teammate.app"
  cp -R "${TMP_DIR}/extract/Teammate.app" "${APP_DIR}/Teammate.app"
  echo "Installed Teammate.app to ${APP_DIR}/Teammate.app."
fi

echo "Installed Teammate (${BUNDLE}) to ${BIN_DIR}."
case ":${PATH}:" in
  *":${BIN_DIR}:"*) ;;
  *)
    echo ""
    echo "Add ${BIN_DIR} to your PATH to run tmate commands directly:"
    echo "  export PATH=\"${BIN_DIR}:\$PATH\""
    ;;
esac
