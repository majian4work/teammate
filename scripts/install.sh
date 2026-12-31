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
SWAP_IN_PROGRESS=0
STAGED_TMPS=()
SWAPPED_EXISTING=()
SWAPPED_ADDED=()

rollback_swapped_binaries() {
  local name=""
  for name in "${SWAPPED_EXISTING[@]:-}"; do
    [ -n "$name" ] || continue
    local bak="${BIN_DIR}/.${name}.install-bak.$$"
    if [ -f "$bak" ]; then
      mv -f "$bak" "${BIN_DIR}/${name}" 2>/dev/null || true
    fi
  done
  for name in "${SWAPPED_ADDED[@]:-}"; do
    [ -n "$name" ] || continue
    rm -f "${BIN_DIR}/${name}" 2>/dev/null || true
  done
}

cleanup_install_files() {
  local tmp=""
  for tmp in "${STAGED_TMPS[@]:-}"; do
    [ -n "$tmp" ] || continue
    rm -f "$tmp" 2>/dev/null || true
  done
  local name=""
  for name in "${SWAPPED_EXISTING[@]:-}"; do
    [ -n "$name" ] || continue
    rm -f "${BIN_DIR}/.${name}.install-bak.$$" 2>/dev/null || true
  done
}

cleanup_on_exit() {
  if [ "$SWAP_IN_PROGRESS" -eq 1 ]; then
    echo "Installation interrupted; rolling back partially swapped binaries..." >&2
    rollback_swapped_binaries
  fi
  cleanup_install_files
  rm -rf "$TMP_DIR"
}
trap cleanup_on_exit EXIT

if [ -n "${TMATE_LOCAL_ARCHIVE:-}" ]; then
  if [ ! -f "${TMATE_LOCAL_ARCHIVE}" ]; then
    echo "TMATE_LOCAL_ARCHIVE not found: ${TMATE_LOCAL_ARCHIVE}" >&2
    exit 1
  fi
  ARCHIVE_PATH="${TMATE_LOCAL_ARCHIVE}"
else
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
  ARCHIVE_PATH="${TMP_DIR}/${ARCHIVE}"
fi

mkdir -p "$BIN_DIR" "${TMP_DIR}/extract"
tar -xzf "${ARCHIVE_PATH}" -C "${TMP_DIR}/extract"

if [ "$BUNDLE" = "desktop" ] && [ "$OS" = "linux" ] && [ -f "${TMP_DIR}/extract/tmate-desktop" ] && command -v ldd >/dev/null 2>&1; then
  MISSING_LIBS="$(ldd "${TMP_DIR}/extract/tmate-desktop" 2>/dev/null | awk '/=> not found/ {print $1}' | sort -u || true)"
  if [ -n "$MISSING_LIBS" ]; then
    echo ""
    echo "Warning: tmate-desktop is missing shared libraries on this system:"
    echo "$MISSING_LIBS" | sed 's/^/  - /'
    DISTRO_ID=""
    if [ -r /etc/os-release ]; then
      DISTRO_ID="$(awk -F= '/^ID=/ {gsub(/"/, "", $2); print tolower($2)}' /etc/os-release | head -n 1)"
    fi
    echo "Install the required runtime libraries before launching tmate-desktop:"
    case "$DISTRO_ID" in
      ubuntu|debian|pop|linuxmint)
        echo "  sudo apt-get update && sudo apt-get install -y libfontconfig1 libwayland-client0 libxkbcommon0 libxkbcommon-x11-0 libx11-xcb1 libxcb1 libssl3 libzstd1 libvulkan1"
        ;;
      fedora|rhel|centos|rocky|almalinux)
        echo "  sudo dnf install -y fontconfig wayland-libs-client libxkbcommon libxkbcommon-x11 libX11-xcb libxcb openssl-libs libzstd vulkan-loader"
        ;;
      arch|manjaro|endeavouros)
        echo "  sudo pacman -S --needed fontconfig wayland libxkbcommon libxkbcommon-x11 libx11 libxcb openssl zstd vulkan-icd-loader"
        ;;
      *)
        echo "  Ubuntu/Debian: sudo apt-get install -y libfontconfig1 libwayland-client0 libxkbcommon0 libxkbcommon-x11-0 libx11-xcb1 libxcb1 libssl3 libzstd1 libvulkan1"
        echo "  Fedora:        sudo dnf install -y fontconfig wayland-libs-client libxkbcommon libxkbcommon-x11 libX11-xcb libxcb openssl-libs libzstd vulkan-loader"
        echo "  Arch:          sudo pacman -S --needed fontconfig wayland libxkbcommon libxkbcommon-x11 libx11 libxcb openssl zstd vulkan-icd-loader"
        ;;
    esac
    echo ""
  fi
