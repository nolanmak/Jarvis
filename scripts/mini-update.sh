#!/usr/bin/env bash
# Keep the Mac mini's Jarvis checkouts on the latest main (the mini's
# counterpart to the Legion's check-for-updates.sh / augmentagent-update.timer).
#
# The mini runs Python agents straight out of ~/Jarvis (iMessage owner capture
# and send, WhatsApp send, the source-app watchdog, call recordings). Nothing
# is built, so deploying is just a fast-forward plus, for KeepAlive agents, a
# restart. Interval agents pick up the new code on their next run.
#
# Usage:
#   scripts/mini-update.sh          # what launchd runs every 5 minutes
#   scripts/mini-update.sh --now    # update right away: prints one line per
#                                   # checkout and exits non-zero on failure
#   scripts/deploy-now.sh           # from any machine: trigger the Legion and
#                                   # mini updaters now and print old -> new
#
# Installed by scripts/mini-update-install.sh as com.shipsystems.jarvis-mini-update.
#
# Per checkout:
#   git fetch origin main; if on main, clean and behind: git merge --ff-only.
#   Never resets, stashes or forces anything. A dirty tree, another branch, a
#   git operation in progress (someone deploying by hand) or a diverged main is
#   skipped with the reason logged.
#
# Log: one line per checkout per run in ~/Library/Logs/jarvis-mini-update.log
# (rotated to .1 past MINI_UPDATE_LOG_MAX bytes).
#
# Self-update: this file lives in ~/Jarvis, so a fast-forward can rewrite it
# while bash is still reading it. The script therefore runs from a temporary
# copy; the merged version takes effect on the next run.
#
# Environment (defaults suit the mini; the test overrides them):
#   MINI_UPDATE_CHECKOUTS     space-separated checkout paths   (~/Jarvis)
#   MINI_UPDATE_LOG           log file
#   MINI_UPDATE_LOG_MAX       rotate threshold in bytes        (1048576)
#   MINI_UPDATE_LOCK          lock directory
#   MINI_UPDATE_AGENT_DIR     where LaunchAgent plists live    (~/Library/LaunchAgents)
#   MINI_UPDATE_AGENTS        "path-prefix=label" pairs: agents whose code
#                             lives under path-prefix
set -uo pipefail

if [ -z "${MINI_UPDATE_REEXEC:-}" ]; then
  copy="$(mktemp "${TMPDIR:-/tmp}/jarvis-mini-update.XXXXXX")" || exit 1
  cat "$0" > "$copy" || exit 1
  MINI_UPDATE_REEXEC="$copy" exec bash "$copy" "$@"
fi
trap 'rm -f "$MINI_UPDATE_REEXEC"' EXIT

NOW=false
case "${1:-}" in
  --now) NOW=true ;;
  "") ;;
  -h|--help) sed -n '2,40p' "$MINI_UPDATE_REEXEC"; exit 0 ;;
  *) printf 'usage: %s [--now]\n' "$0" >&2; exit 2 ;;
esac

CHECKOUTS="${MINI_UPDATE_CHECKOUTS:-$HOME/Jarvis}"
LOG="${MINI_UPDATE_LOG:-$HOME/Library/Logs/jarvis-mini-update.log}"
LOG_MAX="${MINI_UPDATE_LOG_MAX:-1048576}"
LOCK="${MINI_UPDATE_LOCK:-$HOME/Library/Caches/jarvis-mini-update.lock}"
AGENT_DIR="${MINI_UPDATE_AGENT_DIR:-$HOME/Library/LaunchAgents}"
AGENTS="${MINI_UPDATE_AGENTS:-scripts/imessage/=org.augmentagent.imessage-owner
scripts/imessage/=org.augmentagent.imessage-send
scripts/whatsapp/=org.augmentagent.whatsapp-send
scripts/apple-notes/=org.augmentagent.apple-call-recordings
scripts/sync-source-watchdog.sh=com.nolanmak.augmentagent.sync-watchdog}"

mkdir -p "$(dirname "$LOG")" "$(dirname "$LOCK")"

log() {
  local line
  line="$(date -u +%Y-%m-%dT%H:%M:%SZ) $*"
  printf '%s\n' "$line" >> "$LOG"
  [ "$NOW" = true ] && printf '%s\n' "$line"
  return 0
}

rotate_log() {
  local size
  [ -f "$LOG" ] || return 0
  size=$(wc -c < "$LOG" | tr -d ' ')
  if [ "${size:-0}" -gt "$LOG_MAX" ]; then
    mv -f "$LOG" "$LOG.1"
  fi
}

# mkdir is atomic; macOS has no flock(1). A lock left by a dead process is
# taken over. With --now, wait briefly for a running timer pass to finish.
acquire_lock() {
  local tries=0 holder
  while ! mkdir "$LOCK" 2>/dev/null; do
    holder="$(cat "$LOCK/pid" 2>/dev/null || true)"
    if [ -n "$holder" ] && ! kill -0 "$holder" 2>/dev/null; then
      rm -rf "$LOCK"
      continue
    fi
    if [ "$NOW" = true ] && [ "$tries" -lt 60 ]; then
      tries=$((tries + 1)); sleep 1; continue
    fi
    log "lock held by pid ${holder:-unknown} ($LOCK); skipping this run"
    return 1
  done
  echo $$ > "$LOCK/pid"
  trap 'rm -f "$MINI_UPDATE_REEXEC"; rm -rf "$LOCK"' EXIT
}

