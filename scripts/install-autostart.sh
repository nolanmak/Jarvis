#!/bin/bash
# Register the AugmentAgent Rust daemon as a user-level service so it:
#   - auto-starts on user login
#   - auto-restarts if it crashes
#   - survives terminal close
#
# Cross-platform: writes a launchd plist on macOS, or a systemd user unit
# on Linux. Idempotent — re-running reloads with the current config.
#
# Usage: ./scripts/install-autostart.sh
#
# Resource limits (#902, from the 2026-08-31 OOM post-mortem #897): the Linux
# unit carries MemoryHigh/MemoryMax/MemorySwapMax/TasksMax/LimitNOFILE/
# OOMPolicy so a runaway fan-out is contained INSIDE its own cgroup instead of
# the kernel's global OOM killer taking the desktop session down with it (that
# is what happened when ~300 `claude -p` children fanned out at once). With
# OOMPolicy=continue the kernel kills the offending child and the daemon keeps
# running — `kill` would turn one OOM'd child into a full daemon restart, the
# very restart storm #903 exists to prevent. MemoryHigh throttles the
# in-cgroup `cargo build` (self-improve gate) before MemoryMax bites; the
# ceilings leave a release build room (it peaks at several GB) while still
# leaving the desktop ~5 GB on a 15 GB laptop. Override per host at install:
#   AUGMENTAGENT_UNIT_MEMORY_HIGH (8G)  AUGMENTAGENT_UNIT_MEMORY_MAX (10G)
#   AUGMENTAGENT_UNIT_TASKS_MAX (2048)  AUGMENTAGENT_UNIT_NOFILE (4096)
#
# AUGMENTAGENT_AUTOSTART_DRY_RUN (false) — `serve --dry-run` value baked into
# the unit/plist. Set to `true` to register the service without it ever
# sending (#1079: how the launchd path is exercised on a fresh Mac).

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LABEL="com.nolanmak.augmentagent"
DRY_RUN="${AUGMENTAGENT_AUTOSTART_DRY_RUN:-false}"
case "$DRY_RUN" in
  true|false) ;;
  *) printf 'AUGMENTAGENT_AUTOSTART_DRY_RUN must be true or false (got: %s)\n' "$DRY_RUN" >&2; exit 1 ;;
esac

log() { printf '\033[1;36m[install-autostart]\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31m[install-autostart ERR]\033[0m %s\n' "$*" >&2; exit 1; }

[ -x "$REPO_ROOT/scripts/run-rs.sh" ] || die "run-rs.sh not executable — run chmod +x scripts/*.sh"
[ -x "$REPO_ROOT/target/release/augmentagent" ] \
  || die "release binary missing — run: cargo build --release -p augmentagent-cli"

python3 "$REPO_ROOT/scripts/secure-release-executables.py" "$REPO_ROOT/target/release" || die "release artifact validation failed"

python3 "$REPO_ROOT/scripts/pdf-runtime.py" || die "PDF runtime provisioning failed"

# Provision the auto-ship worker (the only auto-ship execution path, #2275)
# when this build has it, with the same dry-run setting as the daemon.
ensure_autopr_worker() {
  local worker_help=""
  worker_help=$("$REPO_ROOT/target/release/augmentagent" auto-pr-worker --help 2>/dev/null) || true
  case "$worker_help" in
    *'Usage: augmentagent auto-pr-worker'*)
      AUGMENTAGENT_AUTOSTART_DRY_RUN="$DRY_RUN" bash "$REPO_ROOT/scripts/ensure-autopr-worker.sh" ;;
  esac
}