fi

# Verify every extracted candidate binary is compatible with this host before touching BIN_DIR.
# - `tmate-desktop` is validated WITHOUT executing it (older desktop releases ignore `--version`
#   and open a GUI window directly).
# - Server/CLI binaries (`tmated`, `tmate-runner`, `tmate`) run `--version` with a hard 10s
#   timeout so a hanging binary cannot block installation.
probe_exec_with_timeout() {
  local bin="$1"
  local out_file="${TMP_DIR}/probe.err"
  : >"$out_file"
  if command -v timeout >/dev/null 2>&1; then
    local rc=0
    timeout 10 "$bin" --version >/dev/null 2>"$out_file" || rc=$?
    if [ "$rc" -eq 0 ]; then
      return 0
    fi
    if [ "$rc" -eq 124 ] || [ "$rc" -eq 137 ]; then
      PROBE_ERR="timed out after 10s"
    else
      PROBE_ERR="$(cat "$out_file" 2>/dev/null || true)"
    fi
    return "$rc"
  fi
  "$bin" --version >/dev/null 2>"$out_file" &
  local pid=$!
  local elapsed=0
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$elapsed" -ge 10 ]; then
      kill -9 "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
      PROBE_ERR="timed out after 10s"
      return 124
    fi
    sleep 1
    elapsed=$((elapsed + 1))
  done
  local rc=0
  wait "$pid" || rc=$?
  if [ "$rc" -eq 0 ]; then
    return 0
  fi
  PROBE_ERR="$(cat "$out_file" 2>/dev/null || true)"
  return "$rc"
}

verify_desktop_non_executing() {
  local bin="$1"
  local name
  name="$(basename "$bin")"
  if [ "$OS" = "linux" ]; then
    if command -v od >/dev/null 2>&1; then
      local magic
      magic="$(od -An -tx1 -N4 "$bin" 2>/dev/null | tr -d ' \n' || true)"
      if [ "$magic" != "7f454c46" ]; then
        echo "Refusing to install ${name}: invalid ELF executable header" >&2
        return 1
      fi
    fi
    local host_glibc=""
    if command -v ldd >/dev/null 2>&1; then
      host_glibc="$(ldd --version 2>&1 | head -n1 | awk '{if (tolower($0) ~ /musl/) print ""; else if ($NF ~ /^[0-9]+\.[0-9]+$/) print $NF}' || true)"
    fi
    local req_glibc=""
    if [ -n "$host_glibc" ]; then
      if command -v readelf >/dev/null 2>&1; then
        req_glibc="$(readelf -V "$bin" 2>/dev/null | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | sed 's/^GLIBC_//' | sort -t. -k1,1n -k2,2n | tail -n1 || true)"
      elif command -v objdump >/dev/null 2>&1; then
        req_glibc="$(objdump -p "$bin" 2>/dev/null | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | sed 's/^GLIBC_//' | sort -t. -k1,1n -k2,2n | tail -n1 || true)"
      fi
    fi
    if [ -n "$req_glibc" ] && [ -n "$host_glibc" ]; then
      local newest
      newest="$(printf '%s\n%s\n' "$host_glibc" "$req_glibc" | sort -t. -k1,1n -k2,2n | tail -n1)"
      if [ "$newest" != "$host_glibc" ]; then
        echo "Refusing to install ${name}: target glibc ${host_glibc} < required ${req_glibc}" >&2
        return 1
      fi
    fi
  fi
  return 0
}

