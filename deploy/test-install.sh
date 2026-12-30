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
  deploy/install.sh --prefix "$1" "${@:3}" >"$root/output" 2>&1 || code=$?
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
    test -s web/reminders/worker.js
    node -e '
      const m = require("./manifest.json")
      const assert = require("node:assert/strict")
      assert.deepEqual(m, {commit: process.argv[1], protocol_version: 1,
        server_schema: 12, daemon_chat_schema: 5})' "$1"
    sha256sum --strict --check SHA256SUMS
    find bin web manifest.json -type f | LC_ALL=C sort | diff - <(cut -c67- SHA256SUMS)
  )
  echo 'PASS install_clean_prefix'
}

package_matches_install() {
  local output="$root/离线 包"
  python3 deploy/package.py --prefix "$prefix" --output "$output"
  (
    cd "$output"
    sha256sum --strict --check clowder-linux-x86_64.tar.gz.sha256
    mkdir unpacked
    tar -xzf clowder-linux-x86_64.tar.gz -C unpacked
    diff -qr --no-dereference "$prefix" unpacked
    for resource in manifest.webmanifest clowder-192.png clowder-512.png; do
      test -s "unpacked/web/$resource"
    done
    for app in unpacked/bin/*; do test -x "$app"; done
    node -e '
      const assert = require("node:assert/strict")
      const info = require("./versions.json")
      const manifest = require("./unpacked/manifest.json")
      assert.deepEqual(info.manifest, manifest)
      assert.deepEqual(info.components, {
        "clowder-server": "0.1.0", "clowder-daemon": "0.1.0",
        "clowder-cli": "0.1.0", web: manifest.commit
      })
      assert.equal(info.target, "linux-x86_64")
      assert.match(info.glibc, /^2[.]\d+$/)
      assert.ok(info.libraries.includes("libc.so.6"))'
  )
  echo 'PASS package_matches_install'
  offline_install "$output/clowder-linux-x86_64.tar.gz"
}

offline_install() {
  local archive=$1 target="$root/本地 安装" tools="$root/tools" digest inode tool
  digest=$(sha256sum <"$archive")
  mkdir "$tools"
  for tool in bash dirname realpath flock find python3; do
    ln -s "$(command -v "$tool")" "$tools/$tool"
  done
  printf '{}\n' >"$root/instances.json"
  local -a install=(deploy/install.sh --prefix "$target" --package "$archive" --sha256 "${digest%% *}")
  PATH="$tools" "${install[@]}"
  inode=$(stat -c %i "$target")
  PATH="$tools" "${install[@]}"
  test "$(stat -c %i "$target")" = "$inode"
  diff -qr --no-dereference "$prefix" "$target"
  printf '{}\n' | cmp - "$root/instances.json"
  echo 'PASS offline_install'
  reject_install "$target" SHA-256 --package "$archive" --sha256 "$(printf '%064d' 0)"
  reject_offline_package "$target" arch 架构
  reject_offline_package "$target" link 类型
  reject_offline_package "$target" duplicate 名称
  reject_offline_package "$target" extra 额外产物
  reject_offline_package "$target" missing-worker 缺失
  reject_offline_package "$target" extra-worker 额外产物
  reject_offline_package "$target" missing-icon 缺失
  reject_offline_package "$target" checksum 安装摘要不匹配
  head -c -8 "$archive" >"$root/truncated"
  local truncated
  truncated=$(sha256sum <"$root/truncated")
  reject_install "$target" 安装失败 --package "$root/truncated" --sha256 "${truncated%% *}"
  diff -qr --no-dereference "$prefix" "$target"
  test -z "$(find "$root" -name '.clowder.*' -print -quit)"
  echo 'PASS offline_rejects_bad_package'

  chmod 755 "$target/bin/clowder-cli"
  reject_install "$target" 安装目录冲突 --package "$archive" --sha256 "${digest%% *}"
  test "$(stat -c %a "$target/bin/clowder-cli")" = 755
  chmod 700 "$target/bin/clowder-cli"
  (
    cd "$target"
    sed -i 's/"commit": "[a-f0-9]*"/"commit": "0000000000000000000000000000000000000000"/' manifest.json
    find bin web manifest.json -type f | LC_ALL=C sort | xargs sha256sum >SHA256SUMS
  )
  cp -a "$target" "$root/before"
  reject_install "$target" 安装目录冲突 --package "$archive" --sha256 "${digest%% *}"
  diff -qr --no-dereference "$root/before" "$target"
  echo 'PASS offline_preserves_other_version'
}

reject_offline_package() {
  local invalid="$root/invalid.tar.gz" digest
  python3 - "$prefix" "$invalid" "$2" <<'PYTHON'
import io
from pathlib import Path
import sys
import tarfile

root, output, case = sys.argv[1:]
with tarfile.open(output, "w:gz", format=tarfile.USTAR_FORMAT, compresslevel=1) as tar:
    if case == "link":
        entry = tarfile.TarInfo("web/index.html")
        entry.type = tarfile.SYMTYPE
        entry.linkname = "../instances.json"
        tar.addfile(entry)
        sys.exit()
    if case in ("extra", "extra-worker"):
        folder = "assets" if case == "extra" else "reminders"
        entry = tarfile.TarInfo(f"web/{folder}/other.js")
        entry.mode, entry.size = 0o600, 1
        tar.addfile(entry, io.BytesIO(b"0"))
    for path in Path(root).rglob("*"):
        if path.is_file():
            entry = tarfile.TarInfo(str(path.relative_to(root)))
            if case == "missing-worker" and entry.name == "web/reminders/worker.js":
                continue
            if case == "missing-icon" and entry.name == "web/clowder-512.png":
                continue
            entry.mode = 0o700 if entry.name.startswith("bin/") else 0o600
            data = path.read_bytes()
            if case == "arch" and entry.name == "bin/clowder-cli":
                data = data[:18] + b"\xb7\0" + data[20:]  # EM_AARCH64
            if case == "checksum" and entry.name == "manifest.json":
                data += b"\n"
            entry.size = len(data)
            tar.addfile(entry, io.BytesIO(data))
            if case == "duplicate":
                tar.addfile(entry, io.BytesIO(data))
                break
PYTHON
  digest=$(sha256sum <"$invalid")
  reject_install "$1" "$3" --package "$invalid" --sha256 "${digest%% *}"
}

reject_package() {
  local code=0
  python3 deploy/package.py --prefix "$1" --output "$2" >"$root/output" 2>&1 || code=$?
  if [[ $code != 1 ]] || ! grep -Fq "$3" "$root/output"; then
    cat "$root/output" >&2
    exit 1
  fi
  test ! -e "$2"
  test -z "$(find "$root" -name '.clowder-*' -print -quit)"
}

package_rejects_invalid_install() {
  local out="$root/package"
  reject_package "$samples/mixed" "$out" 安装摘要不匹配
  reject_package "$prefix" "$prefix/output" 目录重叠
  # Linux treats / and // as the same root, even for a nested output parent.
  reject_package "$prefix" "/$(realpath -- "$prefix")/web/output" 目录重叠
  diff -qr --no-dereference "$installed" "$prefix"
  touch "$prefix/identity.json"
  reject_package "$prefix" "$out" 额外产物
  rm "$prefix/identity.json"
  rm "$prefix/bin/clowder-cli"
  reject_package "$prefix" "$out" 缺失
  echo 'PASS package_rejects_invalid_install'
}

package_rejects_unlisted_web_state() {
  # Even a regenerated inventory must not turn private files into Web assets.
  touch "$prefix/web/assets/.env"
  deploy/test-artifacts.sh "$prefix/bin" "$prefix/web" "$root/rehashed"
  reject_package "$root/rehashed/good" "$root/package" "Web 资源"
  rm "$prefix/web/assets/.env"
  cp "$prefix/web/clowder-192.png" "$prefix/web/extra.png"
  deploy/test-artifacts.sh "$prefix/bin" "$prefix/web" "$root/extra"
  reject_package "$root/extra/good" "$root/package" "Web 资源"
  echo 'PASS package_rejects_unlisted_web_state'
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
run_case package_matches_install
run_case package_rejects_invalid_install
run_case package_rejects_unlisted_web_state
run_case install_conflict_keeps_state
run_case failed_build_leaves_no_partial_install
run_case mixed_artifact_checksum_rejected
run_case unsafe_targets_rejected
run_case unsafe_web_asset_rejected
