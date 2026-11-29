#!/usr/bin/env bash
# shellcheck disable=SC2016  # check() evals its single-quoted condition
# Drives the real scripts/mini-update.sh against a throwaway bare origin and
# clone: fast-forward, dirty skip, not-on-main skip, diverged skip, KeepAlive
# restart detection (with launchctl stubbed), interval agents left alone,
# lock contention, log rotation, and --now output/exit status.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SCRIPT="$REPO_ROOT/scripts/mini-update.sh"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n     %s\n' "$1" "${2:-}"; }
lines() { local n; n=$(wc -l < "$1"); echo $((n)); }
check() { if eval "$2"; then ok "$1"; else bad "$1" "$3"; fi; }

TMPS=()
cleanup() { rm -rf "${TMPS[@]}"; }
trap cleanup EXIT

g() { git -c user.email=t@e -c user.name=t -c init.defaultBranch=main "$@"; }

# origin.git with one commit, clone "work" at it, then one more commit on
# origin touching <path>. Sets TMP.
make_case() {
  local path="$1"
  TMP=$(mktemp -d); TMPS+=("$TMP")
  g init -q --bare "$TMP/origin.git"
  g clone -q "$TMP/origin.git" "$TMP/seed" 2>/dev/null
  mkdir -p "$TMP/seed/$(dirname "$path")"
  echo base > "$TMP/seed/$path"
  g -C "$TMP/seed" add -A; g -C "$TMP/seed" commit -qm base
  g -C "$TMP/seed" push -q origin HEAD:main
  g clone -q -b main "$TMP/origin.git" "$TMP/work" 2>/dev/null
  echo newer > "$TMP/seed/$path"
  g -C "$TMP/seed" commit -qam newer; g -C "$TMP/seed" push -q origin HEAD:main

  mkdir -p "$TMP/bin" "$TMP/agents"
  # shellcheck disable=SC2016  # expanded by the stub, not here
  printf '#!/usr/bin/env bash\necho "$*" >> "%s/launchctl-calls"\n' "$TMP" > "$TMP/bin/launchctl"
  chmod +x "$TMP/bin/launchctl"
  cat > "$TMP/agents/test.keepalive.plist" <<'P'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>Label</key><string>test.keepalive</string><key>KeepAlive</key><true/></dict></plist>
P
  cat > "$TMP/agents/test.interval.plist" <<'P'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>Label</key><string>test.interval</string><key>StartInterval</key><integer>15</integer></dict></plist>
P
}

run() {
  PATH="$TMP/bin:$PATH" \
  MINI_UPDATE_CHECKOUTS="$TMP/work" \
  MINI_UPDATE_LOG="$TMP/update.log" \
  MINI_UPDATE_LOCK="$TMP/lock" \
  MINI_UPDATE_AGENT_DIR="$TMP/agents" \
  MINI_UPDATE_AGENTS="scripts/imessage/=test.keepalive
scripts/imessage/=test.interval
scripts/whatsapp/=test.other" \
  bash "$SCRIPT" "$@"
}

echo "fast-forward + KeepAlive restart"
make_case scripts/imessage/send.py
old=$(git -C "$TMP/work" rev-parse --short=12 HEAD)
run; rc=$?
new=$(git -C "$TMP/work" rev-parse --short=12 HEAD)
origin=$(git -C "$TMP/origin.git" rev-parse --short=12 main)
check "exit 0" '[ $rc = 0 ]' "rc=$rc"
check "fast-forwarded to origin/main" '[ "$new" = "$origin" ] && [ "$new" != "$old" ]' "old=$old new=$new origin=$origin"
check "one log line with old and new sha" \
  '[ "$(lines "$TMP/update.log")" = 1 ] && grep -q "result=updated old=$old new=$new" "$TMP/update.log"' "$(cat "$TMP/update.log")"
check "KeepAlive agent kickstarted" 'grep -qx "kickstart -k gui/$(id -u)/test.keepalive" "$TMP/launchctl-calls"' "$(cat "$TMP/launchctl-calls" 2>/dev/null)"
check "interval agent not kickstarted" '! grep -q test.interval "$TMP/launchctl-calls"' "$(cat "$TMP/launchctl-calls")"
check "interval agent reported as next-run" 'grep -q "restarted=test.keepalive next-run=test.interval" "$TMP/update.log"' "$(cat "$TMP/update.log")"
check "unrelated agent untouched" '! grep -q test.other "$TMP/launchctl-calls" "$TMP/update.log"' ""
check "lock released" '[ ! -e "$TMP/lock" ]' ""
run
check "second run reports current" 'tail -1 "$TMP/update.log" | grep -q "result=current old=$new new=$new"' "$(tail -1 "$TMP/update.log")"

echo "change outside agent dirs restarts nothing"
make_case docs/readme.md
run
check "updated" 'grep -q result=updated "$TMP/update.log"' "$(cat "$TMP/update.log")"
check "no kickstart" '[ ! -e "$TMP/launchctl-calls" ]' "$(cat "$TMP/launchctl-calls" 2>/dev/null)"

echo "dirty tree is skipped"
make_case scripts/imessage/send.py
old=$(git -C "$TMP/work" rev-parse HEAD)
echo local-edit >> "$TMP/work/scripts/imessage/send.py"
run; rc=$?
check "exit 0" '[ $rc = 0 ]' "rc=$rc"
check "HEAD unchanged" '[ "$(git -C "$TMP/work" rev-parse HEAD)" = "$old" ]' ""
check "local edit preserved" 'grep -q local-edit "$TMP/work/scripts/imessage/send.py"' ""
check "logged dirty skip" 'grep -q "result=skip reason=dirty" "$TMP/update.log"' "$(cat "$TMP/update.log")"
check "no stash created" '[ -z "$(git -C "$TMP/work" stash list)" ]' ""

