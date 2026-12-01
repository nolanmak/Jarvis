#!/usr/bin/env bash
# Install (or refresh) the Mac mini's Jarvis auto-updater LaunchAgent,
# com.shipsystems.jarvis-mini-update, which runs scripts/mini-update.sh every
# 5 minutes. Idempotent: rerunning replaces the plist and reloads the job.
#
# The plist comes from scripts/launchd/com.shipsystems.jarvis-mini-update.plist.template.
#
# Update right away instead of waiting for the timer:
#   on the mini:   ~/Jarvis/scripts/mini-update.sh --now
#   anywhere:      scripts/deploy-now.sh   (Legion and mini)
set -euo pipefail
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
source "$repo_root/scripts/lib/launchd-install.sh"

[ "$(uname -s)" = "Darwin" ] || {
  printf 'the mini updater is macOS-only (launchd)\n' >&2
  exit 1
}

label="com.shipsystems.jarvis-mini-update"
template="$repo_root/scripts/launchd/$label.plist.template"
agents="$HOME/Library/LaunchAgents"
plist="$agents/$label.plist"
script="$repo_root/scripts/mini-update.sh"
log_dir="$HOME/Library/Logs"
interval="${MINI_UPDATE_INTERVAL_S:-300}"

[ -x "$script" ] || { printf 'missing or not executable: %s\n' "$script" >&2; exit 1; }
[ -f "$template" ] || { printf 'missing template: %s\n' "$template" >&2; exit 1; }
mkdir -p "$agents" "$log_dir"

path="$(launchd_service_path git python3)"
case ":$path:" in *":/opt/homebrew/bin:"*) ;; *) path="/opt/homebrew/bin:$path" ;; esac

# Values are XML-escaped, then escaped again for the sed replacement.
sed_value() { launchd_xml_escape "$1" | sed -e 's/[\\|&]/\\&/g'; }

candidate="$(launchd_candidate "$plist")"
sed -e "s|@LABEL@|$(sed_value "$label")|g" \
    -e "s|@SCRIPT@|$(sed_value "$script")|g" \
    -e "s|@REPO@|$(sed_value "$repo_root")|g" \
    -e "s|@PATH@|$(sed_value "$path")|g" \
    -e "s|@HOME@|$(sed_value "$HOME")|g" \
    -e "s|@INTERVAL@|$(sed_value "$interval")|g" \
    -e "s|@STDLOG@|$(sed_value "$log_dir/jarvis-mini-update.launchd.log")|g" \
    "$template" > "$candidate"

if grep -q '@[A-Z]*@' "$candidate"; then
  rm -f "$candidate"
  printf 'unfilled placeholder in %s\n' "$template" >&2
  exit 1
fi

launchd_install "$label" "$plist" "$candidate" false
printf 'mini updater installed: %s (every %ss)\n' "$label" "$interval"
printf 'log: %s\n' "$log_dir/jarvis-mini-update.log"
