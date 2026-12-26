#!/usr/bin/env bash
# Sourced by check.sh at the workspace root.
use_cargo_cache() {
  [[ "$1" != fmt && "$1" != dev && -z "${CI:-}" &&
     -z "${CARGO_TARGET_DIR+x}${CARGO_BUILD_TARGET_DIR+x}${CARGO_BUILD_BUILD_DIR+x}" &&
     "${CLOWDER_CARGO_CACHE:-0}" != 0 ]]
}

prepare_cargo_cache() {
  local root common key slot owner branch dir entry tmp mode
  case "$CLOWDER_CARGO_CACHE" in
    1) root="${XDG_CACHE_HOME:-$HOME/.cache}" ;;
    *) root="$CLOWDER_CARGO_CACHE" ;;
  esac
  if [[ "$root" != /* ]]; then
    echo "CLOWDER_CARGO_CACHE requires 0, 1 or an absolute cache root" >&2
    return 2
  fi

  root="$(realpath -m -- "$root")"
  common="$(git rev-parse --path-format=absolute --git-common-dir)"
  key="$(printf '%s' "$common" | git hash-object --stdin)"
  slot="$root/clowder-cargo-v1/$key"
  # Never create managed outputs in a checkout or the shared Git directory.
  git worktree list --porcelain -z | while IFS= read -r -d '' entry; do
    if [[ "$entry" == "worktree "* && "$slot/" == "${entry#worktree }/"* ]]; then
      echo "Cargo cache must be outside Git worktrees" >&2
      exit 2
    fi
  done
  if [[ "$slot/" == "$common/"* || "$root" == *'{'* ]]; then
    echo "Invalid Cargo cache path: $root" >&2
    return 2
  fi
  for dir in "$root" "$root/clowder-cargo-v1" "$slot"; do
    (umask 077; mkdir -p -- "$dir")
    mode="$(stat -c %a -- "$dir")"
    if [[ -L "$dir" || ! -O "$dir" ]] || (( (8#$mode & 022) != 0 )); then
      echo "Cargo cache needs a private directory: $dir" >&2
      return 2
    fi
  done

  # Cargo releases its own build lock before integration tests finish using binaries.
  # Keep this directory locked until the last Rust check finishes.
  exec 9< "$slot"
  echo "==> Locking Cargo cache: $slot"
  flock -x 9
  if [[ -L "$slot/target" || -L "$slot/owner" ]]; then
    echo "Refusing symlinks in Cargo cache: $slot" >&2
    return 2
  fi
  export CARGO_TARGET_DIR="$slot/target"
  export CARGO_BUILD_BUILD_DIR="$CARGO_TARGET_DIR"

  branch="$(git symbolic-ref -q HEAD || git rev-parse HEAD)"
  owner="$(pwd -P)"$'\n'"$branch"
  # Cargo can otherwise consider older files at the same relative paths fresh.
  if [ ! -f "$slot/owner" ] || [ "$(< "$slot/owner")" != "$owner" ]; then
    cargo clean --workspace 9<&-
    tmp="$(mktemp "$slot/owner.XXXXXX")"
    printf '%s\n' "$owner" > "$tmp"
    mv -fT -- "$tmp" "$slot/owner"
  fi
}
