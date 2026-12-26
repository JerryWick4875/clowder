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

# ---- local Cargo cache: old mtimes must not reuse a different checkout ----
if [ "$(uname -s)" = Linux ]; then
  cache_test() (
    set -eu
    unset CI CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_BUILD_DIR
    export CLOWDER_CARGO_CACHE="$tmp/cache root"
    unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY
    cd "$tmp" || exit 1
    git init -q cache-a || exit 1
    cd cache-a || exit 1
    mkdir -p apps/demo/src
    cp -r "$ROOT/scripts" .
    printf '[workspace]\nmembers = ["apps/demo"]\n' > Cargo.toml
    printf '[package]\nname = "demo"\nversion = "0.1.0"\nedition = "2021"\n' > apps/demo/Cargo.toml
    echo '#[test] fn a() {}' > apps/demo/src/lib.rs
    git add .
    git -c user.name=fixture -c user.email=test@example.invalid commit -qm fixture || exit 1
    git worktree add -q --detach ../cache-b || exit 1
    echo '#[test] fn b() { panic!("expected failure") }' > ../cache-b/apps/demo/src/lib.rs
    touch -t 202001010000 apps/demo/src/lib.rs ../cache-b/apps/demo/src/lib.rs
    ./scripts/check.sh test || exit 1
    [ ! -e target ] || exit 1
    [ -d "$CLOWDER_CARGO_CACHE" ] || exit 1
    if ../cache-b/scripts/check.sh test > "$tmp/b.log" 2>&1; then exit 1; fi
    grep -q 'expected failure' "$tmp/b.log" || exit 1
    [ ! -e ../cache-b/target ] || exit 1
    [ "$(find "$CLOWDER_CARGO_CACHE" -name target -type d | wc -l)" -eq 1 ] || exit 1
    ./scripts/check.sh test
  )
  expect_rc "shared Cargo cache switches A/B/A with old timestamps" 0 cache_test
  cache_probe() (
    unset CI CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_BUILD_DIR
    unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY
    cd "$tmp/cache-a" || exit 1
    PATH="$tmp/probe:$PATH" CLOWDER_CARGO_CACHE="$1" ./scripts/check.sh test
  )
  mkdir "$tmp/probe"
  cat > "$tmp/probe/cargo" <<'EOF_PROBE'
#!/usr/bin/env bash
slot="${CARGO_TARGET_DIR%/target}"
if flock -n "$slot" true; then exit 1; fi
for fd in /proc/self/fd/*; do
  if [ "$fd" -ef "$slot" ]; then exit 1; fi
done
EOF_PROBE
  chmod +x "$tmp/probe/cargo"
  expect_rc "Cargo runs under lock without inheriting it" 0 cache_probe "$tmp/cache root"
  expect_rc "reject a cache in another worktree" 2 cache_probe "$tmp/cache-b/cache"
  mkdir "$tmp/redirect"
  ln -s "$tmp/redirect" "$tmp/clowder-cargo-v1"
  expect_rc "reject redirected cache directories" 2 cache_probe "$tmp"
fi

# ---- pre-push: both lanes must run all checks and propagate failures ----
push="$tmp/push"
mkdir -p "$push/apps/web" "$push/packages/core" "$push/bin"
cp -r "$ROOT/scripts" "$push/"
touch "$push/packages/core/Cargo.toml"
cat > "$push/apps/web/package.json" <<'EOF_NODE'
{"scripts":{"typecheck":"echo types >> ../../steps","test":"echo tests >> ../../steps; exit 1"}}
EOF_NODE
cat > "$push/bin/cargo" <<'EOF_CARGO'
#!/usr/bin/env bash
echo "$*" >> ../../steps
[ "$1" != check ]
EOF_CARGO
chmod +x "$push/bin/cargo"
push_check() {
  : > "$push/steps"
  expect_rc "pre-push $1 propagates failure" 1 env CLOWDER_CARGO_CACHE=0 PATH="$push/bin:$PATH" "$push/scripts/check.sh" "$1"
  if [ "$(cat "$push/steps")" = "$2" ]; then
    ok "pre-push $1 runs only its own typecheck and tests in order"
  else
    not_ok "pre-push $1 ran unexpected checks"
  fi
}
push_check push-rust $'check --all-targets\ntest'
push_check push-other $'types\ntests'

# Explicit Cargo paths and CI must work even when the optional root is invalid.
check_path() (
  unset CI CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_BUILD_DIR
  PATH="$push/bin:$PATH" env CLOWDER_CARGO_CACHE=relative "$@" "$push/scripts/check.sh" test packages/core
)
expect_rc "reject a relative Cargo cache root" 2 check_path
expect_rc "CI ignores local Cargo cache" 0 check_path CI=1
expect_rc "explicit Cargo target takes precedence" 0 check_path CARGO_TARGET_DIR="$tmp/explicit"
expect_rc "explicit Cargo build directory takes precedence" 0 check_path CARGO_BUILD_BUILD_DIR="$tmp/build"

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
