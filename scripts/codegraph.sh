#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

bin="${CODEGRAPH_BIN:-}"
if [ -n "$bin" ]; then
  if [ ! -x "$bin" ]; then
    echo "codegraph not executable: $bin" >&2
    exit 1
  fi
elif command -v codegraph >/dev/null 2>&1; then
  bin="$(command -v codegraph)"
elif [ -x "$HOME/.local/bin/codegraph" ]; then
  bin="$HOME/.local/bin/codegraph"
else
  echo "codegraph not found; run ./scripts/bootstrap.sh" >&2
  exit 1
fi

export CODEGRAPH_TELEMETRY="${CODEGRAPH_TELEMETRY:-0}"
if [ "$#" -eq 0 ]; then
  set -- help
fi
exec "$bin" "$@"
