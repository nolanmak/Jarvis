#!/usr/bin/env bash
# #3043 — install the worker-only host's timers (#3036). Run by the owner on
# the worker host after writing its role file; nothing installs it for them.
#
#   scripts/install-autoship-worker-host.sh [--enable-discord-relay]
#   scripts/install-autoship-worker-host.sh --uninstall
#
# Writes managed systemd --user units (first line "# Managed by
# install-autoship-worker-host.sh") and refuses to overwrite unmanaged ones:
#   augmentagent-worker-update   every 5 min  scripts/update-autoship-worker.sh
#   augmentagent-autopr-health   every 2 h    <pinned> autopr-health --notify
#   augmentagent-disk-prune      daily        <pinned> disk prune, log-rotate
#   augmentagent-stale-prs       every 2 min  scripts/stale-pr-sweep.sh
#   augmentagent-discord-relay   every 30 s   <pinned> autopr discord-relay --once
# These jobs share the workflow DB and lane locks with the worker, so they
# run where it runs, on the pinned build (the host has no target/release).
# The relay timer is enabled only with --enable-discord-relay, so a dry-run
# host never answers the owner's DMs. Rerunning is idempotent; --uninstall
# disables and removes only managed units. Exit 2: not a worker-only host.
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MARKER='# Managed by install-autoship-worker-host.sh'
log() { printf '[install-autoship-worker-host] %s\n' "$*" >&2; }
die() { printf '[install-autoship-worker-host] ERROR: %s\n' "$*" >&2; exit 1; }

relay=0; uninstall=0
for arg in "$@"; do
  case "$arg" in
    --enable-discord-relay) relay=1 ;;
    --uninstall) uninstall=1 ;;
    *) die "unknown argument: $arg (usage: [--enable-discord-relay] | --uninstall)" ;;
  esac
done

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
  log "autopr-host-role-invalid; refusing"; exit 2
fi
if [ "$role" != worker-only ]; then
  log "host role is $role; worker-host timers install only on worker-only hosts"; exit 2
fi

UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/augmentagent"
LOG_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent"
JOBS=(worker-update autopr-health disk-prune stale-prs discord-relay)
units() { local job; for job in "${JOBS[@]}"; do echo "augmentagent-$job.service"; echo "augmentagent-$job.timer"; done; }
managed() { [ -f "$1" ] && [ ! -L "$1" ] && [ "$(head -n 1 "$1")" = "$MARKER" ]; }

if [ "$uninstall" = 1 ]; then
  for job in "${JOBS[@]}"; do
    if managed "$UNIT_DIR/augmentagent-$job.timer"; then
      systemctl --user disable --now "augmentagent-$job.timer" >/dev/null 2>&1 || true
    fi
  done
  while read -r unit; do
    if managed "$UNIT_DIR/$unit"; then rm -f "$UNIT_DIR/$unit"; log "removed $unit"
    elif [ -e "$UNIT_DIR/$unit" ]; then log "left unmanaged $unit"; fi
  done < <(units)
  systemctl --user daemon-reload
  exit 0
fi

# Refuse before writing anything if any destination belongs to someone else.
while read -r unit; do
  if { [ -e "$UNIT_DIR/$unit" ] || [ -L "$UNIT_DIR/$unit" ]; } && ! managed "$UNIT_DIR/$unit"; then
    die "preserving unmanaged unit $UNIT_DIR/$unit; nothing installed"
  fi
