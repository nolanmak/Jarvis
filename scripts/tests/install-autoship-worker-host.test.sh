#!/usr/bin/env bash
# #3043 — the worker-only host's timer installer
# (scripts/install-autoship-worker-host.sh), with systemctl stubbed and a
# temporary XDG_CONFIG_HOME. Asserts:
#   - it refuses (exit 2) unless the host role is worker-only;
#   - it writes exactly the five managed service/timer pairs, each running
#     the pinned binary or a script that execs it, from the deploy checkout;
#   - the Discord relay timer stays disabled without --enable-discord-relay;
#   - it never overwrites an unmanaged unit;
#   - reruns are idempotent and --uninstall removes only managed units;
#   - stale-pr-sweep.sh execs the pinned binary on worker-only.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n     %s\n' "$1" "${2:-}"; }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1" "expected '$3', got '$2'"; fi; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
FIX="$TMP/repo"; BIN="$TMP/bin"; CALLS="$TMP/calls"; CONFIG="$TMP/config"
UNITS="$CONFIG/systemd/user"; PINNED="$TMP/pinned/bin/augmentagent"
mkdir -p "$FIX/scripts/lib" "$BIN" "$CONFIG/augmentagent" "$TMP/pinned/bin"
for name in install-autoship-worker-host.sh stale-pr-sweep.sh lib/autoship-pin.sh lib/autopr-host-role.sh; do
  [ -f "$REPO_ROOT/scripts/$name" ] && cp "$REPO_ROOT/scripts/$name" "$FIX/scripts/$name"
done
printf '#!/bin/sh\necho "systemctl $*" >> "%s"\n' "$CALLS" > "$BIN/systemctl"
printf '#!/bin/sh\necho "pinned $*" >> "%s"\n' "$CALLS" > "$PINNED"
chmod +x "$BIN/systemctl" "$PINNED"

install_host() {
  : > "$CALLS"
  env -u AUGMENTAGENT_AUTOSHIP_PIN PATH="$BIN:$PATH" HOME="$TMP/home" XDG_CONFIG_HOME="$CONFIG" \
    XDG_STATE_HOME="$TMP/state" AUGMENTAGENT_AUTOSHIP_PIN_ROOT="$TMP/pinned" \
    bash "$FIX/scripts/install-autoship-worker-host.sh" "$@" > "$TMP/out" 2>&1
}
role() { printf '%s\n' "$1" > "$CONFIG/augmentagent/autopr-host-role"; }
listing() { (cd "$UNITS" 2>/dev/null && ls -A | sort | tr '\n' ' '); }
exec_lines() { grep '^ExecStart=' "$UNITS/$1" | tr '\n' '|'; }
JOBS="autopr-health disk-prune discord-relay stale-prs worker-update"
EXPECTED=$(for job in $JOBS; do printf 'augmentagent-%s.service\naugmentagent-%s.timer\n' "$job" "$job"; done | sort | tr '\n' ' ')

echo "refuses off worker-only (#3043):"
install_host; check "absent role (combined): exit 2" "$?" 2
for r in combined daemon-only bogus; do
  role "$r"; install_host; check "$r: exit 2" "$?" 2
done
check "refusal writes no unit" "$(listing)" ""
check "refusal calls no systemctl" "$(wc -l < "$CALLS" | tr -d ' ')" 0

echo "worker-only install:"
role worker-only
install_host; check "install: exit 0" "$?" 0
check "exactly the five managed service/timer pairs" "$(listing)" "$EXPECTED"
all_managed=1
for unit in $EXPECTED; do
  [ "$(head -n 1 "$UNITS/$unit")" = "# Managed by install-autoship-worker-host.sh" ] || all_managed=0
done
check "every unit carries the managed marker" "$all_managed" 1
for job in $JOBS; do
  check "$job runs from the deploy checkout" "$(grep '^WorkingDirectory=' "$UNITS/augmentagent-$job.service")" "WorkingDirectory=$FIX"