install_macos() {
  source "$REPO_ROOT/scripts/lib/launchd-install.sh"
  local PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
  local LOG_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent"  # #1079: same dir as Linux
  mkdir -p "$LOG_DIR"
  mkdir -p "$(dirname "$PLIST")"

  # Build PATH that works for a graphical login (launchd inherits /usr/bin:/bin by default).
  # Include the usual suspects so `claude`, `cargo`, `node`, Homebrew, etc. are found.
  local REASONER_TOOLS LAUNCH_PATH
  REASONER_TOOLS="$(launchd_reasoner_tools "$REPO_ROOT")"
  LAUNCH_PATH="$(launchd_service_path node deno jq $REASONER_TOOLS)"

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
        <string>$REPO_ROOT_XML/scripts/run-rs.sh</string>
        <string>--wiki-dir</string>
        <string>./wiki</string>
        <string>serve</string>
        <string>--dry-run</string>
        <string>$DRY_RUN</string>
    </array>

    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>$LAUNCH_PATH_XML</string>
        <key>RUST_LOG</key>
        <string>info</string>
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
  # #2275 — auto-ship runs only in the worker. Register it after the daemon
  # restarted on this build, as the Linux path orders the worker unit.
  ensure_autopr_worker

  log "Installed."
  log "  Label:     $LABEL"
  log "  Worker:    com.nolanmak.augmentagent.autopr (auto-ship)"
  log "  Plist:     $PLIST"
  log "  Logs:      $LOG_DIR/"
  log "  Status:    launchctl print gui/$(id -u)/$LABEL | head -30"
  log "  Uninstall: ./scripts/uninstall-autostart.sh"
}

# A phone setting as serve sees it: the process environment, else the
# checkout's .env (serve loads .env without overriding the environment).
phone_setting() {
  local key="$1"
  if [ -n "${!key+x}" ]; then printf '%s' "${!key}"; return 0; fi
  [ -r "$REPO_ROOT/.env" ] || return 0
  awk -v k="$key" '
    { sub(/^[ \t]*export[ \t]+/, "") }
    index($0, k "=") == 1 { v = substr($0, length(k) + 2) }
    END { sub(/[ \t\r]+$/, "", v); gsub(/^["\047]|["\047]$/, "", v); printf "%s", v }
  ' "$REPO_ROOT/.env"
}

# The loopback address serve's phone listener binds, or nothing when phone is
# off or the bind is one serve refuses (it requires loopback, port != 0).
phone_listen_address() {
  [ "$(phone_setting AUGMENTAGENT_PHONE_ENABLED)" = 1 ] || return 0
  local bind port
  bind=$(phone_setting AUGMENTAGENT_PHONE_BIND)
  bind="${bind:-127.0.0.1:8878}"
  case "$bind" in
    127.*:*|\[::1\]:*) ;;
    *) log "NOTE: phone bind is not loopback; serve will refuse it, so no socket unit is installed"; return 0 ;;
  esac
  port="${bind##*:}"
  case "$port" in ''|*[!0-9]*) return 0 ;; esac
  [ "$port" -ge 1 ] && [ "$port" -le 65535 ] || return 0
  printf '%s' "$bind"
}

