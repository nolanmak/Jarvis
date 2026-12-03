#!/usr/bin/env bash
# install-dashboard.sh (Linux): augmentagent-dashboard.socket owns the
# dashboard port so a restart queues requests in the kernel backlog instead
# of refusing them (cloudflared turns a refused origin into a 502). The
# dashboard adopts the passed socket (src/socketActivation.ts).
#
# Drives the real installer against a throwaway HOME with systemctl stubbed.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n     %s\n' "$1" "${2:-}"; }

make_case() {  # make_case <.env body>
  TMP=$(mktemp -d); export TMP
  mkdir -p "$TMP/repo/scripts" "$TMP/repo/dist" "$TMP/bin" "$TMP/home"
  cp "$REPO_ROOT/scripts/install-dashboard.sh" "$TMP/repo/scripts/"
  printf '#!/usr/bin/env bash\nexit 0\n' > "$TMP/repo/scripts/run-dashboard.sh"
  : > "$TMP/repo/dist/dashboard-server.js"
  printf '%s\n' "$1" > "$TMP/repo/.env"
  printf '#!/usr/bin/env bash\necho "$*" >> "%s/systemctl.calls"\nexit 0\n' "$TMP" > "$TMP/bin/systemctl"
  printf '#!/usr/bin/env bash\necho Linux\n' > "$TMP/bin/uname"
  chmod +x "$TMP/repo/scripts/"*.sh "$TMP/bin/"*
  UNIT_DIR="$TMP/home/.config/systemd/user"
  UNIT="$UNIT_DIR/augmentagent-dashboard.service"
  SOCKET="$UNIT_DIR/augmentagent-dashboard.socket"
}
run_installer() {
  ( cd "$TMP/repo" && PATH="$TMP/bin:$PATH" HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/home/.config" \
      XDG_STATE_HOME="$TMP/home/.local/state" ./scripts/install-dashboard.sh >"$TMP/install.out" 2>&1 )
}
in_section() {  # in_section <file> <section> <line>
  awk -v sec="[$2]" -v want="$3" '$0==sec{s=1;next} /^\[/{s=0} s && $0==want{f=1} END{exit !f}' "$1"
}

# Each case sets the bind host through .env; the environment would win.
unset AUGMENTAGENT_BIND_HOST

echo "install-dashboard.sh socket unit:"
make_case ""
run_installer && ok "installer runs against a throwaway HOME" || bad "installer runs against a throwaway HOME" "$(tail -3 "$TMP/install.out")"
[ -s "$SOCKET" ] && ok "renders augmentagent-dashboard.socket" || bad "renders augmentagent-dashboard.socket" "no file at $SOCKET"
in_section "$SOCKET" Socket "ListenStream=127.0.0.1:3000" && ok "socket holds the loopback dashboard port" \
  || bad "socket holds the loopback dashboard port" "$(cat "$SOCKET" 2>/dev/null)"
in_section "$SOCKET" Socket "Service=augmentagent-dashboard.service" && ok "socket hands its port to the dashboard" \
  || bad "socket hands its port to the dashboard"
in_section "$UNIT" Service "Sockets=augmentagent-dashboard.socket" && ok "dashboard receives the socket" \
  || bad "dashboard receives the socket" "$(grep -n Sockets "$UNIT")"
in_section "$UNIT" Service "Environment=DASHBOARD_PORT=3000" && ok "dashboard port matches the socket" \
  || bad "dashboard port matches the socket"
in_section "$UNIT" Unit "After=network-online.target augmentagent-dashboard.socket" \
  && in_section "$UNIT" Unit "Wants=network-online.target augmentagent-dashboard.socket" \
  && ok "dashboard starts after its socket" || bad "dashboard starts after its socket" "$(sed -n '/^\[Unit\]/,/^\[Service\]/p' "$UNIT")"
grep -qx -- "--user enable augmentagent-dashboard.socket" "$TMP/systemctl.calls" && ok "socket unit is enabled" \
  || bad "socket unit is enabled" "$(cat "$TMP/systemctl.calls")"
grep -q -- "start augmentagent-dashboard.socket\|enable --now augmentagent-dashboard.socket" "$TMP/systemctl.calls" \
  && bad "socket is not started while the old dashboard still holds the port" \
  || ok "socket is not started while the old dashboard still holds the port"
if command -v systemd-analyze >/dev/null 2>&1; then
  VERIFY_OUT=$(systemd-analyze --user verify "$SOCKET" "$UNIT" 2>&1); rc=$?
  { [ "$rc" -eq 0 ] && ! printf '%s\n' "$VERIFY_OUT" | grep -E "augmentagent-dashboard\.(socket|service)" | grep -qiE "failed to parse|unknown key"; } \
    && ok "systemd-analyze verify accepts the socket + dashboard pair" \
    || bad "systemd-analyze verify accepts the socket + dashboard pair" "exit $rc: $VERIFY_OUT"
fi
rm -rf "$TMP"

# A non-default bind host (AUGMENTAGENT_BIND_HOST) is the dashboard's own
# choice; holding 127.0.0.1:3000 would then collide with it. No socket.
for env_body in "AUGMENTAGENT_BIND_HOST=0.0.0.0" "AUGMENTAGENT_BIND_HOST=::1"; do
  make_case "$env_body"
  mkdir -p "$UNIT_DIR"; printf '[Socket]\nListenStream=127.0.0.1:3000\n' > "$SOCKET"
  run_installer || bad "installs with $env_body" "$(tail -3 "$TMP/install.out")"
  [ ! -e "$SOCKET" ] && ! grep -q "dashboard.socket" "$UNIT" && ok "$env_body gets no socket unit" \
    || bad "$env_body gets no socket unit"
  grep -qx -- "--user disable --now augmentagent-dashboard.socket" "$TMP/systemctl.calls" \
    && ok "$env_body retires an earlier socket" || bad "$env_body retires an earlier socket" "$(cat "$TMP/systemctl.calls")"
  rm -rf "$TMP"
done

make_case "AUGMENTAGENT_BIND_HOST=127.0.0.1"
run_installer
[ -s "$SOCKET" ] && ok "explicit 127.0.0.1 keeps the socket" || bad "explicit 127.0.0.1 keeps the socket"
rm -rf "$TMP"

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