done
check "worker-update ExecStart" "$(exec_lines augmentagent-worker-update.service)" "ExecStart=\"$FIX/scripts/update-autoship-worker.sh\"|"
check "autopr-health ExecStart is pinned" "$(exec_lines augmentagent-autopr-health.service)" "ExecStart=\"$PINNED\" autopr-health --notify|"
check "disk-prune ExecStart is pinned" "$(exec_lines augmentagent-disk-prune.service)" "ExecStart=\"$PINNED\" disk prune|ExecStart=\"$PINNED\" log-rotate|"
check "stale-prs ExecStart" "$(exec_lines augmentagent-stale-prs.service)" "ExecStart=\"$FIX/scripts/stale-pr-sweep.sh\"|"
check "discord-relay ExecStart is pinned" "$(exec_lines augmentagent-discord-relay.service)" "ExecStart=\"$PINNED\" autopr discord-relay --once|"
check "no unit runs target/release" "$(grep -l 'target/release' "$UNITS"/* 2>/dev/null | wc -l | tr -d ' ')" 0
check "worker-update every 5 min" "$(grep -c '^OnUnitActiveSec=5min' "$UNITS/augmentagent-worker-update.timer")" 1
check "stale-prs every 2 min" "$(grep -c '^OnCalendar=\*:0/2' "$UNITS/augmentagent-stale-prs.timer")" 1
check "disk-prune daily" "$(grep -c '^OnCalendar=daily' "$UNITS/augmentagent-disk-prune.timer")" 1
check "discord-relay every 30 s" "$(grep -c '^OnUnitActiveSec=30s' "$UNITS/augmentagent-discord-relay.timer")" 1
for job in worker-update autopr-health disk-prune stale-prs; do
  check "$job timer enabled" "$(grep -c "enable --now augmentagent-$job.timer" "$CALLS")" 1
done
check "relay timer not enabled without the flag" "$(grep -c 'systemctl --user enable.*discord-relay' "$CALLS")" 0
check "never touches augmentagent.service" "$(grep -c 'augmentagent\.service' "$CALLS")" 0

echo "idempotent rerun:"
before=$(cd "$UNITS" && cksum ./* | sort)
touch -t 200001010000 "$UNITS"/*
install_host; check "rerun: exit 0" "$?" 0
check "rerun: same bytes" "$(cd "$UNITS" && cksum ./* | sort)" "$before"
check "rerun: no unit rewritten" "$(find "$UNITS" -type f -newer "$CALLS" | wc -l | tr -d ' ')" 0

echo "--enable-discord-relay:"
install_host --enable-discord-relay; check "relay flag: exit 0" "$?" 0
check "relay timer enabled with the flag" "$(grep -c 'enable --now augmentagent-discord-relay.timer' "$CALLS")" 1

echo "unmanaged units are preserved:"
printf '[Unit]\nDescription=owner unit\n' > "$UNITS/augmentagent-stale-prs.service"
owner=$(cksum < "$UNITS/augmentagent-stale-prs.service")
install_host; status=$?
if [ "$status" -ne 0 ]; then ok "unmanaged unit: refused"; else bad "unmanaged unit: refused" "exit 0"; fi
grep -q 'preserving unmanaged' "$TMP/out" && ok "unmanaged unit: named" || bad "unmanaged unit: named" "$(cat "$TMP/out")"
check "unmanaged unit: untouched" "$(cksum < "$UNITS/augmentagent-stale-prs.service")" "$owner"
check "unmanaged unit: no enable" "$(grep -c 'enable' "$CALLS")" 0

echo "--uninstall:"
install_host --uninstall; check "uninstall: exit 0" "$?" 0
check "uninstall: only the unmanaged unit remains" "$(listing)" "augmentagent-stale-prs.service "
check "uninstall: managed timers disabled" "$(grep -c 'disable --now augmentagent-.*\.timer' "$CALLS")" 5
rm -f "$UNITS/augmentagent-stale-prs.service"

echo "stale-pr-sweep.sh on worker-only:"
: > "$CALLS"
env PATH="$BIN:$PATH" HOME="$TMP/home" XDG_CONFIG_HOME="$CONFIG" AUGMENTAGENT_AUTOSHIP_PIN_ROOT="$TMP/pinned" \
  bash "$FIX/scripts/stale-pr-sweep.sh" --pr 7 > "$TMP/out" 2>&1
check "sweep execs the pinned binary" "$(cat "$CALLS")" "pinned stale-pr-sweep --pr 7"

echo
echo "install-autoship-worker-host: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
