#!/bin/bash
# Register the Node dashboard as a user-level service so it runs alongside
# the Rust daemon. Provides the resume-upload UI at http://<host>:3000/resume
# and the dashboard at http://<host>:3000/dashboard (tailnet-accessible on
# Linux).
#
# Cross-platform: launchd plist on macOS, systemd user unit on Linux.
# Idempotent — re-running reloads with the current config.
#
# Usage: ./scripts/install-dashboard.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LABEL="com.nolanmak.augmentagent-dashboard"
UNIT_NAME="augmentagent-dashboard.service"

log() { printf '\033[1;36m[install-dashboard]\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31m[install-dashboard ERR]\033[0m %s\n' "$*" >&2; exit 1; }

[ -x "$REPO_ROOT/scripts/run-dashboard.sh" ] \
  || die "run-dashboard.sh not executable — run chmod +x scripts/*.sh"

# Make sure the TS has been built. node + npm may live under ~/.local/bin or
# /usr/bin/node depending on install method, so prefer PATH lookup.
if [ ! -f "$REPO_ROOT/dist/dashboard-server.js" ]; then
  if command -v npm >/dev/null 2>&1; then
    log "Building dashboard (dist/dashboard-server.js missing)"
    (cd "$REPO_ROOT" && npm install --production=false && npm run build) \
      || die "npm build failed"
  else
    die "npm not found and dist/ missing — install node + run 'npm install && npm run build'"
  fi
fi

install_macos() {
  source "$REPO_ROOT/scripts/lib/launchd-install.sh"
  local PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
  local LOG_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent-dashboard"  # #1079: same dir as Linux
  mkdir -p "$LOG_DIR"
  mkdir -p "$(dirname "$PLIST")"

  local LAUNCH_PATH
  LAUNCH_PATH="$(launchd_service_path node)"

  local REPO_ROOT_XML HOME_XML LOG_DIR_XML LAUNCH_PATH_XML
  REPO_ROOT_XML="$(launchd_xml_escape "$REPO_ROOT")"
  HOME_XML="$(launchd_xml_escape "$HOME")"
  LOG_DIR_XML="$(launchd_xml_escape "$LOG_DIR")"
  LAUNCH_PATH_XML="$(launchd_xml_escape "${LAUNCH_PATH:-}")"
  local CANDIDATE
  CANDIDATE="$(launchd_candidate "$PLIST")"
  log "Writing plist: $PLIST"
  cat > "$CANDIDATE" <<PLIST_EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$LABEL</string>

    <key>WorkingDirectory</key>
    <string>$REPO_ROOT_XML</string>

    <key>ProgramArguments</key>
    <array>
        <string>$REPO_ROOT_XML/scripts/run-dashboard.sh</string>
    </array>

    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>$LAUNCH_PATH_XML</string>
        <key>DASHBOARD_PORT</key>
        <string>3000</string>
        <key>AUGMENTAGENT_WIKI_DIR</key>
        <string>$REPO_ROOT_XML/wiki</string>
        <key>HOME</key>
        <string>$HOME_XML</string>
    </dict>

    <key>RunAtLoad</key>
    <true/>

    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
        <key>Crashed</key>
        <true/>
    </dict>

    <key>ThrottleInterval</key>
    <integer>10</integer>

    <key>StandardOutPath</key>
    <string>$LOG_DIR_XML/stdout.log</string>

    <key>StandardErrorPath</key>
    <string>$LOG_DIR_XML/stderr.log</string>
</dict>
</plist>
PLIST_EOF
  launchd_install "$LABEL" "$PLIST" "$CANDIDATE" true

  log "Installed."
  log "  Label:     $LABEL"
  log "  Plist:     $PLIST"
  log "  URL:       http://localhost:3000/resume"
  log "  Logs:      $LOG_DIR/"
}

# A dashboard setting as the dashboard sees it: the process environment, else
# the checkout's .env (dotenv does not override the environment).
dashboard_setting() {
  local key="$1"
  if [ -n "${!key+x}" ]; then printf '%s' "${!key}"; return 0; fi
  [ -r "$REPO_ROOT/.env" ] || return 0
  awk -v k="$key" '
    { sub(/^[ \t]*export[ \t]+/, "") }
    index($0, k "=") == 1 { v = substr($0, length(k) + 2) }
    END { sub(/[ \t\r]+$/, "", v); gsub(/^["\047]|["\047]$/, "", v); printf "%s", v }
  ' "$REPO_ROOT/.env"
}

