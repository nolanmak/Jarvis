#!/usr/bin/env bash
# Install the stale PR sweep (docs/autoship/stale-pr-sweep.md) as a
# systemd --user timer that wakes it every 10 minutes. The sweep decides for
# itself what is due. The short interval matters once a PR is being worked: a
# merge needs green checks on a head that is current with main, and on a busy
# main that window can be minutes long. Linux only: the sweep runs where auto-ship runs.
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
log() { printf '\033[1;36m[install-stale-prs]\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31m[install-stale-prs ERR]\033[0m %s\n' "$*" >&2; exit 1; }

if [ "$(uname -s)" != "Linux" ]; then
  log "not Linux; nothing installed. Run ./scripts/stale-pr-sweep.sh by hand."
  exit 0
fi
command -v systemctl >/dev/null 2>&1 || die "systemctl not found — this installer needs systemd"
[ -x "$REPO_ROOT/target/release/augmentagent" ] \
  || die "release binary missing — run: cargo build --release -p augmentagent-cli"

SERVICE_NAME="augmentagent-stale-prs.service"
TIMER_NAME="augmentagent-stale-prs.timer"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
LOG_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent"
SERVICE_PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/snap/bin"
mkdir -p "$UNIT_DIR" "$LOG_DIR"

cat > "$UNIT_DIR/$SERVICE_NAME" <<UNIT_EOF
[Unit]
Description=AugmentAgent stale PR sweep
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
WorkingDirectory=$REPO_ROOT
ExecStart=$REPO_ROOT/scripts/stale-pr-sweep.sh
Environment=PATH=$SERVICE_PATH
Environment=RUST_LOG=info
TimeoutStartSec=3h
StandardOutput=append:$LOG_DIR/stale-prs.log
StandardError=append:$LOG_DIR/stale-prs.log
UNIT_EOF

cat > "$UNIT_DIR/$TIMER_NAME" <<TIMER_EOF
[Unit]
Description=Wake the AugmentAgent stale PR sweep every 10 minutes

[Timer]
OnCalendar=*:0/10
RandomizedDelaySec=60
Persistent=true
Unit=$SERVICE_NAME

[Install]
WantedBy=timers.target
TIMER_EOF

systemctl --user daemon-reload
systemctl --user enable "$TIMER_NAME" >/dev/null
systemctl --user restart "$TIMER_NAME"
log "Installed $TIMER_NAME (every 10 minutes). Log: $LOG_DIR/stale-prs.log"
log "Run now: systemctl --user start $SERVICE_NAME   Uninstall: ./scripts/uninstall-stale-prs.sh"
