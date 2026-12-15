#!/usr/bin/env bash
set -euo pipefail

# Install missing template binaries into ~/.local/bin (no sudo needed).
# CodeGraph is installed under ~/.codegraph with a symlink in ~/.local/bin.
# Pinned versions; checksums verified from each project's release checksum file.
# Usage: ./scripts/bootstrap.sh   (or: just bootstrap)

BIN_DIR="${BIN_DIR:-$HOME/.local/bin}"
mkdir -p "$BIN_DIR"

os="$(uname -s)"
arch="$(uname -m)"

case "$os/$arch" in
  Linux/x86_64)
    just_asset="just-1.59.0-x86_64-unknown-linux-musl.tar.gz"
    lefthook_asset="lefthook_2.3.3_Linux_x86_64.gz"
    gitleaks_asset="gitleaks_8.30.1_linux_x64.tar.gz"
    gh_asset="gh_2.107.0_linux_amd64.tar.gz"
    codegraph_asset="codegraph-linux-x64.tar.gz"
    ;;
  Linux/aarch64 | Linux/arm64)
    just_asset="just-1.59.0-aarch64-unknown-linux-musl.tar.gz"
    lefthook_asset="lefthook_2.3.3_Linux_aarch64.gz"
    gitleaks_asset="gitleaks_8.30.1_linux_arm64.tar.gz"
    gh_asset="gh_2.107.0_linux_arm64.tar.gz"
    codegraph_asset="codegraph-linux-arm64.tar.gz"
    ;;
  Darwin/x86_64)
    just_asset="just-1.59.0-x86_64-apple-darwin.tar.gz"
    lefthook_asset="lefthook_2.3.3_MacOS_x86_64.gz"
    gitleaks_asset="gitleaks_8.30.1_darwin_x64.tar.gz"
    gh_asset="gh_2.107.0_macOS_amd64.zip"
    codegraph_asset="codegraph-darwin-x64.tar.gz"
    ;;
  Darwin/arm64)
    just_asset="just-1.59.0-aarch64-apple-darwin.tar.gz"
    lefthook_asset="lefthook_2.3.3_MacOS_arm64.gz"
    gitleaks_asset="gitleaks_8.30.1_darwin_arm64.tar.gz"
    gh_asset="gh_2.107.0_macOS_arm64.zip"
    codegraph_asset="codegraph-darwin-arm64.tar.gz"
    ;;
  *)
    echo "unsupported platform: $os/$arch; install just, lefthook, gitleaks, gh, codegraph manually" >&2
    exit 1
    ;;
esac

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

fetch() { curl -fsSL "$1" -o "$2"; }

verify_sha() {
  local file="$1" sums="$2" asset="$3" expected actual
  expected="$(grep -E "(^|[[:space:]])[*]?${asset}$" "$sums" | head -n1 | awk '{print $1}')"
  if [ -z "$expected" ]; then
    echo "no checksum entry for $asset" >&2
    return 1
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$file" | awk '{print $1}')"
  fi
  if [ "$expected" != "$actual" ]; then
    echo "checksum mismatch for $asset" >&2
    return 1
  fi
}

have() { command -v "$1" >/dev/null 2>&1 || [ -x "$BIN_DIR/$1" ]; }

installed=()
skipped=()

if ! have curl; then
  echo "curl is required for bootstrap" >&2
  exit 1
fi

if have just; then
  skipped+=(just)
else
  echo "==> installing just 1.59.0"
  fetch "https://github.com/casey/just/releases/download/1.59.0/$just_asset" "$tmp/$just_asset"
  fetch "https://github.com/casey/just/releases/download/1.59.0/SHA256SUMS" "$tmp/just-sums"
  verify_sha "$tmp/$just_asset" "$tmp/just-sums" "$just_asset"
  mkdir -p "$tmp/just"
  tar -xzf "$tmp/$just_asset" -C "$tmp/just"
  install -m 0755 "$tmp/just/just" "$BIN_DIR/just"
  installed+=(just)
fi

if have lefthook || [ -x node_modules/.bin/lefthook ]; then
  skipped+=(lefthook)
