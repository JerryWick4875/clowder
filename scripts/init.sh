#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

name="${1:-}"
author="${2:-}"
if [ -z "$name" ]; then
  echo "usage: scripts/init.sh <project-name> [author]" >&2
  exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo "python3 is required for init.sh" >&2
  exit 1
fi

python3 - "$name" "$author" <<'PY'
import pathlib
import sys

name, author = sys.argv[1], sys.argv[2]
root = pathlib.Path(".")
changed = []


def replace(path: str, old: str, new: str) -> None:
    p = root / path
    if not p.exists():
        return
    text = p.read_text()
    if old in text:
        p.write_text(text.replace(old, new))
        changed.append(path)


for path in ("AGENTS.md", "docs/brief.md"):
    replace(path, "<Project>", name)

if author:
    replace("LICENSE", "<your name>", author)

(root / "README.md").write_text(f"# {name}\n")
changed.append("README.md (title only)")

print("updated:" if changed else "nothing to update")
for item in changed:
    print(" -", item)
PY

echo
echo "next: just setup && just check && just doctor"
