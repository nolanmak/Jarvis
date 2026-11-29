#!/usr/bin/env bash
# Deploy the latest Jarvis main to the Legion and the Mac mini right now,
# instead of waiting for their 5-minute timers. Runs from any of the owner's
# machines (laptop, Legion, mini); remote hosts are reached over the tailnet
# SSH aliases `legion` and `mini`.
#
#   scripts/deploy-now.sh            # both hosts
#   scripts/deploy-now.sh mini       # just one
#   scripts/deploy-now.sh legion
#
# Legion: starts augmentagent-update.service (the one-shot behind
#   augmentagent-update.timer), waits for it to finish, and prints the new
#   update.log lines (update available OLD -> NEW, rebuild deferred, up to
#   date, failures).
#   A Rust rebuild can take a while; DEPLOY_NOW_LEGION_TIMEOUT caps the wait
#   (default 1800s), after which the service keeps running on its own.
# Mini: kickstarts com.shipsystems.jarvis-mini-update (scripts/mini-update.sh)
#   and prints its new log lines (checkout=... old=... new=...). Plain
#   kickstart, not -k: a pass already running is left to finish rather than
#   killed mid-merge. On the mini itself, `scripts/mini-update.sh --now` does
#   the same synchronously.
#
# Exit status is non-zero if a host could not be triggered or reported a
# failure.
set -uo pipefail

LEGION_TIMEOUT="${DEPLOY_NOW_LEGION_TIMEOUT:-1800}"
MINI_TIMEOUT="${DEPLOY_NOW_MINI_TIMEOUT:-180}"

# Run a bash snippet on HOST: locally when this machine is that host,
# otherwise over ssh. The probe decides "this machine is HOST".
on_host() {
  local host="$1" probe="$2" snippet="$3"
  if bash -c "$probe" >/dev/null 2>&1; then
    bash -s <<< "$snippet"
  else
    ssh -o BatchMode=yes -o ConnectTimeout=10 "$host" bash -s <<< "$snippet"
  fi
}

legion_snippet=$(cat <<EOF
set -uo pipefail
log="\${XDG_STATE_HOME:-\$HOME/.local/state}/augmentagent/update.log"
start=\$(wc -l < "\$log" 2>/dev/null || echo 0)
systemctl --user start --no-block augmentagent-update.service || exit 1
deadline=\$((SECONDS + $LEGION_TIMEOUT))
sleep 2
while [ "\$(systemctl --user is-active augmentagent-update.service)" = activating ]; do
  if [ \$SECONDS -ge \$deadline ]; then
    echo "still running after ${LEGION_TIMEOUT}s; it continues in the background"; break
  fi
  sleep 5
done
tail -n +\$((start + 1)) "\$log" | grep '\[update\]' |
  grep -E 'update available|update complete|up to date|rebuilding|deferred|pull failed|DIVERGED|DIRTY|PINNED|FAILED|failed|restarted|nothing to do' || true
[ "\$(systemctl --user show -p Result --value augmentagent-update.service)" = success ]
EOF
)

mini_snippet=$(cat <<EOF
set -uo pipefail
label=com.shipsystems.jarvis-mini-update
log="\$HOME/Library/Logs/jarvis-mini-update.log"
start=\$(wc -l < "\$log" 2>/dev/null || echo 0)
launchctl kickstart "gui/\$(id -u)/\$label" || exit 1
deadline=\$((SECONDS + $MINI_TIMEOUT))
sleep 2
while launchctl print "gui/\$(id -u)/\$label" 2>/dev/null | grep -q 'state = running'; do
  [ \$SECONDS -ge \$deadline ] && { echo "still running after ${MINI_TIMEOUT}s"; break; }
  sleep 1
done
new=\$(tail -n +\$((start + 1)) "\$log" 2>/dev/null)
[ -n "\$new" ] && printf '%s\n' "\$new" || echo "no new log lines (a pass may already have been running)"
! printf '%s\n' "\$new" | grep -q 'result=fail'
EOF
)

hosts=("$@")
[ ${#hosts[@]} -gt 0 ] || hosts=(legion mini)
status=0
for host in "${hosts[@]}"; do
  echo "== $host"
  case "$host" in
    legion)
      on_host legion 'systemctl --user cat augmentagent-update.service' "$legion_snippet" || status=1 ;;
    mini)
      # shellcheck disable=SC2016  # the probe expands on the target host
      on_host mini 'launchctl print "gui/$(id -u)/com.shipsystems.jarvis-mini-update"' "$mini_snippet" || status=1 ;;
    *) echo "unknown host: $host (legion|mini)" >&2; status=2 ;;
  esac
done
exit "$status"