done < <(units)
case "$REPO_ROOT$LOG_DIR$CONFIG_DIR" in *[[:space:]\"\\%]*) die "paths with spaces, quotes, backslashes or % are not supported" ;; esac

# shellcheck source=lib/autoship-pin.sh
. "$REPO_ROOT/scripts/lib/autoship-pin.sh"
PINNED="$(autoship_pin_binary)"
case "$PINNED" in *[[:space:]\"\\%]*) die "pinned binary path $PINNED is not supported" ;; esac
[ -x "$PINNED" ] || log "pinned build $PINNED is not installed yet; the update timer installs it"

service() { # NAME DESCRIPTION EXTRA_SERVICE_LINES...
  local name="$1" description="$2"; shift 2
  printf '%s\n' "$MARKER" '[Unit]' "Description=$description" 'After=network-online.target' \
    'Wants=network-online.target' '' '[Service]' 'Type=oneshot' "WorkingDirectory=$REPO_ROOT" \
    "EnvironmentFile=-$REPO_ROOT/.env" "EnvironmentFile=$CONFIG_DIR/autoship-worker.env" \
    'Environment=RUST_LOG=info' "$@" \
    "StandardOutput=append:$LOG_DIR/$name.log" "StandardError=append:$LOG_DIR/$name.log"
}
timer() { # DESCRIPTION TIMER_LINES...
  local description="$1"; shift
  printf '%s\n' "$MARKER" '[Unit]' "Description=$description" '' '[Timer]' "$@" '' '[Install]' 'WantedBy=timers.target'
}
render() { # UNIT
  case "$1" in
    augmentagent-worker-update.service) service worker-update 'Auto-ship worker host updater' \
      "ExecStart=\"$REPO_ROOT/scripts/update-autoship-worker.sh\"" 'TimeoutStartSec=3h' ;;
    augmentagent-worker-update.timer) timer 'Update the auto-ship worker every 5 minutes' \
      'OnBootSec=2min' 'OnUnitActiveSec=5min' ;;
    augmentagent-autopr-health.service) service autopr-health 'Auto-ship worker health check' \
      "ExecStart=\"$PINNED\" autopr-health --notify" '# A finding exits 1; that is a report, not a unit failure.' \
      'SuccessExitStatus=0 1' ;;
    augmentagent-autopr-health.timer) timer 'Check auto-ship health every 2 hours' \
      'OnCalendar=*-*-* 00/2:07:00' 'Persistent=true' 'OnBootSec=10min' 'AccuracySec=1min' ;;
    augmentagent-disk-prune.service) service disk-prune 'Daily auto-ship worker housekeeping' \
      "ExecStart=\"$PINNED\" disk prune" "ExecStart=\"$PINNED\" log-rotate" 'Nice=19' 'IOSchedulingClass=idle' ;;
    augmentagent-disk-prune.timer) timer 'Daily auto-ship worker housekeeping' \
      'OnCalendar=daily' 'Persistent=true' 'AccuracySec=5min' ;;
    augmentagent-stale-prs.service) service stale-prs 'Auto-ship stale PR sweep' \
      "ExecStart=\"$REPO_ROOT/scripts/stale-pr-sweep.sh\"" 'TimeoutStartSec=3h' ;;
    augmentagent-stale-prs.timer) timer 'Wake the stale PR sweep every 2 minutes' \
      'OnCalendar=*:0/2' 'RandomizedDelaySec=15' 'Persistent=true' ;;
    augmentagent-discord-relay.service) service discord-relay 'Auto-ship Discord relay (one pass)' \
      "ExecStart=\"$PINNED\" autopr discord-relay --once" 'TimeoutStartSec=5min' ;;
    augmentagent-discord-relay.timer) timer 'Relay auto-ship Discord commands every 30 seconds' \
      'OnBootSec=30s' 'OnUnitActiveSec=30s' 'AccuracySec=1s' ;;
  esac
}

mkdir -p "$UNIT_DIR" "$LOG_DIR"
while read -r unit; do
  path="$UNIT_DIR/$unit"
  text=$(render "$unit")
  if [ -f "$path" ] && [ "$(cat "$path")" = "$text" ]; then continue; fi
  tmp=$(mktemp "$UNIT_DIR/.worker-host.XXXXXX")
  printf '%s\n' "$text" > "$tmp" && chmod 644 "$tmp" && mv -f "$tmp" "$path" || { rm -f "$tmp"; die "could not write $path"; }
  log "wrote $unit"
done < <(units)

systemctl --user daemon-reload
for job in worker-update autopr-health disk-prune stale-prs; do
  systemctl --user enable --now "augmentagent-$job.timer" >/dev/null
done
if [ "$relay" = 1 ]; then
  systemctl --user enable --now augmentagent-discord-relay.timer >/dev/null
  log "Discord relay enabled: this host answers the owner's !autoship DMs"
else
  systemctl --user disable --now augmentagent-discord-relay.timer >/dev/null 2>&1 || true
  log "Discord relay installed but disabled; rerun with --enable-discord-relay to enable it"
fi
log "installed worker-host timers. Logs: $LOG_DIR. Uninstall: $0 --uninstall"
