#!/usr/bin/env bash
# Remove the stale PR sweep timer installed by install-stale-prs.sh.
set -euo pipefail
[ "$(uname -s)" = "Linux" ] || exit 0
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
systemctl --user disable --now augmentagent-stale-prs.timer 2>/dev/null || true
rm -f "$UNIT_DIR/augmentagent-stale-prs.timer" "$UNIT_DIR/augmentagent-stale-prs.service"
systemctl --user daemon-reload
echo "stale PR sweep timer removed"
