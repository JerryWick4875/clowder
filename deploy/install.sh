#!/usr/bin/env bash
set -euo pipefail
umask 077

fail() { echo "$1" >&2; exit 1; }

if [[ ( $# != 2 && $# != 6 ) || $1 != --prefix || -z $2 || $2 =~ [[:cntrl:]] ||
      ( $# == 6 && ( $3 != --package || -z $4 || $5 != --sha256 || -z $6 ) ) ]]; then
  echo '用法：deploy/install.sh --prefix <目录> [--package <本地包> --sha256 <独立预期摘要>]' >&2
  exit 2
fi
repo=$(cd "$(dirname "$0")/.." && pwd -P)
prefix=$(realpath -ms -- "$2")
parent=$(dirname -- "$prefix")
[[ $prefix != / && $prefix != "$repo/target" && $prefix != "$repo/target/"* ]] ||
  fail '请使用独立的安装目录'
[[ $(realpath -m -- "$2") == "$prefix" && ! -L $prefix ]] ||
  fail '拒绝符号链接安装路径'
[[ ! -e $prefix || -d $prefix ]] || fail '安装路径已被占用'
exec 9<"$parent"
flock -n 9 || fail '此目录已有安装正在进行'
if [[ -d $prefix ]]; then
  special=$(find "$prefix" ! -type d ! -type f -printf 1 -quit)
  [[ -z $special ]] || fail '拒绝包含符号链接或特殊文件的目录'
fi
if [[ $# == 6 ]]; then
  exec python3 -B "$repo/deploy/install_package.py" "$prefix" "$4" "$6"
fi
commit=$(git -C "$repo" rev-parse HEAD)
[[ $commit =~ ^[0-9a-f]{40}$ ]] || fail '无法识别 Git 提交号'

# Isolate npm ci and pin Cargo's cache to this snapshot, even on rollback.
target="$repo/target/install-$commit"
[[ $(realpath -m -- "$target") == "$target" ]] || fail '构建目录不能是符号链接'
scratch=$(mktemp -d -- "$parent/.clowder.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
stage="$scratch/install"
mkdir -p "$scratch/source" "$stage/bin"
git -C "$repo" archive "$commit" | tar -x -C "$scratch/source"
(
  cd "$scratch/source"
  mkdir -p "$target"
  exec 8<"$target"
  flock -n 8 || fail '此提交正在构建'
  cargo build --workspace --bins --locked --release --target-dir "$target"
  for app in clowder-server clowder-daemon clowder-cli; do
    binary="$target/release/$app"
    [[ -f $binary && -s $binary && -x $binary && ! -L $binary ]] || fail '构建产物无效'
    install -m 700 "$binary" "$stage/bin/"
  done
  exec 8<&-
  npm ci --no-fund --no-audit
  npm run build -w @clowder/web
  mv apps/web/dist "$stage/web"
  node "$repo/deploy/manifest.mjs" "$stage" "$commit"
)
(
  cd "$stage"
  [[ -f web/index.html && -s web/index.html ]] || fail 'Web 入口无效'
  find bin web manifest.json -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum > SHA256SUMS
  sha256sum --strict --check --quiet SHA256SUMS
)

[[ ! -L $prefix ]] || fail '拒绝符号链接安装路径'
occupied=
if [[ -d $prefix ]]; then
  occupied=$(find "$prefix" -mindepth 1 -printf 1 -quit)
fi
if [[ -n $occupied ]]; then
  # Never trust or execute files from an existing installation.
  diff --no-dereference -qr -- "$stage" "$prefix" >/dev/null || fail '安装目录冲突，未覆盖'
  for app in "$prefix"/bin/*; do
    test -x "$app" || fail '已有程序不可执行'
  done
  echo "复用现有 Clowder $commit"
else
  node -e 'require("node:fs").renameSync(process.argv[1], process.argv[2])' "$stage" "$prefix"
  echo "已安装 Clowder $commit"
fi
