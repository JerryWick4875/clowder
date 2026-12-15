#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

cmd="${1:-all}"
if [ "$#" -gt 0 ]; then shift; fi
if [ "$#" -gt 1 ]; then
  echo "usage: check.sh <all|lint|typecheck|test|fmt|dev> [path]" >&2
  exit 2
fi
target="${1:-}"

case "$cmd" in
  all|lint|typecheck|test|fmt|dev) ;;
  *) echo "unknown command: $cmd (expected all|lint|typecheck|test|fmt|dev)" >&2; exit 2 ;;
esac

failed=0
found=0
executed=0
skipped=0

fail() { echo "FAIL: $*" >&2; failed=1; }
skip() { echo "SKIP: $*"; skipped=$((skipped + 1)); }

has_node_script() {
  local dir="$1" name="$2"
  (cd "$dir" && node -e 'const p=require("./package.json");process.exit(p.scripts&&p.scripts[process.argv[1]]?0:1)' "$name")
}

run_step() {
  local dir="$1"; shift
  printf '\n==> %s: %s\n' "$dir" "$*"
  executed=$((executed + 1))
  if ! (cd "$dir" && "$@"); then
    fail "$dir: $*"
  fi
}

node_pm() {
  local d="$1" root_ws=0
  if { [ -f package.json ] && grep -q '"workspaces"' package.json; } || [ -f pnpm-workspace.yaml ]; then root_ws=1; fi
  if [ -f "$d/pnpm-lock.yaml" ]; then echo pnpm
  elif [ -f "$d/yarn.lock" ]; then echo yarn
  elif [ -f "$d/package-lock.json" ]; then echo npm
  elif [ "$root_ws" -eq 1 ] && [ -f pnpm-lock.yaml ]; then echo pnpm
  elif [ "$root_ws" -eq 1 ] && [ -f yarn.lock ]; then echo yarn
  else echo npm
  fi
}

check_node() {
  local d="$1" c="$2" pm s
  if ! command -v node >/dev/null 2>&1; then
    fail "$d: node not found"
    return
  fi
  pm="$(node_pm "$d")"
  case "$c" in
    all)
      for s in lint typecheck test; do
        if has_node_script "$d" "$s"; then
          run_step "$d" "$pm" run "$s"
        elif [ -n "${CI:-}" ]; then
          fail "$d: missing '$s' script"
        else
          skip "$d has no '$s' script"
        fi
      done
      if has_node_script "$d" fmt:check; then run_step "$d" "$pm" run fmt:check; fi
      ;;
    lint)
      if has_node_script "$d" lint; then
        run_step "$d" "$pm" run lint
      elif [ -n "${CI:-}" ]; then
        fail "$d: missing 'lint' script"
      else
        skip "$d has no 'lint' script"
      fi
      if has_node_script "$d" fmt:check; then run_step "$d" "$pm" run fmt:check; fi
      ;;
    dev)
      if has_node_script "$d" dev; then run_step "$d" "$pm" run dev; else skip "$d has no 'dev' script"; fi
      ;;
    *)
      if has_node_script "$d" "$c"; then
        run_step "$d" "$pm" run "$c"
      elif [ -n "${CI:-}" ]; then
        fail "$d: missing '$c' script"
      else
        skip "$d has no '$c' script"
      fi
      ;;
  esac
}

check_python() {
  local d="$1" c="$2" py="python3"
  if [ -x "$d/.venv/bin/python" ]; then py=".venv/bin/python"; fi
  case "$c" in
    all)
      run_step "$d" "$py" -m ruff check .
      run_step "$d" "$py" -m ruff format --check .
      run_step "$d" "$py" -m mypy .
      run_step "$d" "$py" -m pytest
      ;;
    lint)
      run_step "$d" "$py" -m ruff check .
      run_step "$d" "$py" -m ruff format --check .
      ;;
    typecheck) run_step "$d" "$py" -m mypy . ;;
    test) run_step "$d" "$py" -m pytest ;;
    fmt) run_step "$d" "$py" -m ruff format . ;;
    dev) skip "$d: no dev recipe" ;;
  esac
}

check_go() {
  local d="$1" c="$2"
  case "$c" in
    all)
      run_step "$d" go vet ./...
      # shellcheck disable=SC2016  # single-quoted command is expanded by bash -c
      run_step "$d" bash -c 'if ! out="$(gofmt -l .)"; then exit 1; fi; if [ -n "$out" ]; then echo "gofmt needs: $out"; exit 1; fi'
      run_step "$d" go build ./...
      run_step "$d" go test ./...
      ;;
    lint)
      run_step "$d" go vet ./...
      # shellcheck disable=SC2016  # single-quoted command is expanded by bash -c
      run_step "$d" bash -c 'if ! out="$(gofmt -l .)"; then exit 1; fi; if [ -n "$out" ]; then echo "gofmt needs: $out"; exit 1; fi'
      ;;
    typecheck) run_step "$d" go build ./... ;;
    test) run_step "$d" go test ./... ;;
    fmt) run_step "$d" gofmt -w . ;;
    dev) skip "$d: no dev recipe" ;;
  esac
}

check_rust() {
  local d="$1" c="$2"
  case "$c" in
    all)
      run_step "$d" cargo clippy --all-targets -- -D warnings
      run_step "$d" cargo fmt --check
      run_step "$d" cargo test
      ;;
    lint)
      run_step "$d" cargo clippy --all-targets -- -D warnings
      run_step "$d" cargo fmt --check
      ;;
    typecheck) run_step "$d" cargo check --all-targets ;;
    test) run_step "$d" cargo test ;;
    fmt) run_step "$d" cargo fmt ;;
    dev) skip "$d: no dev recipe" ;;
  esac
}

target_provided=0
if [ -n "$target" ]; then
  target_provided=1
  if [ ! -d "$target" ]; then
    echo "FAIL: target not found: $target" >&2
    exit 1
  fi
  dirs=("$target")
else
  dirs=(packages/* apps/*)
fi

for d in "${dirs[@]}"; do
  [ -d "$d" ] || continue
  if [ -f "$d/package.json" ]; then
    found=1
    check_node "$d" "$cmd"
  elif [ -f "$d/pyproject.toml" ] || [ -f "$d/requirements.txt" ]; then
    found=1
    check_python "$d" "$cmd"
  elif [ -f "$d/go.mod" ]; then
    found=1
    check_go "$d" "$cmd"
  elif [ -f "$d/Cargo.toml" ]; then
    found=1
    check_rust "$d" "$cmd"
  fi
done

if [ "$found" -eq 0 ]; then
  if [ "$target_provided" -eq 1 ]; then
    echo "FAIL: no recognized unit at: $target" >&2
    exit 1
  fi
  echo "No units detected under apps/ or packages/ yet (template bootstrap)."
  echo "Add a unit with package.json / pyproject.toml / go.mod / Cargo.toml."
  exit 0
fi

if [ "$executed" -eq 0 ] && [ "$skipped" -eq 0 ]; then
  fail "no checks executed"
fi

exit "$failed"
