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
# #3043 — a worker-only host (#3036) has no target/release: the sweep runs
# the pinned auto-ship build there. The host-role fallback mirrors the
# shared reader's contract until scripts/lib/autopr-host-role.sh is on main.
if [ -f scripts/lib/autopr-host-role.sh ]; then
  # shellcheck source=/dev/null
  . scripts/lib/autopr-host-role.sh
fi
if ! declare -F autopr_host_role >/dev/null; then
  autopr_host_role() {
    local file="${XDG_CONFIG_HOME:-$HOME/.config}/augmentagent/autopr-host-role" value
    if [ ! -e "$file" ] && [ ! -L "$file" ]; then echo combined; return 0; fi
    { [ ! -L "$file" ] && [ -f "$file" ] && [ -O "$file" ]; } || return 1
    [ "$(wc -c < "$file")" -le 64 ] || return 1
    value=$(cat "$file") || return 1
    value="${value#"${value%%[![:space:]]*}"}"; value="${value%"${value##*[![:space:]]}"}"
    case "$value" in combined|daemon-only|worker-only) echo "$value" ;; *) return 1 ;; esac
  }
fi
if ! role=$(autopr_host_role); then
  echo "stale-pr-sweep.sh: autopr-host-role-invalid; not sweeping" >&2
  exit 1
fi
if [ "$role" = worker-only ]; then
  # shellcheck source=lib/autoship-pin.sh
  . scripts/lib/autoship-pin.sh
  exec "$(autoship_pin_binary)" stale-pr-sweep "$@"
fi
exec ./target/release/augmentagent stale-pr-sweep "$@"
