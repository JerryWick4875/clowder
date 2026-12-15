#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
tmp="$(mktemp -d)" || exit 1
cleanup() {
  if [ -n "${tmp:-}" ] && [ -d "$tmp" ]; then
    rm -rf -- "$tmp"
  fi
}
trap cleanup EXIT

pass=0
fail=0
ok() { pass=$((pass + 1)); echo "ok - $1"; }
not_ok() { fail=$((fail + 1)); echo "FAIL - $1" >&2; }

expect_rc() {
  local name="$1" want="$2"
  shift 2
  local rc=0
  "$@" >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq "$want" ]; then ok "$name"; else not_ok "$name (want $want, got $rc)"; fi
}

msg() { printf '%s' "$1" > "$tmp/msg"; }

# ---- commit-msg.sh ----
msg 'feat(auth): 支持 token 刷新
'; expect_rc "valid Chinese subject" 0 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"
msg 'bad message
'; expect_rc "reject invalid" 1 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"
msg 'feat:   
'; expect_rc "reject whitespace subject" 1 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"
msg 'fix: ok
# ------------------------ >8 ------------------------
diff --git a/x b/x
'; expect_rc "ignore scissors section" 0 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"
msg 'Merge branch main
'; expect_rc "allow merge" 0 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"
msg 'amend! feat: x
'; expect_rc "allow amend!" 0 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"
msg 'fixup! feat: x
'; expect_rc "strict rejects fixup PR title" 1 env COMMIT_MSG_STRICT=1 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"
msg 'feat: 正常标题
'; expect_rc "strict accepts conventional PR title" 0 env COMMIT_MSG_STRICT=1 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"
msg 'feat(API): upper scope
'; expect_rc "reject uppercase scope" 1 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"
msg 'feat: 
'; expect_rc "reject empty subject" 1 "$ROOT/scripts/commit-msg.sh" "$tmp/msg"

# ---- check.sh ----
repo="$tmp/repo"
mkdir -p "$repo"
cp -r "$ROOT/scripts" "$repo/scripts"

expect_rc "bootstrap empty template" 0 "$repo/scripts/check.sh" all
expect_rc "unknown command" 2 "$repo/scripts/check.sh" typo

mkdir -p "$repo/apps/a"
cat > "$repo/apps/a/package.json" <<'EOF'
{"name":"a","private":true,"scripts":{"lint":"echo lint","typecheck":"echo tc","test":"echo test"}}
EOF
expect_rc "node unit all pass" 0 "$repo/scripts/check.sh" all

cat > "$repo/apps/a/package.json" <<'EOF'
{"name":"a","private":true,"scripts":{"lint":"echo lint"}}
EOF
expect_rc "node missing test in CI fails" 1 env CI=1 "$repo/scripts/check.sh" all
expect_rc "node missing test locally skips" 0 env -u CI "$repo/scripts/check.sh" all

cat > "$repo/apps/a/package.json" <<'EOF'
{"name":"a","private":true,"scripts":{"lint":"echo lint","typecheck":"echo tc","test":"exit 1"}}
EOF
expect_rc "node failing test fails" 1 "$repo/scripts/check.sh" all

rm -rf "$repo/apps/a"
mkdir -p "$repo/apps/py/.venv/bin"
cat > "$repo/apps/py/pyproject.toml" <<'EOF'
[project]
name = "py"
version = "0.1.0"
EOF
cat > "$repo/apps/py/.venv/bin/python" <<'EOF'
#!/usr/bin/env bash
echo "fake-python $*"
EOF
chmod +x "$repo/apps/py/.venv/bin/python"
expect_rc "python unit uses venv" 0 "$repo/scripts/check.sh" all
out="$("$repo/scripts/check.sh" all 2>&1 || true)"
if grep -q 'fake-python -m ruff check' <<< "$out"; then
  ok "python venv path resolves inside unit"
else
  not_ok "python venv path resolves inside unit"
fi

mkdir -p "$repo/apps/req/.venv/bin"
printf 'requests==2.0\n' > "$repo/apps/req/requirements.txt"
cp "$repo/apps/py/.venv/bin/python" "$repo/apps/req/.venv/bin/python"
expect_rc "requirements-only unit detected" 0 "$repo/scripts/check.sh" test apps/req

expect_rc "missing target fails" 1 "$repo/scripts/check.sh" all apps/missing
mkdir -p "$repo/apps/empty"
expect_rc "unrecognized target fails" 1 "$repo/scripts/check.sh" all apps/empty
expect_rc "extra args fail" 2 "$repo/scripts/check.sh" all apps/py extra

