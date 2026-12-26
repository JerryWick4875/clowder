#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
suite=$(mktemp -d)
trap 'rm -rf -- "$suite"' EXIT
readonly installed="$suite/Clowder 安装" samples="$suite/samples"
mkdir "$installed"
deploy/install.sh --prefix "$installed"
deploy/test-artifacts.sh "$installed/bin" "$installed/web" "$samples"

# Keep the shared installation and samples immutable across cases.
run_case() {
  local root prefix
  root=$(mktemp -d "$suite/case.XXXXXXXX")
  prefix="$root/Clowder 安装"
  cp -a "$installed" "$prefix"
  "$@"
}

reject_install() {
  local code=0
  deploy/install.sh --prefix "$1" >"$root/output" 2>&1 || code=$?
  if [[ $code != 1 ]] || ! grep -Fq "$2" "$root/output"; then
    cat "$root/output" >&2
    exit 1
  fi
}

install_clean_prefix() {
  (
    cd "$prefix"
    for app in clowder-server clowder-daemon clowder-cli; do
      test -x "bin/$app"
    done
    test -s web/index.html
    node -e '
      const m = require("./manifest.json")
      const assert = require("node:assert/strict")
      assert.deepEqual(m, {commit: process.argv[1], protocol_version: 1,
        server_schema: 8, daemon_chat_schema: 4})' "$1"
    sha256sum --strict --check SHA256SUMS
    find bin web manifest.json -type f | LC_ALL=C sort | diff - <(cut -c67- SHA256SUMS)
  )
  echo 'PASS install_clean_prefix'
}

install_conflict_keeps_state() {
  openssl rand -hex 24 | "$prefix/bin/clowder-server" init --database "$root/clowder.db" --username admin
  printf '{}\n' >"$root/instances.json"
  cp "$root/clowder.db" "$root/db-before"
  cp "$root/instances.json" "$root/config-before"
  local inode
  inode=$(stat -c %i "$prefix")
  deploy/install.sh --prefix "$prefix"
  test "$(stat -c %i "$prefix")" = "$inode"
  touch "$prefix/.extra"
  reject_install "$prefix" 安装目录冲突
  test -f "$prefix/.extra"
  rm "$prefix/.extra"
  diff -qr "$samples/good" "$prefix"
  cmp "$root/db-before" "$root/clowder.db"
  cmp "$root/config-before" "$root/instances.json"
  echo 'PASS install_conflict_keeps_state'
}

failed_build_leaves_no_partial_install() {
  mkdir "$root/broken"
  printf '%s\n' '#!/bin/sh' 'echo npm-build-failed >&2' 'exit 1' >"$root/broken/npm"
  chmod +x "$root/broken/npm"
  PATH="$root/broken:$PATH" reject_install "$root/new" npm-build-failed
  PATH="$root/broken:$PATH" reject_install "$prefix" npm-build-failed
  diff -qr "$samples/good" "$prefix"
  test ! -e "$root/new"
  test -z "$(find "$root" -name '.clowder.*' -print -quit)"
  echo 'PASS failed_build_leaves_no_partial_install'
}

mixed_artifact_checksum_rejected() {
  cp -a "$samples/mixed" "$root/candidate"
  reject_install "$root/candidate" 安装目录冲突
  diff -qr "$samples/mixed" "$root/candidate"
  echo 'PASS mixed_artifact_checksum_rejected'
}

unsafe_targets_rejected() {
  ln -s "$prefix" "$root/link"
  reject_install "$root/link" 符号链接
  mkdir "$root/untrusted"
  mkfifo "$root/untrusted/manifest.json"
  reject_install "$root/untrusted" 特殊文件
  (
    flock -n 7
    reject_install "$prefix" 已有安装正在进行
  ) 7<"$root"
  diff -qr "$samples/good" "$prefix"
  echo 'PASS unsafe_targets_rejected'
}

unsafe_web_asset_rejected() {
  mkdir "$root/broken"
  cat >"$root/broken/npm" <<'STUB'
#!/usr/bin/env bash
set -eu
if [[ $1 == run ]]; then
  mkdir apps/web/dist
  echo 'index' >apps/web/dist/index.html
  ln -s index.html apps/web/dist/link
fi
STUB
  chmod +x "$root/broken/npm"
  PATH="$root/broken:$PATH" reject_install "$root/new" 'Web 资源必须是常规文件'
  test ! -e "$root/new"
  echo 'PASS unsafe_web_asset_rejected'
}

run_case install_clean_prefix "$(git rev-parse HEAD)"
run_case install_conflict_keeps_state
run_case failed_build_leaves_no_partial_install
run_case mixed_artifact_checksum_rejected
run_case unsafe_targets_rejected
run_case unsafe_web_asset_rejected
