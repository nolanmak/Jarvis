#!/usr/bin/env bash
# #3042 — the updater for a host whose role is worker-only (#3036): it runs
# the auto-ship worker and no daemon. Every tick, in order:
#   1. refuse a dirty deploy checkout (owner work is never overwritten);
#   2. fast-forward the checkout to origin/main;
#   3. reconcile the pinned worker build (scripts/lib/autoship-pin.sh), with
#      the checkout's commit as both the bootstrap and the "prebuilt" commit;
#   4. provision the worker unit (ensure-autopr-worker.sh, worker-only mode),
#      then recover a start-limited worker (recover-autopr-worker.py);
#   5. trim the shared gate cache when no lane is building.
# It never builds target/release and never restarts augmentagent.service:
# those belong to the daemon host's updater (check-for-updates.sh).
#
# Logs to <state>/autoship-worker-update.log; one tick at a time under
# <state>/autoship-worker-update.lock. Exit 2: not a worker-only host.
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
export REPO_ROOT
cd "$REPO_ROOT"

# #3037 host role. The fallback mirrors the shared reader's contract until
# scripts/lib/autopr-host-role.sh is on main.
if [ -f "$REPO_ROOT/scripts/lib/autopr-host-role.sh" ]; then
  # shellcheck source=/dev/null
  . "$REPO_ROOT/scripts/lib/autopr-host-role.sh"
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
  echo "update-autoship-worker.sh: autopr-host-role-invalid; refusing" >&2
  exit 2
fi
if [ "$role" != worker-only ]; then
  echo "update-autoship-worker.sh: host role is $role; this updater runs only on worker-only hosts" >&2
  exit 2
fi

STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent"
mkdir -p "$STATE_DIR"
LOG="$STATE_DIR/autoship-worker-update.log"
stamp() { date -u +%Y-%m-%dT%H:%M:%SZ; }
log() { printf '%s [worker-update] %s\n' "$(stamp)" "$*" >> "$LOG"; }

# One tick at a time. macOS has no flock(1); python's flock(2) on the
# inherited descriptor holds the same lock for as long as this shell keeps it.
exec 9>>"$STATE_DIR/autoship-worker-update.lock"
if command -v flock >/dev/null 2>&1; then
  locked() { flock -n 9; }
else
  locked() { python3 -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)' 2>/dev/null; }
fi
if ! locked; then
  log "another worker update is running; skipping this tick"
  exit 0
fi

# 1. Same check as the daemon host's updater, before any helper runs.
if ! source_status=$(git --no-optional-locks -c core.fsmonitor=false status --porcelain=v1 --untracked-files=all); then
  log "DEPLOY CHECKOUT UNVERIFIED — cannot inspect source; worker left unchanged"
  exit 1
fi
if [ -n "$source_status" ]; then
  log "DEPLOY CHECKOUT DIRTY — preserving owner work; no fetch, pin or provisioning"
  exit 1
fi

log "checking for worker updates"
# 2. Fast-forward only: a diverged checkout is an owner problem, not ours.
if ! git fetch origin main --quiet; then
  log "fetch failed; retry next tick"
  exit 1
fi
if ! git merge --ff-only --quiet origin/main; then
  log "DEPLOY CHECKOUT CANNOT FAST-FORWARD to origin/main; worker left unchanged"
  exit 1
fi
HEAD_SHA=$(git rev-parse HEAD)

# Libraries are sourced after the fast-forward so this tick uses main's.
# The pinned build is this host's only augmentagent binary: it admits the pin
# build (run_update_build) and prunes the gate cache.
# shellcheck source=lib/autoship-pin.sh
. "$REPO_ROOT/scripts/lib/autoship-pin.sh"
DAEMON_BINARY="$(autoship_pin_binary)"
export AUGMENTAGENT_GATE_PRUNE_BIN="${AUGMENTAGENT_GATE_PRUNE_BIN:-$DAEMON_BINARY}"
# shellcheck source=lib/service-restart.sh
. "$REPO_ROOT/scripts/lib/service-restart.sh"
# shellcheck source=lib/update-build.sh
. "$REPO_ROOT/scripts/lib/update-build.sh"

status=0
# 3. Bootstrap or move the pin. With no target/release here, a pin install
# builds in the pin root's own target directory.
reconcile_autoship_pin "$HEAD_SHA" "$HEAD_SHA" ||
  log "pinned auto-ship worker unchanged this tick; retrying next tick"
# 4. Re-assert the worker unit; unchanged units are not rewritten.
if ! bash "$REPO_ROOT/scripts/ensure-autopr-worker.sh" >> "$LOG" 2>&1; then
  log "AUTO-SHIP WORKER PROVISIONING FAILED — retrying next tick"
  status=1
fi
# #3043 — start a managed pinned worker that exhausted systemd's restart
# allowance. Without a daemon here, the helper's proof is the managed unit
# and the pinned build; it starts at most once.
if ! python3 "$REPO_ROOT/scripts/recover-autopr-worker.py" --repository "$REPO_ROOT" \
    --state "$STATE_DIR" --worker-binary "$DAEMON_BINARY" >> "$LOG" 2>&1; then
  log "AUTO-SHIP WORKER RECOVERY FAILED or held — retrying next tick"
  status=1
fi
# 5. Housekeeping that must never run under a live build.
trim_gate_cache_if_idle || true
log "worker update tick done at $HEAD_SHA (status $status)"
exit "$status"
