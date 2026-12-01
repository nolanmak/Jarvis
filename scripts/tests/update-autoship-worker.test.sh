#!/usr/bin/env bash
# #3042 — the worker-only host's updater (scripts/update-autoship-worker.sh).
#
# Drives the real script in a throwaway repo fixture with git, systemctl and
# cargo stubbed and the pin, restart and build libraries faked, and asserts:
#   - it refuses (exit 2) unless the host role is worker-only;
#   - it refuses a dirty deploy checkout before fetching anything;
#   - it fast-forwards, reconciles the pin, runs ensure, recovers a
#     start-limited worker (#3043) and trims the gate cache, in that order;
#   - it never builds target/release and never touches augmentagent.service.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n     %s\n' "$1" "${2:-}"; }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1" "expected '$3', got '$2'"; fi; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
FIX="$TMP/repo"; BIN="$TMP/bin"; CALLS="$TMP/calls"
mkdir -p "$FIX/scripts/lib" "$BIN" "$TMP/config/augmentagent" "$TMP/state"
cp "$REPO_ROOT/scripts/update-autoship-worker.sh" "$FIX/scripts/" 2>/dev/null || true
if [ -f "$REPO_ROOT/scripts/lib/autopr-host-role.sh" ]; then
  cp "$REPO_ROOT/scripts/lib/autopr-host-role.sh" "$FIX/scripts/lib/"
fi
HEAD_SHA=$(printf 'c%.0s' {1..40})

# Fakes record every step in one ordered log.
cat > "$BIN/git" <<EOF
#!/bin/sh
echo "git \$*" >> "$CALLS"
case "\$*" in
  *status*) [ -f "$TMP/dirty" ] && echo ' M src/lib.rs'; exit 0 ;;
  *rev-parse*) echo "$HEAD_SHA"; exit 0 ;;
esac
exit 0
EOF
printf '#!/bin/sh\necho "systemctl $*" >> "%s"\n' "$CALLS" > "$BIN/systemctl"
printf '#!/bin/sh\necho "cargo $*" >> "%s"\n' "$CALLS" > "$BIN/cargo"
chmod +x "$BIN"/*
cat > "$FIX/scripts/lib/autoship-pin.sh" <<EOF
AUTOSHIP_PIN_CHANGED=0
autoship_pin_binary() { echo "$TMP/pinned/bin/augmentagent"; }
reconcile_autoship_pin() { echo "reconcile \$1 \$2" >> "$CALLS"; }
autoship_pin_after_provision() { echo "after-provision" >> "$CALLS"; }
EOF
cat > "$FIX/scripts/lib/service-restart.sh" <<EOF
trim_gate_cache_if_idle() { echo "trim \${AUGMENTAGENT_GATE_PRUNE_BIN:-}" >> "$CALLS"; return 1; }
restart_unit() { echo "restart \$*" >> "$CALLS"; }
EOF
cat > "$FIX/scripts/lib/update-build.sh" <<EOF
run_update_build() { echo "run_update_build \$*" >> "$CALLS"; }
EOF
printf '#!/bin/sh\necho ensure >> "%s"\n' "$CALLS" > "$FIX/scripts/ensure-autopr-worker.sh"
printf 'import sys\nopen("%s","a").write(" ".join(["recover"]+sys.argv[1:])+"\\n")\nprint("{}")\n' "$CALLS" \
  > "$FIX/scripts/recover-autopr-worker.py"

run() {
  : > "$CALLS"
  env PATH="$BIN:$PATH" HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/config" XDG_STATE_HOME="$TMP/state" \
    bash "$FIX/scripts/update-autoship-worker.sh" > "$TMP/out" 2>&1
}
role() { printf '%s\n' "$1" > "$TMP/config/augmentagent/autopr-host-role"; }

echo "update-autoship-worker refuses off worker-only (#3042):"
rm -f "$TMP/config/augmentagent/autopr-host-role"
run; check "absent role (combined): exit 2" "$?" 2
check "absent role: no git" "$(grep -c '^git' "$CALLS")" 0
for r in combined daemon-only; do
  role "$r"; run; check "$r: exit 2" "$?" 2
  check "$r: no step ran" "$(wc -l < "$CALLS" | tr -d ' ')" 0
done
role bogus; run; check "invalid role: exit 2" "$?" 2
check "invalid role: no step ran" "$(wc -l < "$CALLS" | tr -d ' ')" 0

echo "dirty deploy checkout:"
role worker-only; touch "$TMP/dirty"
run; status=$?
if [ "$status" -ne 0 ]; then ok "dirty checkout: non-zero exit"; else bad "dirty checkout: non-zero exit" "exit 0"; fi
check "dirty checkout: no fetch" "$(grep -c 'fetch' "$CALLS")" 0
check "dirty checkout: no ensure" "$(grep -c '^ensure' "$CALLS")" 0
grep -q 'DIRTY' "$TMP/state/augmentagent/autoship-worker-update.log" 2>/dev/null &&
  ok "dirty checkout: logged" || bad "dirty checkout: logged" "no DIRTY in autoship-worker-update.log"
rm -f "$TMP/dirty"

echo "worker-only tick:"
run; check "clean tick: exit 0" "$?" 0
steps=$(grep -E '^(git fetch|git merge|reconcile|ensure|recover|trim)' "$CALLS" | sed 's/ --quiet//')
expected="git fetch origin main
git merge --ff-only origin/main
reconcile $HEAD_SHA $HEAD_SHA
ensure
recover --repository $FIX --state $TMP/state/augmentagent --worker-binary $TMP/pinned/bin/augmentagent
trim $TMP/pinned/bin/augmentagent"
check "fast-forward, pin reconcile, ensure, recover, trim, in order" "$steps" "$expected"
check "never touches augmentagent.service" "$(grep -c 'augmentagent\.service' "$CALLS")" 0
check "never restarts anything" "$(grep -c -E '^restart|systemctl.*restart' "$CALLS")" 0
check "never runs cargo" "$(grep -c '^cargo' "$CALLS")" 0
check "never builds target/release" "$(grep -c 'target/release' "$CALLS")" 0
[ -s "$TMP/state/augmentagent/autoship-worker-update.log" ] &&
  ok "logs to autoship-worker-update.log" || bad "logs to autoship-worker-update.log" "empty or missing"
[ -e "$TMP/state/augmentagent/autoship-worker-update.lock" ] &&
  ok "holds the update lock file" || bad "holds the update lock file" "missing"

echo "a failed ensure fails the tick but still trims:"
printf '#!/bin/sh\necho ensure >> "%s"\nexit 1\n' "$CALLS" > "$FIX/scripts/ensure-autopr-worker.sh"
run; status=$?
if [ "$status" -ne 0 ]; then ok "failed ensure: non-zero exit"; else bad "failed ensure: non-zero exit" "exit 0"; fi
check "failed ensure: trim still runs" "$(grep -c '^trim' "$CALLS")" 1
printf '#!/bin/sh\necho ensure >> "%s"\n' "$CALLS" > "$FIX/scripts/ensure-autopr-worker.sh"

echo
echo "update-autoship-worker: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
