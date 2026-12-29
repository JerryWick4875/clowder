#!/usr/bin/env bash
# Shared installer/diagnostic fixtures. Supply the three binaries and built Web.
set -euo pipefail
bins=${1:?binary directory}
web=${2:?Web directory}
samples=${3:?new sample directory}
commit=$(git -C "$(dirname "$0")" rev-parse HEAD)
mkdir "$samples" "$samples/good" "$samples/good/bin"
for app in clowder-server clowder-daemon clowder-cli; do
  cp -- "$bins/$app" "$samples/good/bin/"
done
cp -a -- "$web" "$samples/good/web"
(
  cd "$samples/good"
  cat >manifest.json <<JSON
{
  "commit": "$commit",
  "protocol_version": 1,
  "server_schema": 11,
  "daemon_chat_schema": 5
}
JSON
  find bin web manifest.json -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum >SHA256SUMS
)
cp -a -- "$samples/good" "$samples/mixed"
printf '\n<!-- mixed Web -->\n' >>"$samples/mixed/web/index.html"