install_linux() {
  local UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
  local UNIT="$UNIT_DIR/$UNIT_NAME"
  local LOG_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent-dashboard"
  mkdir -p "$UNIT_DIR" "$LOG_DIR"

  command -v systemctl >/dev/null 2>&1 \
    || die "systemctl not found — this installer needs systemd"

  local SERVICE_PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
  local DASHBOARD_PORT=3000

  # A socket unit owns the port so a dashboard restart queues requests in
  # the backlog instead of refusing them (src/socketActivation.ts adopts it).
  # Only for the default loopback bind: a custom AUGMENTAGENT_BIND_HOST is
  # bound by the dashboard itself and would collide with a held 127.0.0.1.
  local SOCKET_NAME="augmentagent-dashboard.socket"
  local SOCKET="$UNIT_DIR/$SOCKET_NAME"
  local UNIT_DEPS="network-online.target" SOCKETS_LINE="" USE_SOCKET=0
  case "$(dashboard_setting AUGMENTAGENT_BIND_HOST)" in
    ''|127.0.0.1) USE_SOCKET=1 ;;
  esac
  if [ "$USE_SOCKET" -eq 1 ]; then
    UNIT_DEPS="network-online.target $SOCKET_NAME"
    SOCKETS_LINE="Sockets=$SOCKET_NAME"
    log "Writing socket: $SOCKET"
    cat > "$SOCKET" <<SOCKET_EOF
[Unit]
Description=AugmentAgent dashboard listener (held across dashboard restarts)

[Socket]
ListenStream=127.0.0.1:$DASHBOARD_PORT
FileDescriptorName=dashboard
Service=$UNIT_NAME

[Install]
WantedBy=sockets.target
SOCKET_EOF
  elif [ -e "$SOCKET" ]; then
    log "Retiring $SOCKET_NAME (custom AUGMENTAGENT_BIND_HOST)"
    systemctl --user disable --now "$SOCKET_NAME" >/dev/null 2>&1 || true
    rm -f "$SOCKET"
  fi

  log "Writing unit: $UNIT"
  cat > "$UNIT" <<UNIT_EOF
[Unit]
Description=AugmentAgent dashboard (Node/Express)
After=$UNIT_DEPS
Wants=$UNIT_DEPS

[Service]
Type=simple
WorkingDirectory=$REPO_ROOT
ExecStart=$REPO_ROOT/scripts/run-dashboard.sh
$SOCKETS_LINE
Environment=PATH=$SERVICE_PATH
Environment=DASHBOARD_PORT=$DASHBOARD_PORT
Environment=AUGMENTAGENT_WIKI_DIR=$REPO_ROOT/wiki
Restart=on-failure
RestartSec=10
StandardOutput=append:$LOG_DIR/stdout.log
StandardError=append:$LOG_DIR/stderr.log

[Install]
WantedBy=default.target
UNIT_EOF

  log "Reloading systemd --user"
  systemctl --user daemon-reload

  log "Enabling + (re)starting $UNIT_NAME"
  systemctl --user enable "$UNIT_NAME" >/dev/null
  # Enable only: the running dashboard still holds the port. The restart
  # stops it first, then its start pulls the socket in on a free port.
  [ "$USE_SOCKET" -eq 0 ] || systemctl --user enable "$SOCKET_NAME" >/dev/null
  systemctl --user restart "$UNIT_NAME"

  log "Installed."
  log "  Unit:      $UNIT"
  log "  URL:       http://localhost:3000/resume  (tailnet: http://<this-host>:3000/resume)"
  log "  Logs:      $LOG_DIR/  (also: journalctl --user -u $UNIT_NAME -f)"
  log "  Status:    systemctl --user status $UNIT_NAME"
}

case "$(uname -s)" in
  Darwin) install_macos ;;
  Linux)  install_linux ;;
  *)      die "unsupported platform: $(uname -s)" ;;
esac
