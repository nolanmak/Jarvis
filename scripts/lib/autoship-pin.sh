#!/usr/bin/env bash
# #2468 — the auto-ship worker runs a binary built from a pinned commit, not
# from main's head. Main keeps deploying everything else every five minutes;
# the worker's executable changes only when the owner moves the pin.
#
# Files (all owned by this user):
#   pin    ${XDG_CONFIG_HOME:-~/.config}/augmentagent/autoship-pin
#          The owner's choice: a full commit SHA, or "main" (unpinned: the
#          worker follows main deploys again, the pre-#2468 behaviour).
#          Written only by scripts/autoship-pin.sh and the first-deploy
#          bootstrap below.
#   stamp  ${XDG_STATE_HOME:-~/.local/state}/augmentagent/autoship-pinned-built
#          The commit the installed pinned binary was built from ("main" after
#          an unpin). The worker watches this file instead of built-commit
#          (AUGMENTAGENT_AUTOSHIP_DEPLOY_STAMP), so a main deploy is not a
#          reason for it to reload.
#   root   /mnt/build/augmentagent-autoship-pinned (src/, target/, bin/).
#          Build output stays off the root filesystem. Override with
#          AUGMENTAGENT_AUTOSHIP_PIN_ROOT.
#
# Callers provide log(); the updater also provides run_update_build,
# DAEMON_BINARY and REPO_ROOT. Pinning is on by default on Linux (the deploy
# host); AUGMENTAGENT_AUTOSHIP_PIN=on|off overrides that. A daemon-only host
# role (#3037, lib/autopr-host-role.sh) builds no pinned worker at all, and an
# invalid role refuses pinning whatever the override says.

# Absent library (partial fixtures, older checkouts): combined, as before.
if [ -f "$(dirname "${BASH_SOURCE[0]}")/autopr-host-role.sh" ]; then
  # shellcheck source=autopr-host-role.sh
  . "$(dirname "${BASH_SOURCE[0]}")/autopr-host-role.sh"
else
  autopr_host_role() { printf 'combined\n'; }
fi

autoship_pin_file() { printf '%s/augmentagent/autoship-pin\n' "${XDG_CONFIG_HOME:-$HOME/.config}"; }
autoship_pin_stamp() { printf '%s/augmentagent/autoship-pinned-built\n' "${XDG_STATE_HOME:-$HOME/.local/state}"; }
autoship_pin_root() {
  if [ -n "${AUGMENTAGENT_AUTOSHIP_PIN_ROOT:-}" ]; then
    printf '%s\n' "$AUGMENTAGENT_AUTOSHIP_PIN_ROOT"
  elif [ -d /mnt/build ] && [ -w /mnt/build ]; then
    printf '%s\n' /mnt/build/augmentagent-autoship-pinned
  else
    printf '%s/augmentagent/autoship-pinned\n' "${XDG_CACHE_HOME:-$HOME/.cache}"
  fi
}
autoship_pin_binary() { printf '%s/bin/augmentagent\n' "$(autoship_pin_root)"; }

autoship_pin_enabled() {
  local role
  if ! role=$(autopr_host_role); then
    echo "autopr-host-role-invalid: $(autopr_host_role_file); no pinned worker build" >&2
    return 1
  fi
  [ "$role" != daemon-only ] || return 1
  case "${AUGMENTAGENT_AUTOSHIP_PIN:-}" in
    on) return 0 ;;
    off) return 1 ;;
  esac
  [ "$(uname -s)" = Linux ]
}

# Print the recorded pin: a full SHA, "main", or nothing when none is
# recorded. Fails on anything else, so a typo never selects a build.
autoship_pin_read() {
  local value=""
  [ -e "$(autoship_pin_file)" ] || return 0
  value=$(tr -d '[:space:]' < "$(autoship_pin_file)") || return 1
  case "$value" in
    ''|main) printf '%s' "$value" ;;
    *) [[ "$value" =~ ^[0-9a-f]{40}$ ]] || return 1; printf '%s' "$value" ;;
  esac
}
autoship_pin_installed() { tr -d '[:space:]' < "$(autoship_pin_stamp)" 2>/dev/null || true; }

