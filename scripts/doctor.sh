#!/usr/bin/env bash
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

errors=0
warns=0

ok()   { printf 'ok   %s\n' "$*"; }
warn() { printf 'WARN %s\n' "$*"; warns=$((warns + 1)); }
err()  { printf 'ERR  %s\n' "$*" >&2; errors=$((errors + 1)); }

# ---- required ----
if command -v git >/dev/null 2>&1; then
  ok "git $(git --version | awk '{print $3}')"
else
  err "git not found"
fi
if [ -d .git ]; then
  ok "git repository"
elif [ -f .git ] && git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  ok "git worktree"
else
  err "not a git repository (run: git init -b main)"
fi
if command -v just >/dev/null 2>&1; then
  ok "just $(just --version 2>/dev/null | awk '{print $2}')"
else
  err "just not found (install: https://just.systems/)"
fi

# ---- recommended ----
if command -v lefthook >/dev/null 2>&1; then
  ok "lefthook"
elif [ -x node_modules/.bin/lefthook ]; then
  ok "lefthook (node_modules)"
else
  err "lefthook not found (required for git hooks; install: brew install lefthook | npm i -D lefthook)"
fi

if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  hp="$(git config core.hooksPath 2>/dev/null || true)"
  if [ -n "$hp" ]; then
    case "$hp" in
      /*) hooks_dir="$hp" ;;
      *) hooks_dir="$(git rev-parse --show-toplevel)/$hp" ;;
    esac
  else
    hooks_dir="$(git rev-parse --git-path hooks 2>/dev/null || echo .git/hooks)"
  fi
  missing=""
  for h in pre-commit commit-msg pre-push; do
    [ -x "$hooks_dir/$h" ] || missing="$missing $h"
  done
  if [ -z "$missing" ]; then
    ok "git hooks installed"
  else
    warn "git hooks missing:$missing (run: just setup)"
  fi
fi

if command -v gh >/dev/null 2>&1; then
  if gh auth status >/dev/null 2>&1; then
    ok "gh authenticated"
  else
    warn "gh not authenticated (run: gh auth login)"
  fi
else
  warn "gh not found (install: https://cli.github.com/)"
fi

if command -v node >/dev/null 2>&1; then
  ok "node $(node --version)"
else
  warn "node not found (needed only for Node units)"
fi
if command -v python3 >/dev/null 2>&1; then
  ok "python3 $(python3 --version 2>&1 | awk '{print $2}')"
else
  warn "python3 not found (needed for Python units and just init)"
fi
if command -v gitleaks >/dev/null 2>&1; then
  ok "gitleaks"
else
  err "gitleaks not found (required by pre-commit secret scan: brew install gitleaks)"
fi

if command -v codegraph >/dev/null 2>&1 || [ -x "$HOME/.local/bin/codegraph" ]; then
  cg_bin="$(command -v codegraph 2>/dev/null || echo "$HOME/.local/bin/codegraph")"
  cg_ver="$("$cg_bin" version 2>/dev/null | head -n1 || true)"
  ok "codegraph ${cg_ver:-installed}"
  if [ -d .codegraph ]; then
    ok ".codegraph index present"
  else
    warn ".codegraph not initialized (run: just graph-init)"
  fi
else
  warn "codegraph not found (run: ./scripts/bootstrap.sh)"
fi

if [ -f AGENTS.md ]; then
  ok "AGENTS.md"
else
  err "AGENTS.md missing"
fi

# ---- template placeholders ----
placeholders="$(grep -l -E '<Project>|<your name>|<待补充>|^# AI Repo Template|<这个项目为谁解决什么问题>|<Term>' AGENTS.md README.md LICENSE docs/brief.md GLOSSARY.md 2>/dev/null || true)"
if [ -n "$placeholders" ]; then
  warn "template placeholders remain in: $(echo "$placeholders" | tr '\n' ' ')(run: just init <project-name> \"<author>\" and fill remaining placeholders manually)"
else
  ok "no template placeholders"
fi

# ---- units ----
units=""
for d in packages/* apps/*; do
  [ -d "$d" ] || continue
  if [ -f "$d/package.json" ] || [ -f "$d/pyproject.toml" ] || [ -f "$d/requirements.txt" ] || [ -f "$d/go.mod" ] || [ -f "$d/Cargo.toml" ]; then
    units="$units $d"
  fi
done
if [ -n "$units" ]; then
  ok "units:$units"
else
  warn "no business units yet (template bootstrap)"
fi

echo
echo "doctor: $errors error(s), $warns warning(s)"
if [ "$errors" -gt 0 ]; then
  echo "next: ./scripts/bootstrap.sh  (installs missing tools into ~/.local/bin)"
fi
[ "$errors" -eq 0 ]
