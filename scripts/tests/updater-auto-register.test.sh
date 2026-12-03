#!/usr/bin/env bash
# auto_register in scripts/check-for-updates.sh runs after every applied
# update. Each schedule is listed once per platform: a systemd unit for Linux
# and a launchd label (com.*) for macOS. #1079 taught the Darwin branch to
# skip systemd names; the Linux branch had no mirror guard, so a com.* label
# was never found by `systemctl --user list-unit-files` and its installer
# re-ran on every deploy. install-dashboard.sh restarts the dashboard, so
# every deploy bounced the dashboard (2026-12-03 00:24 and 00:48 EST).
#
# These extract the real auto_register function and drive it with stubbed
# uname/systemctl/launchctl, asserting which installers run.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n     %s\n' "$1" "${2:-}"; }

FN=$(awk '/^auto_register\(\) \{/{p=1} p{print} p&&/^\}/{exit}' "$REPO_ROOT/scripts/check-for-updates.sh")
[ -n "$FN" ] || { echo "auto_register not found in check-for-updates.sh" >&2; exit 1; }

# run_case OS REGISTERED_UNITS UNIT... → prints the installers that ran.
run_case() {
  local os="$1" registered="$2"; shift 2
  local tmp; tmp=$(mktemp -d)
  mkdir -p "$tmp/bin" "$tmp/repo/scripts"
  printf '#!/usr/bin/env bash\necho %s\n' "$os" > "$tmp/bin/uname"
  # Lists only the units named in $REGISTERED that match the queried name.
  cat > "$tmp/bin/systemctl" <<'STUB'
#!/usr/bin/env bash
name="${*: -1}"
for u in $REGISTERED; do [ "$u" = "$name" ] && echo "$u enabled enabled"; done
exit 0
STUB
  cat > "$tmp/bin/launchctl" <<'STUB'
#!/usr/bin/env bash
label="${*: -1}"; label="${label##*/}"
for u in $REGISTERED; do [ "$u" = "$label" ] && exit 0; done
exit 1
STUB
  printf '#!/usr/bin/env bash\necho "$(basename "$0")" >> "%s/ran"\n' "$tmp" > "$tmp/repo/scripts/install-x.sh"
  chmod +x "$tmp/bin/"* "$tmp/repo/scripts/install-x.sh"
  (
    PATH="$tmp/bin:$PATH" REGISTERED="$registered" REPO_ROOT="$tmp/repo" LOG="$tmp/log"
    export PATH REGISTERED
    log() { :; }
    eval "$FN"
    for unit in "$@"; do auto_register install-x.sh "$unit"; done
  )
  cat "$tmp/ran" 2>/dev/null | wc -l | tr -d ' '
  rm -rf "$tmp"
}

echo "== Linux: registered systemd unit + its macOS label =="
n=$(run_case Linux "augmentagent-dashboard.service" augmentagent-dashboard.service com.nolanmak.augmentagent-dashboard)
[ "$n" = 0 ] && ok "a launchd label never re-runs an installer on Linux" \
  || bad "a launchd label never re-runs an installer on Linux" "installer ran $n time(s)"

echo "== Linux: missing systemd unit still registers =="
n=$(run_case Linux "" augmentagent-dashboard.service com.nolanmak.augmentagent-dashboard)
[ "$n" = 1 ] && ok "a missing systemd unit is installed once" \
  || bad "a missing systemd unit is installed once" "installer ran $n time(s)"

echo "== Darwin: registered launchd label + its systemd name (#1079) =="
n=$(run_case Darwin "com.nolanmak.augmentagent-dashboard" augmentagent-dashboard.service com.nolanmak.augmentagent-dashboard)
[ "$n" = 0 ] && ok "a systemd name never re-runs an installer on macOS" \
  || bad "a systemd name never re-runs an installer on macOS" "installer ran $n time(s)"

echo "== Darwin: missing launchd label still registers =="
n=$(run_case Darwin "" augmentagent-dashboard.service com.nolanmak.augmentagent-dashboard)
[ "$n" = 1 ] && ok "a missing launchd label is installed once" \
  || bad "a missing launchd label is installed once" "installer ran $n time(s)"

echo
echo "passed: $PASS  failed: $FAIL"
[ "$FAIL" -eq 0 ]