# Whether the worker unit should run the pinned binary: one is installed and
# the owner has not unpinned. A pin that has moved but is still building is
# ready too; the worker stays on the previous pinned binary meanwhile.
autoship_pin_ready() {
  local pin installed
  pin=$(autoship_pin_read 2>/dev/null) || return 1
  installed=$(autoship_pin_installed)
  [ "$pin" != main ] && [[ "$installed" =~ ^[0-9a-f]{40}$ ]] && [ -x "$(autoship_pin_binary)" ]
}

# The updater's decision, kept free of side effects so it is tested alone.
#   autoship_pin_decision PIN INSTALLED BINARY_PRESENT(0|1) BOOTSTRAP
# Prints one of:
#   none       nothing recorded and nothing to bootstrap from, or unpinned
#   bootstrap  no pin yet: record BOOTSTRAP as the pin, then install it
#   unchanged  the installed binary is the pin; no rebuild, no worker reload
#   install    the pin moved (or the binary is missing): rebuild and reload
#   unpin      the owner chose "main" while a pinned binary is installed
autoship_pin_decision() {
  local pin="$1" installed="$2" present="$3" bootstrap="$4"
  case "$pin" in
    '') if [ -n "$bootstrap" ]; then echo bootstrap; else echo none; fi ;;
    main) if [[ "$installed" =~ ^[0-9a-f]{40}$ ]]; then echo unpin; else echo none; fi ;;
    *) if [ "$installed" = "$pin" ] && [ "$present" = 1 ]; then echo unchanged; else echo install; fi ;;
  esac
}

autoship_pin_write() {
  local file="$1" value="$2" dir tmp
  dir=$(dirname "$file")
  mkdir -p "$dir" || return 1
  tmp=$(mktemp "$dir/.autoship-pin.XXXXXX") || return 1
  if printf '%s\n' "$value" > "$tmp" && mv -f "$tmp" "$file"; then return 0; fi
  rm -f "$tmp"
  return 1
}

# Export PIN from the deploy checkout's object store and build it in its own
# target directory on the build volume, through the updater's normal storage
# admission (run_update_build). The source tree is not a Git worktree, so
# autoship's own checkout bookkeeping never sees it.
autoship_pin_build() {
  local pin="$1" root src status=0
  root=$(autoship_pin_root); src="$root/src"
  if ! git -C "$REPO_ROOT" cat-file -e "$pin^{commit}" 2>/dev/null; then
    git -C "$REPO_ROOT" fetch origin main --quiet >/dev/null 2>&1 || true
  fi
  if ! git -C "$REPO_ROOT" cat-file -e "$pin^{commit}" 2>/dev/null; then
    log "AUTOSHIP PIN BUILD FAILED: commit $pin is not in $REPO_ROOT; the worker keeps its current binary"
    return 1
  fi
  if [ -z "${AUGMENTAGENT_REMOTE_BUILD_HOST:-}" ] && declare -F memory_pressure_ok >/dev/null && ! memory_pressure_ok; then
    log "pinned autoship build deferred under memory pressure; retry next tick"
    return 1
  fi
  mkdir -p "$root" || return 1
  rm -rf "$src.new" && mkdir -p "$src.new" || return 1
  if ! git -C "$REPO_ROOT" archive --format=tar "$pin" | tar -x -C "$src.new"; then
    rm -rf "$src.new"
    log "AUTOSHIP PIN BUILD FAILED: could not export $pin; the worker keeps its current binary"
    return 1
  fi
  rm -rf "$src" && mv "$src.new" "$src" || return 1
  log "building pinned autoship worker $pin (source $src, target $root/target)"
  (
    cd "$src" || exit 1
    export CARGO_TARGET_DIR="$root/target" AUGMENTAGENT_PHONE_BUILD_COMMIT="$pin"
    run_update_build "$DAEMON_BINARY" "$root/target" "$pin"
  ) || status=$?
  if [ "$status" -ne 0 ]; then
    log "AUTOSHIP PIN BUILD FAILED or deferred (status $status) for $pin; the worker keeps its current binary; retry next tick"
    return 1
  fi
}