install_linux() {
  local UNIT_NAME="augmentagent.service"
  local UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
  local UNIT="$UNIT_DIR/$UNIT_NAME"
  local LOG_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent"
  mkdir -p "$UNIT_DIR" "$LOG_DIR"

  command -v systemctl >/dev/null 2>&1 \
    || die "systemctl not found — this installer needs systemd"

  # PATH a systemd --user service inherits is minimal; pre-seed the usual
  # spots so cargo/node/etc are findable from the script.
  local SERVICE_PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"

  # #902 — cgroup + rlimit ceilings (see the header). Overridable per host.
  local MEMORY_HIGH="${AUGMENTAGENT_UNIT_MEMORY_HIGH:-8G}"
  local MEMORY_MAX="${AUGMENTAGENT_UNIT_MEMORY_MAX:-10G}"
  local TASKS_MAX="${AUGMENTAGENT_UNIT_TASKS_MAX:-2048}"
  local NOFILE="${AUGMENTAGENT_UNIT_NOFILE:-4096}"

  # Phone: a socket unit owns the listener so a restart never refuses a
  # webhook (calls queue in the backlog; serve adopts the passed socket).
  local SOCKET_NAME="augmentagent-phone.socket"
  local SOCKET="$UNIT_DIR/$SOCKET_NAME"
  local PHONE_LISTEN UNIT_DEPS="network-online.target" SOCKETS_LINE=""
  PHONE_LISTEN=$(phone_listen_address)
  if [ -n "$PHONE_LISTEN" ]; then
    UNIT_DEPS="network-online.target $SOCKET_NAME"
    SOCKETS_LINE="Sockets=$SOCKET_NAME"
    log "Writing socket: $SOCKET"
    cat > "$SOCKET" <<SOCKET_EOF
[Unit]
Description=AugmentAgent phone listener (held across daemon restarts)

[Socket]
ListenStream=$PHONE_LISTEN
FileDescriptorName=phone
Service=$UNIT_NAME

[Install]
WantedBy=sockets.target
SOCKET_EOF
  elif [ -e "$SOCKET" ]; then
    log "Retiring $SOCKET_NAME (phone listener not enabled)"
    systemctl --user disable --now "$SOCKET_NAME" >/dev/null 2>&1 || true
    rm -f "$SOCKET"
  fi

  log "Writing unit: $UNIT"
  cat > "$UNIT" <<UNIT_EOF
[Unit]
Description=AugmentAgent Rust daemon
After=$UNIT_DEPS
Wants=$UNIT_DEPS

[Service]
Type=simple
WorkingDirectory=$REPO_ROOT
ExecStart=$REPO_ROOT/scripts/run-rs.sh --wiki-dir ./wiki serve --dry-run $DRY_RUN
$SOCKETS_LINE
Environment=PATH=$SERVICE_PATH
Environment=RUST_LOG=info
# Deft channel still inert until a token is stored via 'augmentagent deft login'
Environment=AUGMENTAGENT_DEFT_ENABLED=1
CPUQuota=${AUGMENTAGENT_UNIT_CPU_QUOTA:-400%}
Restart=on-failure
RestartSec=10
# #902 — die alone: a fan-out is killed inside this cgroup, not by the
# kernel's global OOM killer picking off the desktop session.
MemoryHigh=$MEMORY_HIGH
MemoryMax=$MEMORY_MAX
MemorySwapMax=0
TasksMax=$TASKS_MAX
LimitNOFILE=$NOFILE
OOMPolicy=continue
StandardOutput=append:$LOG_DIR/stdout.log
StandardError=append:$LOG_DIR/stderr.log

[Install]
WantedBy=default.target
UNIT_EOF

  log "Reloading systemd --user"
  systemctl --user daemon-reload

  resource_status=0
  AUGMENTAGENT_RESOURCE_UNIT="$UNIT_NAME" "$REPO_ROOT/scripts/configure-run-resources.sh" --install || resource_status=$?
  if [[ "$resource_status" -eq 3 ]]; then
    log "NOTE: per-run delegation unavailable; required Autoship stays disabled, unrelated service remains available."
  elif [[ "$resource_status" -ne 0 ]]; then
    log "Resource configuration failed; refusing to restart with an unverified policy."
    return 1
  fi
  ensure_autopr_worker

  log "Enabling + (re)starting $UNIT_NAME"
  systemctl --user enable "$UNIT_NAME" >/dev/null
  # Enable only: the running daemon still holds the port. The restart stops
  # it first, then its start pulls the socket in (Wants/After) on a free port.
  [ -z "$PHONE_LISTEN" ] || systemctl --user enable "$SOCKET_NAME" >/dev/null
  systemctl --user restart "$UNIT_NAME"

  if ! loginctl show-user "$USER" 2>/dev/null | grep -q "Linger=yes"; then
    log "NOTE: linger is OFF — daemon will only run while you're logged in."
    log "      To run it 24/7 even after logout: sudo loginctl enable-linger $USER"
  fi

  log "Installed."
  log "  Unit:      $UNIT"
  log "  Logs:      $LOG_DIR/  (also: journalctl --user -u $UNIT_NAME -f)"
  log "  Status:    systemctl --user status $UNIT_NAME"
  log "  Uninstall: ./scripts/uninstall-autostart.sh"
}

case "$(uname -s)" in
  Darwin) install_macos ;;
  Linux)  install_linux ;;
  *)      die "unsupported platform: $(uname -s)" ;;
esac
