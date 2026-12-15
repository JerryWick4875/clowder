#!/usr/bin/env bash
set -euo pipefail

msg_file="${1:?usage: commit-msg.sh <commit-msg-file>}"

# Strip the scissors section from git commit -v, ignore comment/blank lines, use the first line as header
subject="$(sed '/^# -* >8 -*$/,$d' "$msg_file" | grep -v '^#' | sed '/^[[:space:]]*$/d' | head -n1 || true)"

if [ -z "$subject" ]; then
  echo "commit-msg: empty commit message" >&2
  exit 1
fi

# Allow git / tool generated commits (disabled in strict PR-title mode)
if [ "${COMMIT_MSG_STRICT:-0}" != "1" ]; then
  case "$subject" in
    Merge\ *|Revert\ \"*|fixup!\ *|squash!\ *|amend!\ *|Initial\ commit)
      exit 0
      ;;
  esac
fi

types='feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert'
pattern="^(${types})(\([a-z0-9._/-]+\))?!?: [^[:space:]].*"

if ! printf '%s\n' "$subject" | grep -Eq "$pattern"; then
  cat >&2 <<'EOF'
commit-msg: message does not follow Conventional Commits.

  <type>(<scope>): <中文摘要>

  types: feat fix docs style refactor perf test build ci chore revert
  scope: lowercase (a-z 0-9 . _ / -), optional
  examples:
    feat(auth): 支持 token 自动刷新
    fix: 修复空用户列表报错
    refactor!: 移除旧版 v1 API

  Merge / Revert / fixup! / squash! / amend! / Initial commit are allowed for commits (not PR titles).
EOF
  exit 1
fi

len=${#subject}
if [ "$len" -gt 100 ]; then
  echo "commit-msg: header is $len chars (max 100)" >&2
  exit 1
fi

exit 0