# Put PIN's executable in bin/ (atomic rename, so the running worker sees a
# new inode) and then record it in the stamp the worker watches. PREBUILT is
# the commit the deploy checkout's target/release was just built from; when
# it is the pin, that binary is copied instead of compiling a second time.
autoship_pin_install() {
  local pin="$1" prebuilt="$2" root source
  root=$(autoship_pin_root)
  if [ -n "$prebuilt" ] && [ "$pin" = "$prebuilt" ] && [ -x "$REPO_ROOT/target/release/augmentagent" ]; then
    source="$REPO_ROOT/target/release"
    log "installing pinned autoship worker $pin from the deploy build (no second compile)"
  else
    autoship_pin_build "$pin" || return 1
    source="$root/target/release"
  fi
  if [ ! -x "$source/augmentagent" ]; then
    log "AUTOSHIP PIN INSTALL FAILED: $source/augmentagent missing; the worker keeps its current binary"
    return 1
  fi
  mkdir -p "$root/bin" || return 1
  if ! { cp "$source/augmentagent" "$root/bin/.augmentagent.new" &&
         chmod 755 "$root/bin/.augmentagent.new" &&
         mv -f "$root/bin/.augmentagent.new" "$root/bin/augmentagent"; }; then
    rm -f "$root/bin/.augmentagent.new"
    log "AUTOSHIP PIN INSTALL FAILED: could not install $root/bin/augmentagent"
    return 1
  fi
  autoship_pin_write "$(autoship_pin_stamp)" "$pin" || return 1
  log "AUTOSHIP PIN INSTALLED: worker binary is now built from $pin; the worker reloads at its next safe point"
}

# The updater calls this before worker provisioning, every tick. Sets
# AUTOSHIP_PIN_CHANGED=1 when the worker's binary or mode changed, so the
# caller re-provisions the unit. BOOTSTRAP is the commit this tick's deploy
# build came from: with no pin recorded yet, the worker is pinned to exactly
# the build it would have reloaded onto anyway, so the rollout changes nothing.
# shellcheck disable=SC2034  # read by the sourcing updater
AUTOSHIP_PIN_CHANGED=0
reconcile_autoship_pin() {
  local bootstrap="${1:-}" prebuilt="${2:-}" pin installed present=0 decision
  AUTOSHIP_PIN_CHANGED=0
  autoship_pin_enabled || return 0
  autoship_pin_auto_advance || true
  if ! pin=$(autoship_pin_read); then
    log "AUTOSHIP PIN INVALID: $(autoship_pin_file) must hold a full commit SHA or 'main'; worker binary left unchanged"
    return 1
  fi
  installed=$(autoship_pin_installed)
  [ -x "$(autoship_pin_binary)" ] && present=1
  decision=$(autoship_pin_decision "$pin" "$installed" "$present" "$bootstrap")
  case "$decision" in
    none|unchanged) return 0 ;;
    unpin)
      log "autoship pin is 'main': returning the worker to the main deploy build"
      AUTOSHIP_PIN_CHANGED=1
      return 0 ;;
    bootstrap)
      autoship_pin_write "$(autoship_pin_file)" "$bootstrap" || return 1
      log "AUTOSHIP PIN BOOTSTRAP: no pin recorded; pinned the worker to $bootstrap, the build this deploy installs. Move it with scripts/autoship-pin.sh <sha|tag>"
      pin="$bootstrap"
      if [ "$installed" = "$pin" ] && [ "$present" = 1 ]; then return 0; fi ;;
  esac
  autoship_pin_install "$pin" "$prebuilt" || return 1
  AUTOSHIP_PIN_CHANGED=1
}

