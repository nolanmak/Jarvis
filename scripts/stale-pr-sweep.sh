#!/usr/bin/env bash
# One run of the stale PR sweep (docs/autoship/stale-pr-sweep.md). Started
# every 2 minutes by augmentagent-stale-prs.timer; safe to run by hand, e.g.
#   ./scripts/stale-pr-sweep.sh --dry-run true
#   ./scripts/stale-pr-sweep.sh --pr 123
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
# #3037 — the sweep belongs to the auto-ship worker's host. A daemon-only host
# skips it; an invalid host role refuses.
# shellcheck source=lib/autopr-host-role.sh
. ./scripts/lib/autopr-host-role.sh
if ! role=$(autopr_host_role); then
  echo "autopr-host-role-invalid: $(autopr_host_role_file); stale PR sweep refused" >&2
  exit 1
fi
if [ "$role" = daemon-only ]; then
  echo "auto-ship worker hosted remotely (daemon-only); stale PR sweep skipped"
  exit 0
fi
if [ -f .env ]; then
  set -a
  . ./.env
  set +a
fi
exec ./target/release/augmentagent stale-pr-sweep "$@"
