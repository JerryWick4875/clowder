#!/usr/bin/env bash
set -euo pipefail

mode="${1:-staged}"
bin="${GITLEAKS_BIN:-gitleaks}"

if ! command -v "$bin" >/dev/null 2>&1 && [ ! -x "$bin" ]; then
  echo "gitleaks not found; secret scan is required (run: ./scripts/bootstrap.sh, or brew install gitleaks)" >&2
  exit 1
fi

if [ "$mode" = "full" ]; then
  exec "$bin" detect --no-banner --source .
else
  exec "$bin" protect --staged --no-banner
fi