for bin in "${TMP_DIR}/extract"/tmate*; do
  if [ -f "$bin" ]; then
    chmod +x "$bin"
    BIN_BASE="$(basename "$bin")"
    if [ "$BIN_BASE" = "tmate-desktop" ]; then
      if ! verify_desktop_non_executing "$bin"; then
        exit 1
      fi
      continue
    fi
    PROBE_ERR=""
    if ! probe_exec_with_timeout "$bin"; then
      REQ_GLIBC="$(printf '%s' "$PROBE_ERR" | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | sed 's/^GLIBC_//' | sort -t. -k1,1n -k2,2n | tail -n1 || true)"
      HOST_GLIBC=""
      if command -v ldd >/dev/null 2>&1; then
        HOST_GLIBC="$(ldd --version 2>&1 | head -n1 | awk '{if (tolower($0) ~ /musl/) print ""; else if ($NF ~ /^[0-9]+\.[0-9]+$/) print $NF}' || true)"
      fi
      if [ -n "$REQ_GLIBC" ] && [ -n "$HOST_GLIBC" ]; then
        echo "Refusing to install ${BIN_BASE}: target glibc ${HOST_GLIBC} < required ${REQ_GLIBC} (${PROBE_ERR})" >&2
      else
        echo "Refusing to install ${BIN_BASE}: binary failed to execute: ${PROBE_ERR}" >&2
      fi
      exit 1
    fi
  fi
done

# Resolve Teammate data directory and IPC socket without ever auto-spawning tmated.
if [ "$OS" = "macos" ]; then
  TMATE_DATA_DIR="${HOME}/Library/Application Support/tmate"
else
  TMATE_DATA_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}/tmate"
fi
TMATE_SOCK="${TMATE_IPC:-${TMATE_DATA_DIR}/tmated.sock}"

# Detect whether tmated is ALREADY running before replacing binaries.
# Never invoke `tmate status` here because `tmate status` auto-spawns tmated when stopped.
DAEMON_WAS_RUNNING=0
if [ -S "$TMATE_SOCK" ]; then
  if command -v pgrep >/dev/null 2>&1; then
    if pgrep -x tmated >/dev/null 2>&1; then
      DAEMON_WAS_RUNNING=1
    fi
  elif ps -eo comm= 2>/dev/null | grep -qx tmated; then
    DAEMON_WAS_RUNNING=1
  fi
fi

# Phase 1: Stage ALL binaries into BIN_DIR before touching any live binary so a partial
# download/extract/disk-full error never leaves a half-new, half-old installation.
BIN_NAMES=()
for bin in "${TMP_DIR}/extract"/tmate*; do
  if [ -f "$bin" ]; then
    NAME="$(basename "$bin")"
    TMP_DST="${BIN_DIR}/.${NAME}.install.$$"
    install -m 755 "$bin" "$TMP_DST"
    STAGED_TMPS+=("$TMP_DST")
    BIN_NAMES+=("$NAME")
  fi
done

# Phase 2: Snapshot existing binaries to transaction-local backups, then swap all staged binaries
# into place. Any failure triggers `cleanup_on_exit` to restore the original binaries cleanly.
SWAP_IN_PROGRESS=1
for NAME in "${BIN_NAMES[@]:-}"; do
  [ -n "$NAME" ] || continue
  DST="${BIN_DIR}/${NAME}"
  BAK="${BIN_DIR}/.${NAME}.install-bak.$$"
  if [ -f "$DST" ]; then
    cp -f "$DST" "$BAK"
    SWAPPED_EXISTING+=("$NAME")
  else
    SWAPPED_ADDED+=("$NAME")
  fi