mkdir -p "$tmp/fakego" "$repo/apps/g"
printf 'module example.com/g\n\ngo 1.23\n' > "$repo/apps/g/go.mod"
cat > "$tmp/fakego/go" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat > "$tmp/fakego/gofmt" <<'EOF'
#!/usr/bin/env bash
exit 1
EOF
chmod +x "$tmp/fakego/go" "$tmp/fakego/gofmt"
expect_rc "gofmt failure fails" 1 env PATH="$tmp/fakego:/usr/bin:/bin" "$repo/scripts/check.sh" all apps/g

# ---- secrets.sh ----
mkdir -p "$tmp/nobin" "$tmp/fakebin"
cat > "$tmp/fakebin/gitleaks" <<'EOF'
#!/usr/bin/env bash
echo "fake-gitleaks $*"
EOF
chmod +x "$tmp/fakebin/gitleaks"
expect_rc "missing gitleaks fails" 1 env GITLEAKS_BIN="$tmp/nobin/gitleaks" "$ROOT/scripts/secrets.sh" staged
expect_rc "gitleaks present passes" 0 env GITLEAKS_BIN="$tmp/fakebin/gitleaks" "$ROOT/scripts/secrets.sh" staged

# ---- codegraph.sh ----
mkdir -p "$tmp/fakecg"
cat > "$tmp/fakecg/codegraph" <<'EOF'
#!/usr/bin/env bash
printf 'fake-codegraph %s\n' "$*"
EOF
chmod +x "$tmp/fakecg/codegraph"
out="$(CODEGRAPH_BIN="$tmp/fakecg/codegraph" "$ROOT/scripts/codegraph.sh" explore "hello" 2>&1)"
if grep -q '^fake-codegraph explore hello$' <<< "$out"; then
  ok "codegraph wrapper passes args"
else
  not_ok "codegraph wrapper passes args"
fi
out="$(CODEGRAPH_BIN="$tmp/fakecg/codegraph" "$ROOT/scripts/codegraph.sh" 2>&1)"
if grep -q '^fake-codegraph help$' <<< "$out"; then
  ok "codegraph wrapper defaults to help"
else
  not_ok "codegraph wrapper defaults to help"
fi
expect_rc "codegraph nonexistent bin fails" 1 env CODEGRAPH_BIN="$tmp/nobin/codegraph" "$ROOT/scripts/codegraph.sh" status

# ---- init.sh ----
initrepo="$tmp/initrepo"
mkdir -p "$initrepo/scripts" "$initrepo/docs/adr"
cp "$ROOT/scripts/init.sh" "$initrepo/scripts/"
cat > "$initrepo/AGENTS.md" <<'EOF'
# <Project>

一句话定位：<这个项目为谁解决什么问题>。
EOF
cat > "$initrepo/README.md" <<'EOF'
# AI Repo Template（monorepo）

模板说明。
EOF
cat > "$initrepo/LICENSE" <<'EOF'
MIT License

Copyright (c) 2026 <your name>
EOF
cat > "$initrepo/docs/brief.md" <<'EOF'
# <Project>

## 目标用户与问题

<待补充> 谁在什么情况下遇到什么问题？
EOF
"$initrepo/scripts/init.sh" "demo" "Alice" >/dev/null
if grep -q '^# demo$' "$initrepo/AGENTS.md" && grep -q '^# demo$' "$initrepo/README.md"; then
  ok "init replaces project name"
else
  not_ok "init replaces project name"
fi
if grep -q 'Copyright (c) 2026 Alice' "$initrepo/LICENSE" && ! grep -q '<your name>' "$initrepo/LICENSE"; then
  ok "init replaces author"
else
  not_ok "init replaces author"
fi
if ! grep -q '<Project>' "$initrepo/docs/brief.md"; then
  ok "init updates brief"
else
  not_ok "init updates brief"
fi
if [ "$(cat "$initrepo/README.md")" = "# demo" ]; then
  ok "init resets README to title only"
else
  not_ok "init resets README to title only"
fi
if command -v just >/dev/null 2>&1; then
  dry="$(cd "$ROOT" || exit 1; just --dry-run init my-project "Your Name" 2>&1)" || true
  if grep -q "'Your Name'" <<< "$dry"; then
    ok "just init preserves author with spaces"
  else
    not_ok "just init preserves author with spaces"
  fi
fi

echo
echo "template tests: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
