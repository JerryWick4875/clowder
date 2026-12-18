#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

if ! command -v gh >/dev/null 2>&1; then
  echo "gh CLI not found. Install: https://cli.github.com/" >&2
  exit 1
fi

if ! gh auth status >/dev/null 2>&1; then
  echo "gh is not authenticated. Run: gh auth login" >&2
  exit 1
fi

labels=(
  "type:spec|1D76DB|Spec issue"
  "type:ticket|0E8A16|Ticket issue"
  "type:bug|D73A4A|Bug report"
  "needs-triage|FBCA04|Needs triage"
  "needs-info|D4C5F9|Needs more information"
  "ready-for-agent|2DA44E|Ready for an agent"
  "in-progress|C5DEF5|Claimed and in progress"
  "ready-for-human|1D76DB|Ready for a human"
  "blocked|B60205|Blocked by another issue"
  "difficulty:high|D93F0B|High-difficulty task for strong models or human dispatch"
  "wayfinder:map|5319E7|Wayfinder map"
  "wayfinder:research|7057FF|Wayfinder research ticket"
  "wayfinder:prototype|7057FF|Wayfinder prototype ticket"
  "wayfinder:grilling|7057FF|Wayfinder grilling ticket"
  "wayfinder:task|7057FF|Wayfinder task ticket"
  "wontfix|E6E6E6|Won't fix"
)

for row in "${labels[@]}"; do
  IFS='|' read -r name color desc <<< "$row"
  gh label create "$name" --color "$color" --description "$desc" --force
done

echo "Labels ready."