echo "untracked file counts as dirty"
make_case scripts/imessage/send.py
touch "$TMP/work/new-file"
run
check "logged dirty skip" 'grep -q "result=skip reason=dirty" "$TMP/update.log"' "$(cat "$TMP/update.log")"

echo "not on main is skipped"
make_case scripts/imessage/send.py
git -C "$TMP/work" checkout -q -b feature
old=$(git -C "$TMP/work" rev-parse HEAD)
run
check "HEAD unchanged" '[ "$(git -C "$TMP/work" rev-parse HEAD)" = "$old" ]' ""
check "still on feature" '[ "$(git -C "$TMP/work" symbolic-ref --short HEAD)" = feature ]' ""
check "logged branch skip" 'grep -q "result=skip reason=on-branch-feature" "$TMP/update.log"' "$(cat "$TMP/update.log")"

echo "diverged main is skipped, never reset"
make_case scripts/imessage/send.py
echo mine > "$TMP/work/local.txt"; g -C "$TMP/work" add local.txt; g -C "$TMP/work" commit -qm local
old=$(git -C "$TMP/work" rev-parse HEAD)
run
check "local commit kept" '[ "$(git -C "$TMP/work" rev-parse HEAD)" = "$old" ]' ""
check "logged diverged skip" 'grep -q "reason=diverged(ahead=1,behind=1)" "$TMP/update.log"' "$(cat "$TMP/update.log")"

echo "git operation in progress is skipped"
make_case scripts/imessage/send.py
touch "$TMP/work/.git/index.lock"
run
rm -f "$TMP/work/.git/index.lock"
check "logged in-progress skip" 'grep -q "reason=git-operation-in-progress" "$TMP/update.log"' "$(cat "$TMP/update.log")"

echo "lock held by a live process"
make_case scripts/imessage/send.py
mkdir "$TMP/lock"; sleep 30 & holder=$!; echo "$holder" > "$TMP/lock/pid"
old=$(git -C "$TMP/work" rev-parse HEAD)
run
kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null
check "did not update" '[ "$(git -C "$TMP/work" rev-parse HEAD)" = "$old" ]' ""
check "logged lock skip" 'grep -q "lock held by pid $holder" "$TMP/update.log"' "$(cat "$TMP/update.log")"
check "foreign lock left alone" '[ -d "$TMP/lock" ]' ""
echo 999999 > "$TMP/lock/pid"
run
check "stale lock taken over" 'grep -q result=updated "$TMP/update.log"' "$(cat "$TMP/update.log")"

echo "--now prints and fails loudly"
make_case scripts/imessage/send.py
out=$(run --now); rc=$?
check "--now exit 0 on success" '[ $rc = 0 ]' "rc=$rc"
check "--now prints the log line" 'printf "%s" "$out" | grep -q "result=updated old="' "$out"
git -C "$TMP/work" remote set-url origin "$TMP/missing.git"
out=$(run --now 2>&1); rc=$?
check "--now non-zero when fetch fails" '[ $rc != 0 ]' "rc=$rc"
check "fetch failure logged" 'printf "%s" "$out" | grep -q "reason=fetch-failed"' "$out"

echo "log rotation"
make_case scripts/imessage/send.py
head -c 2000 /dev/zero | tr '\0' x > "$TMP/update.log"
MINI_UPDATE_LOG_MAX=1000 run
check "old log rotated to .1" '[ -f "$TMP/update.log.1" ] && [ "$(wc -c < "$TMP/update.log.1")" -ge 2000 ]' ""
check "fresh log has one line" '[ "$(lines "$TMP/update.log")" = 1 ]' "$(cat "$TMP/update.log")"

echo "self-update: script replaced mid-run still completes"
make_case scripts/imessage/send.py
mkdir -p "$TMP/seed/scripts"
cp "$SCRIPT" "$TMP/seed/scripts/mini-update.sh"
printf '\n# padding so the file changes size\n%.0s' $(seq 50) >> "$TMP/seed/scripts/mini-update.sh"
g -C "$TMP/seed" add -A; g -C "$TMP/seed" commit -qm "update updater"; g -C "$TMP/seed" push -q origin HEAD:main
mkdir -p "$TMP/work/scripts"; cp "$SCRIPT" "$TMP/work/scripts/mini-update.sh"
g -C "$TMP/work" add -A; g -C "$TMP/work" commit -qm "add updater"
git -C "$TMP/work" push -q origin HEAD:refs/heads/tmp 2>/dev/null
# Make work a strict ancestor of origin/main: rebuild origin main on top of work.
g -C "$TMP/seed" fetch -q origin tmp && g -C "$TMP/seed" merge -q --no-edit FETCH_HEAD -X ours >/dev/null 2>&1
g -C "$TMP/seed" push -q origin HEAD:main
PATH="$TMP/bin:$PATH" MINI_UPDATE_CHECKOUTS="$TMP/work" MINI_UPDATE_LOG="$TMP/update.log" \
  MINI_UPDATE_LOCK="$TMP/lock" MINI_UPDATE_AGENT_DIR="$TMP/agents" \
  bash "$TMP/work/scripts/mini-update.sh"; rc=$?
check "ran from its own checkout and updated" '[ $rc = 0 ] && grep -q result=updated "$TMP/update.log"' "rc=$rc $(cat "$TMP/update.log")"
check "checkout now has the new updater" 'cmp -s "$TMP/work/scripts/mini-update.sh" "$TMP/seed/scripts/mini-update.sh"' ""

echo
echo "mini-update: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