else
  echo "==> installing lefthook 2.3.3"
  fetch "https://github.com/evilmartians/lefthook/releases/download/v2.3.3/$lefthook_asset" "$tmp/$lefthook_asset"
  fetch "https://github.com/evilmartians/lefthook/releases/download/v2.3.3/lefthook_checksums.txt" "$tmp/lefthook-sums"
  verify_sha "$tmp/$lefthook_asset" "$tmp/lefthook-sums" "$lefthook_asset"
  gzip -dc "$tmp/$lefthook_asset" > "$tmp/lefthook"
  install -m 0755 "$tmp/lefthook" "$BIN_DIR/lefthook"
  installed+=(lefthook)
fi

if have gitleaks; then
  skipped+=(gitleaks)
else
  echo "==> installing gitleaks 8.30.1"
  fetch "https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/$gitleaks_asset" "$tmp/$gitleaks_asset"
  fetch "https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_checksums.txt" "$tmp/gitleaks-sums"
  verify_sha "$tmp/$gitleaks_asset" "$tmp/gitleaks-sums" "$gitleaks_asset"
  mkdir -p "$tmp/gitleaks"
  tar -xzf "$tmp/$gitleaks_asset" -C "$tmp/gitleaks"
  install -m 0755 "$tmp/gitleaks/gitleaks" "$BIN_DIR/gitleaks"
  installed+=(gitleaks)
fi

if have gh; then
  skipped+=(gh)
else
  echo "==> installing gh 2.107.0"
  fetch "https://github.com/cli/cli/releases/download/v2.107.0/$gh_asset" "$tmp/$gh_asset"
  fetch "https://github.com/cli/cli/releases/download/v2.107.0/gh_2.107.0_checksums.txt" "$tmp/gh-sums"
  verify_sha "$tmp/$gh_asset" "$tmp/gh-sums" "$gh_asset"
  mkdir -p "$tmp/gh"
  case "$gh_asset" in
    *.zip) unzip -q "$tmp/$gh_asset" -d "$tmp/gh" ;;
    *) tar -xzf "$tmp/$gh_asset" -C "$tmp/gh" ;;
  esac
  gh_bin="$(find "$tmp/gh" -type f -path '*/bin/gh' | head -n1)"
  install -m 0755 "$gh_bin" "$BIN_DIR/gh"
  installed+=(gh)
fi

if have codegraph; then
  skipped+=(codegraph)
else
  cg_version="${CODEGRAPH_VERSION:-v1.6.7}"
  case "$cg_version" in v*) ;; *) cg_version="v$cg_version" ;; esac
  cg_home="${CODEGRAPH_INSTALL_DIR:-$HOME/.codegraph}"
  echo "==> installing codegraph $cg_version"
  fetch "https://github.com/colbymchenry/codegraph/releases/download/$cg_version/$codegraph_asset" "$tmp/$codegraph_asset"
  fetch "https://github.com/colbymchenry/codegraph/releases/download/$cg_version/SHA256SUMS" "$tmp/codegraph-sums"
  verify_sha "$tmp/$codegraph_asset" "$tmp/codegraph-sums" "$codegraph_asset"
  cg_dest="$cg_home/versions/$cg_version"
  rm -rf "$cg_dest"
  mkdir -p "$cg_dest"
  tar -xzf "$tmp/$codegraph_asset" -C "$cg_dest" --strip-components=1
  ln -sfn "$cg_dest" "$cg_home/current"
  ln -sf "$cg_dest/bin/codegraph" "$BIN_DIR/codegraph"
  installed+=(codegraph)
fi

echo
if [ "${#installed[@]}" -gt 0 ]; then
  echo "installed: ${installed[*]} -> $BIN_DIR"
else
  echo "all tools already present"
fi
[ "${#skipped[@]}" -gt 0 ] && echo "already present: ${skipped[*]}"

case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) echo "note: $BIN_DIR is not in PATH; add: export PATH=\"$BIN_DIR:\$PATH\"" ;;
esac

echo "next: just init <project> \"<author>\" && just setup && just doctor"
