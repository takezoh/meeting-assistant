#!/usr/bin/env bash
# Choose a Python 3.12+ for the meeting-report environment bootstrap and run setup.py.
set -euo pipefail

say() { printf "[setup] %s\n" "$*" >&2; }

# Python 3.12+: mise's python if mise is installed, else the first suitable one on PATH.
PYBIN=""
CANDIDATES=()
if command -v mise >/dev/null 2>&1; then
  CANDIDATES+=("$(mise which python3 2>/dev/null || true)")
fi
CANDIDATES+=("$(command -v python3.13 || true)" "$(command -v python3.12 || true)" "$(command -v python3 || true)")
for p in "${CANDIDATES[@]}"; do
  [ -z "$p" ] && continue
  if [ -x "$p" ] && "$p" -c 'import sys; sys.exit(sys.version_info < (3, 12))' 2>/dev/null; then
    PYBIN="$p"
    break
  fi
done
if [ -z "$PYBIN" ]; then
  say "ERROR: no python3.12+ found. install via mise or pyenv first."
  exit 1
fi
say "python: $PYBIN ($($PYBIN --version))"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec "$PYBIN" "$SCRIPT_DIR/setup.py"