# After provisioning has put the unit back on scripts/run-rs.sh, record the
# unpin in the stamp the pinned worker watches, so it reloads under that unit.
autoship_pin_after_provision() {
  autoship_pin_enabled || return 0
  [ "$(autoship_pin_read 2>/dev/null)" = main ] || return 0
  [[ "$(autoship_pin_installed)" =~ ^[0-9a-f]{40}$ ]] || return 0
  autoship_pin_write "$(autoship_pin_stamp)" main || return 1
  log "AUTOSHIP UNPINNED: the worker reloads onto the main deploy build at its next safe point"
}

# ---------------------------------------------------------------------------
# Auto-advance: move the pin forward to the newest origin/main commit whose
# required checks are green, so a human no longer has to.
#
# Kill switch: AUTOSHIP_PIN_AUTO=off in the updater's environment, or "off"
# in ${XDG_CONFIG_HOME:-~/.config}/augmentagent/autoship-pin-auto (the
# environment wins). Default on. `scripts/autoship-pin.sh auto on|off` writes
# the file, and pinning backwards with that script turns it off, so a
# rollback is not undone on the next tick.
#
# "Green" for a main commit C: every required check (branch protection's
# contexts, else privacy node-release targeted gitleaks) is SUCCESS. Main
# pushes do not run every required check (targeted is PR-only, gitleaks is
# path-filtered), so a required check that has no run on C itself is taken
# from the head of the pull request that produced C: C's second parent for a
# merge commit, else the PR whose merge commit is C. Branch protection is
# strict, so that head was up to date with main and its tree is C's. A run on
# C itself that is pending or failed always counts against C.
#
# Only forward: the candidate must be a first-parent commit of origin/main
# that descends from the current pin. Any lookup failure or unexpected answer
# leaves the pin where it is and says why in update.log.

AUTOSHIP_PIN_REQUIRED_CHECKS_DEFAULT="privacy node-release targeted gitleaks"

autoship_pin_auto_file() { printf '%s/augmentagent/autoship-pin-auto\n' "${XDG_CONFIG_HOME:-$HOME/.config}"; }
autoship_pin_repo() { printf '%s\n' "${AUGMENTAGENT_AUTOSHIP_PIN_REPO:-nolanmak/Jarvis}"; }

autoship_pin_auto_mode() {
  local value="${AUTOSHIP_PIN_AUTO:-}"
  if [ -z "$value" ] && [ -r "$(autoship_pin_auto_file)" ]; then
    value=$(tr -d '[:space:]' < "$(autoship_pin_auto_file)" 2>/dev/null || true)
  fi
  case "$value" in
    off|OFF|0|false|no) echo off ;;
    *) echo on ;;
  esac
}

# GET a GitHub REST path and print the body. gh first: GH_BIN when the
# environment names one (#3260: a worker-only host's updater acts as the
# GitHub App through the wrapper its autoship-worker.env names, and has no
# personal gh login), else gh on PATH (the combined host has it authed in the
# updater's environment). Otherwise curl with GH_TOKEN or GITHUB_TOKEN,
# passed on stdin so it never appears in argv or the log.
autoship_pin_gh_api() {
  local path="$1" out bearer limit=() gh_bin="${GH_BIN:-gh}"
  command -v timeout >/dev/null 2>&1 && limit=(timeout 30)
  if command -v "$gh_bin" >/dev/null 2>&1 &&
     out=$(${limit[@]+"${limit[@]}"} "$gh_bin" api -H 'Accept: application/vnd.github+json' "$path" 2>/dev/null); then
    printf '%s' "$out"
    return 0
  fi
  # A neutral name: `token=…` reads as a hardcoded secret to the
  # personal-data guard (#2580), which refuses the whole tracked tree.
  bearer=${GH_TOKEN:-${GITHUB_TOKEN:-}}
  [ -n "$bearer" ] || return 1
  printf 'Authorization: Bearer %s\n' "$bearer" |
    curl -fsS -m 30 -H @- -H 'Accept: application/vnd.github+json' \
      "https://api.github.com/$path" 2>/dev/null
}

