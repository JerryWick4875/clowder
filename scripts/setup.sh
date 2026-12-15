#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

found=0
root_node=0

workspace_covers() {
  local d="$1"
  { [ -f package.json ] || [ -f pnpm-workspace.yaml ]; } || return 1
  command -v node >/dev/null 2>&1 || return 1
  # shellcheck disable=SC2016  # JS regex/template literal, no shell expansion
  node -e '
const fs = require("fs");
let ws = [];
if (fs.existsSync("package.json")) {
  const pkg = JSON.parse(fs.readFileSync("package.json", "utf8"));
  let w = pkg.workspaces;
  if (w && !Array.isArray(w)) w = w.packages;
  if (Array.isArray(w)) ws = ws.concat(w);
}
if (fs.existsSync("pnpm-workspace.yaml")) {
  for (const line of fs.readFileSync("pnpm-workspace.yaml", "utf8").split(/\r?\n/)) {
    const raw = line.trim();
    if (!raw.startsWith("- ")) continue;
    let val = raw.slice(2).split("#")[0].trim();
    val = val.replace(/^[\x22\x27]+|[\x22\x27]+$/g, "");
    if (val) ws.push(val);
  }
}
const p = process.argv[process.argv.length - 1];
const covered = ws.some((w) => {
  if (typeof w !== "string" || !w || w.startsWith("!")) return false;
  const re = new RegExp("^" + w.replace(/[.+?^${}()|[\]\\]/g, "\\$&").replace(/\*\*/g, "__DS__").replace(/\*/g, "[^/]*").replace(/__DS__/g, ".*") + "$");
  return re.test(p);
});
process.exit(covered ? 0 : 1);
' "$d"
}

if { [ -f package.json ] && { [ -f package-lock.json ] || [ -f pnpm-lock.yaml ] || [ -f yarn.lock ]; }; } || { [ -f pnpm-workspace.yaml ] && [ -f pnpm-lock.yaml ]; }; then
  echo "==> .: install (node workspace)"
  if [ -f pnpm-lock.yaml ]; then
    pnpm install --frozen-lockfile
  elif [ -f yarn.lock ]; then
    yarn install --frozen-lockfile
  else
    npm ci
  fi
  root_node=1
fi

for d in packages/* apps/*; do
  [ -d "$d" ] || continue
  if [ -f "$d/package.json" ]; then
    found=1
    if [ "$root_node" -eq 1 ] && [ ! -f "$d/package-lock.json" ] && [ ! -f "$d/pnpm-lock.yaml" ] && [ ! -f "$d/yarn.lock" ] && workspace_covers "$d"; then
      echo "==> $d: deps installed at repo root (workspace)"
    else
      echo "==> $d: install (node)"
      if [ -f "$d/pnpm-lock.yaml" ]; then
        (cd "$d" && pnpm install --frozen-lockfile)
      elif [ -f "$d/yarn.lock" ]; then
        (cd "$d" && yarn install --frozen-lockfile)
      elif [ -f "$d/package-lock.json" ]; then
        (cd "$d" && npm ci)
      else
        (cd "$d" && npm install)
      fi
    fi
  elif [ -f "$d/pyproject.toml" ]; then
    found=1
    echo "==> $d: install (python)"
    (
      cd "$d" || exit 1
      [ -d .venv ] || python3 -m venv .venv
      if grep -q '^\[tool\.poetry' pyproject.toml; then
        echo "Poetry pyproject is not supported by setup.sh; use PEP 621 [project.optional-dependencies] dev or install dependencies manually" >&2
        exit 1
      fi
      kind="$(.venv/bin/python -c 'import tomllib; d=tomllib.load(open("pyproject.toml","rb")); print("extra" if "dev" in d.get("project",{}).get("optional-dependencies",{}) else "group" if "dev" in d.get("dependency-groups",{}) else "none")')"
      case "$kind" in
        extra) .venv/bin/python -m pip install -e '.[dev]' ;;
        group)
          if .venv/bin/python -m pip install --help 2>&1 | grep -q -- '--group'; then
            .venv/bin/python -m pip install --group dev -e .
          else
            echo "pip does not support --group (requires pip >= 25.1); upgrade pip or declare dev tools in [project.optional-dependencies].dev" >&2
            exit 1
          fi
          ;;
        none) .venv/bin/python -m pip install -e . ;;
        *) echo "unexpected python dependency probe: $kind" >&2; exit 1 ;;
      esac
    )
  elif [ -f "$d/requirements.txt" ]; then
    found=1
    echo "==> $d: install (python)"
    (cd "$d" && { [ -d .venv ] || python3 -m venv .venv; } && .venv/bin/python -m pip install -r requirements.txt)
  elif [ -f "$d/go.mod" ]; then
    found=1
    echo "==> $d: download (go)"
    (cd "$d" && go mod download)
  elif [ -f "$d/Cargo.toml" ]; then
    found=1
    echo "==> $d: fetch (rust)"
    (cd "$d" && cargo fetch)
  fi
done

if [ "$found" -eq 0 ]; then
  echo "No units detected under apps/ or packages/ yet."
  echo "Add a unit with package.json / pyproject.toml / go.mod / Cargo.toml."
fi

if [ -n "${CI:-}" ]; then
  echo "CI: skipping lefthook install and CodeGraph init"
else
  if command -v codegraph >/dev/null 2>&1 || [ -x "$HOME/.local/bin/codegraph" ]; then
    if [ ! -d .codegraph ]; then
      echo "==> CodeGraph: initializing local index (.codegraph/, gitignored)"
      ./scripts/codegraph.sh init
    fi
  else
    echo "codegraph not found; run ./scripts/bootstrap.sh to enable the local code graph"
  fi
fi

if [ -n "${CI:-}" ]; then
  :
elif command -v lefthook >/dev/null 2>&1; then
  lefthook install
elif [ -x node_modules/.bin/lefthook ]; then
  node_modules/.bin/lefthook install
else
  echo "lefthook not found; git hooks are required (run: ./scripts/bootstrap.sh, or brew install lefthook | npm i -D lefthook)" >&2
  exit 1
fi
