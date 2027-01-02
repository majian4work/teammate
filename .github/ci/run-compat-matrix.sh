#!/usr/bin/env bash
# Run the Epoch 1 cross-version compatibility matrix (`apps/daemon/tests/compat_matrix.rs`)
# against every baseline listed in `.github/ci/compat-baselines.toml` (or a specific baseline id),
# followed by the Epoch 2 cross-epoch handshake (`apps/daemon/tests/cross_epoch.rs`).
# Extra cargo test args apply to `compat_matrix` only.
#
# Usage:
#   .github/ci/run-compat-matrix.sh [--baseline <id>] [-- <extra cargo test args>]
#
# Examples:
#   .github/ci/run-compat-matrix.sh
#   .github/ci/run-compat-matrix.sh --baseline epoch1-pre-v0.4.0 -- l0_

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
MANIFEST="$REPO_ROOT/.github/ci/compat-baselines.toml"
PROFILE="${TMATE_COMPAT_PROFILE:-release}"
FILTER_BASELINE=""
EXTRA_ARGS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --baseline)
      FILTER_BASELINE="${2:?missing baseline id}"
      shift 2
      ;;
    --)
      shift
      EXTRA_ARGS=("$@")
      break
      ;;
    *)
      EXTRA_ARGS+=("$1")
      shift
      ;;
  esac
done

export PATH="$HOME/.cargo/bin:$PATH"

echo "== Building current HEAD binaries (${PROFILE}) =="
if [ "$PROFILE" = "release" ]; then
  (cd "$REPO_ROOT" && cargo build --release -p tmated -p tmate -p tmate-runner)
  NEW_BIN_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release"
else
  (cd "$REPO_ROOT" && cargo build -p tmated -p tmate -p tmate-runner)
  NEW_BIN_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug"
fi

# Parse [[baseline]] entries from .github/ci/compat-baselines.toml without requiring Python 3.11+.
if command -v python3 >/dev/null 2>&1 && python3 --version >/dev/null 2>&1; then
  PYTHON_BIN="python3"
else
  PYTHON_BIN="python"
fi

BASELINES="$("$PYTHON_BIN" - "$MANIFEST" "$FILTER_BASELINE" <<'PY'
import re, sys
from pathlib import Path

manifest = Path(sys.argv[1]).read_text(encoding="utf-8")
want = sys.argv[2]
blocks = re.split(r"(?m)^\s*\[\[baseline\]\]\s*$", manifest)[1:]
for blk in blocks:
    kv = {}
    for line in blk.splitlines():
        line = line.split("#", 1)[0].strip()
        m = re.match(r'^([a-zA-Z0-9_]+)\s*=\s*"([^"]*)"$', line)
        if m:
            kv[m.group(1)] = m.group(2)
    bid = kv.get("id", "")
    gref = kv.get("git_ref", "")
    rtag = kv.get("release_tag", "")
    if not bid or not gref:
        continue
    if want and bid != want:
        continue
    print(f"{bid}\t{gref}\t{rtag}")
PY
)"

if [ -z "$BASELINES" ]; then
  echo "No matching baselines found in $MANIFEST (filter='${FILTER_BASELINE}')" >&2
  exit 1
fi

while IFS=$'\t' read -r BASELINE_ID GIT_REF RELEASE_TAG; do
  echo ""
  echo "================================================================"
  echo "Baseline: ${BASELINE_ID} (ref=${GIT_REF}, tag=${RELEASE_TAG:-none})"
  echo "================================================================"
  OLD_BIN_DIR="$("$SCRIPT_DIR/compat-fetch-baseline.sh" "$GIT_REF" "$RELEASE_TAG")"
  echo "  OLD_BIN_DIR=${OLD_BIN_DIR}"
  echo "  NEW_BIN_DIR=${NEW_BIN_DIR}"
  (
    cd "$REPO_ROOT"
    TMATE_COMPAT_BASELINE_ID="$BASELINE_ID" \
    TMATE_COMPAT_OLD_BIN_DIR="$OLD_BIN_DIR" \
    TMATE_COMPAT_NEW_BIN_DIR="$NEW_BIN_DIR" \
      cargo test -p tmated --test compat_matrix -- --ignored --nocapture --test-threads=1 ${EXTRA_ARGS[@]+"${EXTRA_ARGS[@]}"}
    # Epoch 2 first-frame handshake against the same Epoch 1 binaries (EPOCH2.md §8).
    TMATE_COMPAT_BASELINE_ID="$BASELINE_ID" \
    TMATE_COMPAT_OLD_BIN_DIR="$OLD_BIN_DIR" \
      cargo test -p tmated --test cross_epoch -- --ignored --nocapture --test-threads=1
  )
done <<< "$BASELINES"