autoship_pin_required_checks() {
  local repo="$1" contexts
  if contexts=$(autoship_pin_gh_api "repos/$repo/branches/main/protection/required_status_checks" |
       python3 -c 'import json,sys; c=json.load(sys.stdin).get("contexts") or []; assert c and all(isinstance(x,str) and x and " " not in x for x in c); print(" ".join(c))' 2>/dev/null) &&
     [ -n "$contexts" ]; then
    printf '%s\n' "$contexts"
  else
    printf '%s\n' "$AUTOSHIP_PIN_REQUIRED_CHECKS_DEFAULT"
  fi
}

# autoship_pin_checks_verdict REQUIRED MAIN_JSON [HEAD_JSON]
# Prints green | pending | red | incomplete | unknown, a space, then a reason.
# incomplete: nothing pending or failed on the main commit, but some required
# check has no usable run there (look at the PR head next).
autoship_pin_checks_verdict() {
  python3 -c '
import json, sys
required = sys.argv[1].split()
def runs(path):
    if not path:
        return None
    with open(path) as fh:
        data = json.load(fh)
    latest = {}
    for run in data["check_runs"]:
        name = run["name"]
        if name in required and (name not in latest or run["id"] > latest[name]["id"]):
            latest[name] = run
    return latest
try:
    main, head = runs(sys.argv[2]), runs(sys.argv[3] if len(sys.argv) > 3 else "")
except Exception as exc:
    print("unknown unreadable check-runs response (%s)" % type(exc).__name__)
    sys.exit(0)
red, pending, missing = [], [], []
for name in required:
    found = False
    for source, latest in (("main", main), ("pr-head", head)):
        run = (latest or {}).get(name)
        if not run:
            continue
        if run.get("status") != "completed":
            pending.append("%s(%s)" % (name, source)); found = True; break
        conclusion = run.get("conclusion")
        if conclusion == "success":
            found = True; break
        if conclusion in ("skipped", "neutral"):
            continue  # did not really run here; look at the PR head
        red.append("%s=%s(%s)" % (name, conclusion, source)); found = True; break
    if not found:
        missing.append(name)
if red:
    print("red " + " ".join(red))
elif pending:
    print("pending " + " ".join(pending))
elif missing:
    print("incomplete no successful run for " + " ".join(missing))
else:
    print("green all of %s succeeded" % " ".join(required))
' "$@" 2>/dev/null || echo "unknown could not evaluate check runs"
}

# The head commit of the pull request that produced main commit SHA, or
# nothing (a direct push). Fails only when the lookup itself fails.
autoship_pin_pr_head() {
  local repo="$1" sha="$2" parents body line
  line=$(git -C "$REPO_ROOT" rev-list --parents -n 1 "$sha" 2>/dev/null) || return 1
  read -r -a parents <<< "$line"
  if [ "${#parents[@]}" -ge 3 ]; then printf '%s\n' "${parents[2]}"; return 0; fi
  body=$(autoship_pin_gh_api "repos/$repo/commits/$sha/pulls") || return 1
  printf '%s' "$body" | python3 -c '
import json, sys
sha = sys.argv[1]
for pr in json.load(sys.stdin):
    if pr.get("merge_commit_sha") == sha and pr.get("merged_at"):
        print(pr["head"]["sha"]); break
' "$sha" 2>/dev/null
}

