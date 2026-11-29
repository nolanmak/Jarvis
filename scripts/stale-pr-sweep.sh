#!/usr/bin/env bash
# One run of the stale PR sweep (docs/autoship/stale-pr-sweep.md). Started
# every 10 minutes by augmentagent-stale-prs.timer; safe to run by hand, e.g.
#   ./scripts/stale-pr-sweep.sh --dry-run true
#   ./scripts/stale-pr-sweep.sh --pr 123
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
if [ -f .env ]; then
  set -a
  . ./.env
  set +a
fi
exec ./target/release/augmentagent stale-pr-sweep "$@"