done

for NAME in "${BIN_NAMES[@]:-}"; do
  [ -n "$NAME" ] || continue
  TMP_DST="${BIN_DIR}/.${NAME}.install.$$"
  DST="${BIN_DIR}/${NAME}"
  mv -f "$TMP_DST" "$DST"
done

# Phase 3: If tmated was already running, perform a safe restart (preserving live panes).
# If restart fails, roll back to the previous binaries and attempt to restart the old daemon.
if [ "$DAEMON_WAS_RUNNING" -eq 1 ] && [ -x "${BIN_DIR}/tmate" ]; then
  echo "Detected running tmated; performing safe restart (preserving active panes)..."
  if ! "${BIN_DIR}/tmate" daemon restart; then
    echo "Error: tmated restart failed; rolling back to previous binaries..." >&2
    rollback_swapped_binaries
    SWAP_IN_PROGRESS=0
    if [ -x "${BIN_DIR}/tmate" ]; then
      "${BIN_DIR}/tmate" daemon restart >/dev/null 2>&1 || true
    fi
    exit 1
  fi
fi

# Commit transaction backups to *.prev and clear any stale daemon upgrade metadata so a future
# rollback never pairs these newly overwritten *.prev binaries with an older SQLite DB backup.
for NAME in "${SWAPPED_EXISTING[@]:-}"; do
  [ -n "$NAME" ] || continue
  BAK="${BIN_DIR}/.${NAME}.install-bak.$$"
  if [ -f "$BAK" ]; then
    mv -f "$BAK" "${BIN_DIR}/${NAME}.prev" 2>/dev/null || true
  fi
done
if [ "${#SWAPPED_EXISTING[@]}" -gt 0 ]; then
  rm -f "${TMATE_DATA_DIR}/upgrade-result.json" "${TMATE_DATA_DIR}/boot-guard.json" 2>/dev/null || true
fi
SWAP_IN_PROGRESS=0

if [ "$BUNDLE" = "desktop" ] && [ "$OS" = "linux" ] && [ -d "${TMP_DIR}/extract/share" ]; then
  DATA_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}"
  mkdir -p "${DATA_DIR}/applications" \
    "${DATA_DIR}/icons/hicolor/scalable/apps" \
    "${DATA_DIR}/icons/hicolor/512x512/apps" \
    "${DATA_DIR}/icons/hicolor/128x128/apps"

  # Remove legacy dev.tmate.desktop menu entry and icons so the launcher shows only one Teammate entry.
  rm -f \
    "${DATA_DIR}/applications/dev.tmate.desktop.desktop" \
    "${DATA_DIR}/icons/hicolor/scalable/apps/dev.tmate.desktop.svg" \
    "${DATA_DIR}/icons/hicolor/512x512/apps/dev.tmate.desktop.png" \
    "${DATA_DIR}/icons/hicolor/128x128/apps/dev.tmate.desktop.png"

  cp -f "${TMP_DIR}/extract/share/icons/hicolor/scalable/apps/teammate.svg" \
    "${DATA_DIR}/icons/hicolor/scalable/apps/" 2>/dev/null || true
  cp -f "${TMP_DIR}/extract/share/icons/hicolor/512x512/apps/teammate.png" \
    "${DATA_DIR}/icons/hicolor/512x512/apps/" 2>/dev/null || true
  cp -f "${TMP_DIR}/extract/share/icons/hicolor/128x128/apps/teammate.png" \
    "${DATA_DIR}/icons/hicolor/128x128/apps/" 2>/dev/null || true
  if [ -f "${TMP_DIR}/extract/share/applications/teammate.desktop" ]; then
    sed "s|^Exec=.*|Exec=${BIN_DIR}/tmate-desktop|" \
      "${TMP_DIR}/extract/share/applications/teammate.desktop" \
      > "${DATA_DIR}/applications/teammate.desktop"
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