# Whether main commit SHA is green. Prints the verdict line; fails only when
# GitHub could not be asked.
autoship_pin_commit_verdict() {
  local repo="$1" sha="$2" required="$3" tmp verdict head status=0
  tmp=$(mktemp -d) || return 1
  if ! autoship_pin_gh_api "repos/$repo/commits/$sha/check-runs?per_page=100" > "$tmp/main.json"; then
    rm -rf "$tmp"; echo "lookup of check runs for $sha failed"; return 1
  fi
  verdict=$(autoship_pin_checks_verdict "$required" "$tmp/main.json")
  if [ "${verdict%% *}" = incomplete ]; then
    if ! head=$(autoship_pin_pr_head "$repo" "$sha"); then
      rm -rf "$tmp"; echo "lookup of the pull request for $sha failed"; return 1
    fi
    if [ -n "$head" ]; then
      if autoship_pin_gh_api "repos/$repo/commits/$head/check-runs?per_page=100" > "$tmp/head.json"; then
        verdict=$(autoship_pin_checks_verdict "$required" "$tmp/main.json" "$tmp/head.json")
      else
        verdict="lookup of check runs for PR head $head failed"; status=1
      fi
    else
      verdict="incomplete ${verdict#* } (no pull request; a direct push)"
    fi
  fi
  rm -rf "$tmp"
  echo "$verdict"
  return "$status"
}

# Move the pin to the newest green first-parent commit of origin/main that
# descends from it. Called by reconcile_autoship_pin after the updater's
# fetch; the normal install path then builds and installs the new pin.
autoship_pin_auto_advance() {
  local pin head repo required scan sha verdict checked=0 skipped=()
  [ "$(autoship_pin_auto_mode)" = on ] || return 0
  pin=$(autoship_pin_read 2>/dev/null) || return 0
  [[ "$pin" =~ ^[0-9a-f]{40}$ ]] || return 0   # none yet (bootstrap) or unpinned
  head=$(git -C "$REPO_ROOT" rev-parse --verify --quiet 'origin/main^{commit}') || {
    log "AUTOSHIP PIN AUTO: origin/main unreadable; pin stays at $pin"; return 0; }
  [ "$head" != "$pin" ] || return 0
  if ! git -C "$REPO_ROOT" cat-file -e "$pin^{commit}" 2>/dev/null ||
     ! git -C "$REPO_ROOT" merge-base --is-ancestor "$pin" "$head" 2>/dev/null; then
    log "AUTOSHIP PIN AUTO: pin $pin is not an ancestor of origin/main $head; refusing to move it (only forward moves are automatic)"
    return 0
  fi
  if ! command -v python3 >/dev/null 2>&1; then
    log "AUTOSHIP PIN AUTO: python3 missing; cannot read check runs; pin stays at $pin"; return 0
  fi
  repo=$(autoship_pin_repo)
  required=$(autoship_pin_required_checks "$repo")
  scan="${AUGMENTAGENT_AUTOSHIP_PIN_AUTO_SCAN:-10}"
  for sha in $(git -C "$REPO_ROOT" rev-list --first-parent --max-count="$scan" "$pin..$head"); do
    git -C "$REPO_ROOT" merge-base --is-ancestor "$pin" "$sha" 2>/dev/null || continue
    checked=$((checked + 1))
    if ! verdict=$(autoship_pin_commit_verdict "$repo" "$sha" "$required"); then
      log "AUTOSHIP PIN AUTO: GitHub lookup failed ($verdict); pin stays at $pin; retry next tick"
      return 0
    fi
    case "${verdict%% *}" in
      green)
        autoship_pin_write "$(autoship_pin_file)" "$sha" || {
          log "AUTOSHIP PIN AUTO: could not write $(autoship_pin_file); pin stays at $pin"; return 0; }
        log "AUTOSHIP PIN AUTO-ADVANCED: $pin -> $sha (required checks green)"
        if [ "${#skipped[@]}" -gt 0 ]; then
          log "AUTOSHIP PIN AUTO: newer main commits not yet green: ${skipped[*]}"
        fi
        return 0 ;;
      pending|red|incomplete)
        skipped+=("${sha:0:12}:${verdict%% *}") ;;
      *)
        log "AUTOSHIP PIN AUTO: unknown check state for $sha ($verdict); pin stays at $pin"
        return 0 ;;
    esac
  done
  log "AUTOSHIP PIN AUTO: no green main commit after $pin among the newest $checked candidate(s) (${skipped[*]:-none}); pin unchanged"
}