# True when the agent's plist asks launchd to keep it running. Interval jobs
# are left alone: killing one mid-run (a send in flight) is worse than waiting
# a few seconds for its next start.
agent_keepalive() {
  local plist="$AGENT_DIR/$1.plist"
  [ -f "$plist" ] || return 1
  python3 - "$plist" <<'PY' 2>/dev/null
import plistlib, sys
with open(sys.argv[1], "rb") as f:
    keep = plistlib.load(f).get("KeepAlive", False)
sys.exit(0 if keep else 1)
PY
}

# Restart KeepAlive agents whose code changed. Echoes a summary for the log.
restart_agents() {
  local changed="$1" pair prefix label restarted="" later=""
  while IFS= read -r pair; do
    [ -n "$pair" ] || continue
    prefix="${pair%%=*}"; label="${pair#*=}"
    printf '%s\n' "$changed" | awk -v p="$prefix" 'index($0, p) == 1 { found = 1 } END { exit !found }' || continue
    case " $restarted $later " in *" $label "*) continue ;; esac
    if agent_keepalive "$label"; then
      if launchctl kickstart -k "gui/$(id -u)/$label" >/dev/null 2>&1; then
        restarted="$restarted $label"
      else
        restarted="$restarted $label(kickstart-failed)"
      fi
    else
      later="$later $label"
    fi
  done <<< "$AGENTS"
  printf 'restarted=%s next-run=%s' "$(printf '%s' "${restarted# }" | tr ' ' ',')" "$(printf '%s' "${later# }" | tr ' ' ',')"
}

FAILED=0

update_checkout() {
  local dir="$1" git_dir branch status old new behind ahead changed restarts
  if [ ! -d "$dir/.git" ] && [ ! -f "$dir/.git" ]; then
    log "checkout=$dir result=skip reason=not-a-git-checkout"
    return 0
  fi
  old="$(git -C "$dir" rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
  branch="$(git -C "$dir" symbolic-ref --short -q HEAD || echo detached)"
  if [ "$branch" != main ]; then
    log "checkout=$dir result=skip reason=on-branch-$branch old=$old new=$old"
    return 0
  fi
  git_dir="$(git -C "$dir" rev-parse --absolute-git-dir)"
  if [ -e "$git_dir/index.lock" ] || [ -e "$git_dir/MERGE_HEAD" ] ||
     [ -e "$git_dir/rebase-merge" ] || [ -e "$git_dir/rebase-apply" ] ||
     [ -e "$git_dir/CHERRY_PICK_HEAD" ]; then
    log "checkout=$dir result=skip reason=git-operation-in-progress old=$old new=$old"
    return 0
  fi
  if ! status="$(git -C "$dir" --no-optional-locks status --porcelain=v1 --untracked-files=normal)"; then
    log "checkout=$dir result=fail reason=status-failed old=$old new=$old"
    FAILED=1; return 0
  fi
  if [ -n "$status" ]; then
    log "checkout=$dir result=skip reason=dirty($(printf '%s\n' "$status" | wc -l | tr -d ' ')-paths) old=$old new=$old"
    return 0
  fi
  if ! GIT_TERMINAL_PROMPT=0 git -C "$dir" fetch --quiet origin main 2>/dev/null; then
    log "checkout=$dir result=fail reason=fetch-failed old=$old new=$old"
    FAILED=1; return 0
  fi
  behind="$(git -C "$dir" rev-list --count HEAD..FETCH_HEAD)"
  ahead="$(git -C "$dir" rev-list --count FETCH_HEAD..HEAD)"
  if [ "$behind" = 0 ]; then
    log "checkout=$dir result=current old=$old new=$old ahead=$ahead"
    return 0
  fi
  if [ "$ahead" != 0 ]; then
    log "checkout=$dir result=skip reason=diverged(ahead=$ahead,behind=$behind) old=$old new=$old"
    return 0
  fi
  local full_old
  full_old="$(git -C "$dir" rev-parse HEAD)"
  if ! git -C "$dir" merge --quiet --ff-only FETCH_HEAD >/dev/null 2>&1; then
    log "checkout=$dir result=fail reason=ff-merge-failed old=$old new=$old behind=$behind"
    FAILED=1; return 0
  fi
  new="$(git -C "$dir" rev-parse --short=12 HEAD)"
  changed="$(git -C "$dir" diff --name-only "$full_old" HEAD)"
  restarts="$(restart_agents "$changed")"
  log "checkout=$dir result=updated old=$old new=$new commits=$behind files=$(printf '%s\n' "$changed" | grep -c .) $restarts"
}

rotate_log
if ! acquire_lock; then
  [ "$NOW" = true ] && exit 1
  exit 0
fi
for checkout in $CHECKOUTS; do
  update_checkout "$checkout"
done
exit "$FAILED"
