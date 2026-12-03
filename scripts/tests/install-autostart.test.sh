#!/usr/bin/env bash
# #902 — the daemon's systemd unit must carry resource limits.
#
# On 2026-08-31 augmentagent.service fanned out ~300 `claude -p` children
# (#897). With MemoryMax=infinity the *kernel's* OOM killer picked victims
# across the whole login session — Chrome, the owner's Claude Code, dbus,
# then the X server — before it reached the daemon. A cgroup ceiling
# confines that kill to the unit. The 1024 soft fd limit is what happened to
# stop the fan-out at ~297; it must be an explicit number, and TasksMax must
# stop a fork storm well before the kernel does.
#
# Drives the real installers against a throwaway HOME with `systemctl` /
# `loginctl` stubbed, so no live unit is ever touched.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n     %s\n' "$1" "${2:-}"; }

# A fake repo the installers are happy with: they insist on an executable
# run-rs.sh and a release binary before writing anything.
make_case() {
  TMP=$(mktemp -d); export TMP
  mkdir -p "$TMP/repo/scripts/lib" "$TMP/repo/target/release" "$TMP/bin" "$TMP/home"
  cp "$REPO_ROOT/scripts/install-autostart.sh" "$REPO_ROOT/scripts/secure-release-executables.py" "$REPO_ROOT/scripts/configure-run-resources.sh" "$REPO_ROOT/scripts/install-tenant.sh" "$TMP/repo/scripts/"
  cp "$REPO_ROOT/scripts/lib/launchd-install.sh" "$TMP/repo/scripts/lib/"
  printf '# PDF installation is tested separately.\n' > "$TMP/repo/scripts/pdf-runtime.py"
  printf '#!/usr/bin/env bash\nexit 0\n' > "$TMP/repo/scripts/run-rs.sh"
  cat > "$TMP/repo/target/release/augmentagent" <<'STUB'
#!/usr/bin/env bash
if python3 -c 'import os,sys; sys.exit(0 if os.stat(sys.argv[1]).st_mode & 0o022 else 1)' "$0"; then
  touch "$TMP/unsafe-cli"
fi
exit 0
STUB
  cp "$TMP/repo/target/release/augmentagent" "$TMP/repo/target/release/augmentagent-mcp-memory"
  chmod +x "$TMP/repo/target/release/augmentagent-mcp-memory"
  printf '#!/usr/bin/env bash\nexit 0\n' > "$TMP/bin/systemctl"
  # The unit cases render the Linux branch on any host (#1079: CI runs macOS too).
  printf '#!/usr/bin/env bash\necho Linux\n' > "$TMP/bin/uname"
  printf '#!/usr/bin/env bash\necho Linger=yes\n' > "$TMP/bin/loginctl"
  for tool in node deno jq claude; do printf '#!/usr/bin/env bash\nexit 0\n' > "$TMP/bin/$tool"; done
  chmod +x "$TMP/repo/scripts/"*.sh "$TMP/repo/target/release/augmentagent" "$TMP/bin/"*
  UNIT="$TMP/home/.config/systemd/user/augmentagent.service"
  TENANT_UNIT="$TMP/home/.config/systemd/user/augmentagent-tenant-t1.service"
}

# run_installer <script> [args...] — env overrides come from the caller.
run_installer() {
  ( cd "$TMP/repo" \
    && PATH="$TMP/bin:$PATH" HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/home/.config" \
       XDG_STATE_HOME="$TMP/home/.local/state" USER="${USER:-tester}" \
       "./scripts/$@" >"$TMP/install.out" 2>&1 )
}

has_line() { grep -qx -- "$2" "$1"; }

expect_directives() {
  local unit="$1" label="$2"
  for d in "MemoryHigh=8G" "MemoryMax=10G" "MemorySwapMax=0" "TasksMax=2048" "LimitNOFILE=4096" "OOMPolicy=continue"; do
    if has_line "$unit" "$d"; then ok "$label renders $d"; else bad "$label renders $d" "missing from $unit"; fi
  done
}

echo "install-autostart.sh unit resource limits (#902):"

# --- defaults -------------------------------------------------------------
make_case
chmod 775 "$TMP/repo/target/release/augmentagent" "$TMP/repo/target/release/augmentagent-mcp-memory"
if run_installer install-autostart.sh; then ok "installer runs against a throwaway HOME"
else bad "installer runs against a throwaway HOME" "$(tail -3 "$TMP/install.out")"; fi
if [ ! -e "$TMP/unsafe-cli" ]; then ok "installer secures cached executables before its CLI preflight"
else bad "installer secures cached executables before its CLI preflight"; fi
[ -s "$UNIT" ] && ok "renders the unit" || bad "renders the unit" "no file at $UNIT"
expect_directives "$UNIT" "daemon unit"
for d in "CPUQuota=400%"; do
  has_line "$UNIT" "$d" && ok "daemon renders $d" || bad "daemon renders $d" "missing directive"
done
for d in "DelegateSubgroup=daemon" "Environment=AUGMENTAGENT_RUN_RESOURCES=1"; do
  if has_line "$UNIT" "$d"; then bad "unsupported base unit omits $d"; else ok "unsupported base unit omits $d"; fi
done
has_line "$UNIT" "Restart=on-failure" && ok "keeps the existing Restart policy" \
  || bad "keeps the existing Restart policy" "Restart=on-failure gone"
# The limits belong to [Service], not [Unit]/[Install].
awk '/^\[Service\]/{s=1;next} /^\[/{s=0} s && /^MemoryMax=/{found=1} END{exit !found}' "$UNIT" \
  && ok "limits live in the [Service] section" || bad "limits live in the [Service] section" "MemoryMax not under [Service]"

if command -v systemd-analyze >/dev/null 2>&1; then
  VERIFY_OUT=$(systemd-analyze --user verify "$UNIT" 2>&1); rc=$?
  [ "$rc" -eq 0 ] && ok "systemd-analyze verify accepts the rendered unit" \
    || bad "systemd-analyze verify accepts the rendered unit" "exit $rc: $VERIFY_OUT"
  # verify only *warns* on an unparseable value; treat that as a failure too.
  if printf '%s\n' "$VERIFY_OUT" | grep -F "$(basename "$UNIT")" | grep -qiE "failed to parse|unknown key"; then
    bad "every rendered directive parses" "$(printf '%s\n' "$VERIFY_OUT" | grep -F "$(basename "$UNIT")")"
  else
    ok "every rendered directive parses"
  fi
else
  printf '  skip systemd-analyze not installed; verify step skipped\n'
fi
rm -rf "$TMP"

# --- overrides ------------------------------------------------------------
make_case
( export AUGMENTAGENT_UNIT_MEMORY_HIGH=9G AUGMENTAGENT_UNIT_MEMORY_MAX=12G \
         AUGMENTAGENT_UNIT_TASKS_MAX=1024 AUGMENTAGENT_UNIT_NOFILE=8192
  run_installer install-autostart.sh )
for d in "MemoryHigh=9G" "MemoryMax=12G" "TasksMax=1024" "LimitNOFILE=8192"; do
  has_line "$UNIT" "$d" && ok "override renders $d" || bad "override renders $d" "not found in $UNIT"
done
has_line "$UNIT" "MemoryMax=10G" && bad "override replaces the default (no duplicate MemoryMax)" "default still present" \
  || ok "override replaces the default (no duplicate MemoryMax)"
rm -rf "$TMP"

# --- dry-run override (#1079) ------------------------------------------------
make_case
run_installer install-autostart.sh
has_line "$UNIT" "ExecStart=$TMP/repo/scripts/run-rs.sh --wiki-dir ./wiki serve --dry-run false" \
  && ok "default unit still serves live (--dry-run false)" \
  || bad "default unit still serves live (--dry-run false)" "$(grep ExecStart "$UNIT")"
rm -rf "$TMP"
make_case
( export AUGMENTAGENT_AUTOSTART_DRY_RUN=true; run_installer install-autostart.sh )
has_line "$UNIT" "ExecStart=$TMP/repo/scripts/run-rs.sh --wiki-dir ./wiki serve --dry-run true" \
  && ok "AUGMENTAGENT_AUTOSTART_DRY_RUN=true renders --dry-run true" \
  || bad "AUGMENTAGENT_AUTOSTART_DRY_RUN=true renders --dry-run true" "$(grep ExecStart "$UNIT")"
rm -rf "$TMP"
make_case
( export AUGMENTAGENT_AUTOSTART_DRY_RUN=maybe; run_installer install-autostart.sh ) \
  && bad "rejects a dry-run value that is not true/false" "installer exited 0" \
  || ok "rejects a dry-run value that is not true/false"
rm -rf "$TMP"

# --- macOS launchd agent (#1079) ---------------------------------------------
echo "install-autostart.sh launchd plist (#1079):"
make_case
printf '#!/usr/bin/env bash\necho Darwin\n' > "$TMP/bin/uname"
printf '#!/usr/bin/env bash\necho "$*" >> "%s/launchctl.calls"\n[ "$1" = print ] && exit 113\nexit 0\n' "$TMP" > "$TMP/bin/launchctl"
chmod +x "$TMP/bin/uname" "$TMP/bin/launchctl"
PLIST="$TMP/home/Library/LaunchAgents/com.nolanmak.augmentagent.plist"
if ( export AUGMENTAGENT_AUTOSTART_DRY_RUN=true; run_installer install-autostart.sh ); then
  ok "installer runs on (stubbed) Darwin"
else
  bad "installer runs on (stubbed) Darwin" "$(tail -3 "$TMP/install.out")"
fi
[ -s "$PLIST" ] && ok "renders the launchd plist" || bad "renders the launchd plist" "no file at $PLIST"
grep -q "<string>$TMP/home/.local/state/augmentagent/stderr.log</string>" "$PLIST" \
  && ok "plist logs to the shared state dir (autopr-health reads it there)" \
  || bad "plist logs to the shared state dir (autopr-health reads it there)" "$(grep -A1 StandardErrorPath "$PLIST")"
awk '/<string>--dry-run<\/string>/{getline; print; exit}' "$PLIST" | grep -q '<string>true</string>' \
  && ok "plist carries the dry-run override" || bad "plist carries the dry-run override" "not true"
grep -q "^bootstrap gui/" "$TMP/launchctl.calls" && ok "bootstraps the agent" \
  || bad "bootstraps the agent" "calls: $(cat "$TMP/launchctl.calls" 2>/dev/null)"
if command -v plutil >/dev/null 2>&1; then
  plutil -lint "$PLIST" >/dev/null 2>&1 && ok "plutil -lint accepts the plist" \
    || bad "plutil -lint accepts the plist" "$(plutil -lint "$PLIST" 2>&1)"
else
  printf '  skip plutil not installed; lint step skipped\n'
fi
rm -rf "$TMP"

# --- Slack surface settings (#1299) ------------------------------------------
# The Slack surface runs inside serve: no extra unit or job. Its settings
# (AUGMENTAGENT_SLACK_INTERACTIVE, …) come from the checkout's .env, which
# serve loads from its working directory, so the service definition must
# point its working directory at the checkout and carry no Slack setting or
# token of its own.
echo "install-autostart.sh Slack settings come from the checkout .env (#1299):"
make_case
run_installer install-autostart.sh
has_line "$UNIT" "WorkingDirectory=$TMP/repo" \
  && ok "unit runs serve from the checkout (reads its .env)" \
  || bad "unit runs serve from the checkout (reads its .env)" "$(grep WorkingDirectory "$UNIT")"
grep -qi slack "$UNIT" && bad "unit carries no Slack setting or token" "$(grep -i slack "$UNIT")" \
  || ok "unit carries no Slack setting or token"
rm -rf "$TMP"
make_case
printf '#!/usr/bin/env bash\necho Darwin\n' > "$TMP/bin/uname"
printf '#!/usr/bin/env bash\n[ "$1" = print ] && exit 113\nexit 0\n' > "$TMP/bin/launchctl"
chmod +x "$TMP/bin/uname" "$TMP/bin/launchctl"
PLIST="$TMP/home/Library/LaunchAgents/com.nolanmak.augmentagent.plist"
run_installer install-autostart.sh
awk '/<key>WorkingDirectory<\/key>/{getline; print; exit}' "$PLIST" | grep -qF "<string>$TMP/repo</string>" \
  && ok "plist runs serve from the checkout (reads its .env)" \
  || bad "plist runs serve from the checkout (reads its .env)" "$(grep -A1 WorkingDirectory "$PLIST")"
grep -qi slack "$PLIST" && bad "plist carries no Slack setting or token" "$(grep -i slack "$PLIST")" \
  || ok "plist carries no Slack setting or token"
rm -rf "$TMP"

# --- phone settings survive service reinstallation (#1496) -------------------
# Phone runs inside serve. Service installation must neither copy private phone
# settings into the public unit/plist nor replace the checkout's durable state.
for platform in Linux Darwin; do
  make_case
  printf '#!/usr/bin/env bash\necho %s\n' "$platform" > "$TMP/bin/uname"
  printf '#!/usr/bin/env bash\n[ "$1" = print ] && exit 113\nexit 0\n' > "$TMP/bin/launchctl"
  chmod +x "$TMP/bin/launchctl"
  cat > "$TMP/repo/.env" <<'PHONE_ENV'
AUGMENTAGENT_PHONE_ENABLED=1
TWILIO_AUTH_TOKEN=synthetic-installer-secret
AUGMENTAGENT_PHONE_PUBLIC_URL=https://phone.example.test
PHONE_ENV
  chmod 600 "$TMP/repo/.env"
  cp "$TMP/repo/.env" "$TMP/expected.env"
  mkdir -p "$TMP/repo/data"
  printf 'synthetic durable state sentinel\n' > "$TMP/repo/data/augmentagent.db"
  cp "$TMP/repo/data/augmentagent.db" "$TMP/expected.db"
  for phase in fresh reinstall; do
    if run_installer install-autostart.sh; then
      ok "$platform phone $phase installer succeeds"
    else
      bad "$platform phone $phase installer succeeds" "$(tail -3 "$TMP/install.out")"
    fi
    cmp -s "$TMP/expected.env" "$TMP/repo/.env" \
      && ok "$platform $phase preserves private phone configuration" \
      || bad "$platform $phase preserves private phone configuration"
    cmp -s "$TMP/expected.db" "$TMP/repo/data/augmentagent.db" \
      && ok "$platform $phase leaves durable state untouched" \
      || bad "$platform $phase leaves durable state untouched"
    service_file="$UNIT"
    [ "$platform" = Darwin ] && service_file="$TMP/home/Library/LaunchAgents/com.nolanmak.augmentagent.plist"
    if grep -qiE 'synthetic-installer-secret|TWILIO_|AUGMENTAGENT_PHONE_' "$service_file"; then
      bad "$platform $phase keeps phone settings out of service definition"
    else
      ok "$platform $phase keeps phone settings out of service definition"
    fi
    python3 - "$TMP/repo/.env" <<'MODE_CHECK'
import os, stat, sys
assert stat.S_IMODE(os.stat(sys.argv[1]).st_mode) == 0o600
MODE_CHECK
    [ "$?" -eq 0 ] && ok "$platform $phase retains private config permissions" \
      || bad "$platform $phase retains private config permissions"
  done
  rm -rf "$TMP"
done

# --- phone listener held by a socket unit across restarts ---------------------
# Twilio webhooks hit the phone listener. A plain bind leaves the port closed
# for the ~2 s of every daemon restart, so a call arriving mid-deploy is
# refused. With phone enabled, augmentagent-phone.socket owns the port and
# passes it to serve (augmentagent-sd-listen adopts it); connections queue in
# the kernel backlog during the restart instead of failing.
echo "install-autostart.sh phone socket unit:"
SOCKET_NAME="augmentagent-phone.socket"
# Each case sets these itself; the environment wins over .env, so a CI job
# that exports AUGMENTAGENT_PHONE_ENABLED=0 must not leak into the cases.
unset AUGMENTAGENT_PHONE_ENABLED AUGMENTAGENT_PHONE_BIND
phone_case() {  # phone_case <.env body>
  make_case
  printf '#!/usr/bin/env bash\necho "$*" >> "%s/systemctl.calls"\nexit 0\n' "$TMP" > "$TMP/bin/systemctl"
  chmod +x "$TMP/bin/systemctl"
  printf '%s\n' "$1" > "$TMP/repo/.env"
  SOCKET="$TMP/home/.config/systemd/user/$SOCKET_NAME"
}
in_section() {  # in_section <file> <section> <line>
  awk -v sec="[$2]" -v want="$3" '$0==sec{s=1;next} /^\[/{s=0} s && $0==want{f=1} END{exit !f}' "$1"
}

phone_case "AUGMENTAGENT_PHONE_ENABLED=1"
run_installer install-autostart.sh || bad "phone-enabled install succeeds" "$(tail -3 "$TMP/install.out")"
[ -s "$SOCKET" ] && ok "phone enabled renders $SOCKET_NAME" || bad "phone enabled renders $SOCKET_NAME" "no file at $SOCKET"
in_section "$SOCKET" Socket "ListenStream=127.0.0.1:8878" && ok "socket listens on the default phone bind" \
  || bad "socket listens on the default phone bind" "$(cat "$SOCKET" 2>/dev/null)"
in_section "$SOCKET" Socket "Service=augmentagent.service" && ok "socket hands its port to the daemon" \
  || bad "socket hands its port to the daemon"
in_section "$UNIT" Service "Sockets=$SOCKET_NAME" && ok "daemon receives the phone socket" \
  || bad "daemon receives the phone socket" "$(grep -n Sockets "$UNIT")"
in_section "$UNIT" Unit "Wants=network-online.target $SOCKET_NAME" && in_section "$UNIT" Unit "After=network-online.target $SOCKET_NAME" \
  && ok "daemon starts after its socket" || bad "daemon starts after its socket" "$(sed -n '/^\[Unit\]/,/^\[Service\]/p' "$UNIT")"
grep -qx -- "--user enable $SOCKET_NAME" "$TMP/systemctl.calls" && ok "socket unit is enabled" \
  || bad "socket unit is enabled" "$(cat "$TMP/systemctl.calls")"
# The port must be free when the socket binds it: enable only, then the
# daemon restart (stop, then start pulling the socket in) brings it up.
grep -q -- "start $SOCKET_NAME\|enable --now $SOCKET_NAME" "$TMP/systemctl.calls" \
  && bad "socket is not started while the old daemon still holds the port" "$(cat "$TMP/systemctl.calls")" \
  || ok "socket is not started while the old daemon still holds the port"
grep -qiE 'TWILIO_|AUGMENTAGENT_PHONE_' "$SOCKET" && bad "socket unit carries no phone settings" \
  || ok "socket unit carries no phone settings"
if command -v systemd-analyze >/dev/null 2>&1; then
  VERIFY_OUT=$(cd "$TMP/home/.config/systemd/user" && systemd-analyze --user verify "$SOCKET" "$UNIT" 2>&1); rc=$?
  # Only our two files count: verify also loads the host's other user units.
  { [ "$rc" -eq 0 ] && ! printf '%s\n' "$VERIFY_OUT" | grep -E "$SOCKET_NAME|augmentagent\.service" | grep -qiE "failed to parse|unknown key"; } \
    && ok "systemd-analyze verify accepts the socket + daemon pair" \
    || bad "systemd-analyze verify accepts the socket + daemon pair" "exit $rc: $VERIFY_OUT"
fi
rm -rf "$TMP"

phone_case "$(printf 'AUGMENTAGENT_PHONE_ENABLED=1\nAUGMENTAGENT_PHONE_BIND=127.0.0.1:9911')"
run_installer install-autostart.sh
in_section "$SOCKET" Socket "ListenStream=127.0.0.1:9911" && ok "socket follows AUGMENTAGENT_PHONE_BIND" \
  || bad "socket follows AUGMENTAGENT_PHONE_BIND" "$(cat "$SOCKET" 2>/dev/null)"
rm -rf "$TMP"

# serve refuses a non-loopback phone bind; never hold a public port for it.
phone_case "$(printf 'AUGMENTAGENT_PHONE_ENABLED=1\nAUGMENTAGENT_PHONE_BIND=0.0.0.0:8878')"
run_installer install-autostart.sh || bad "non-loopback bind still installs the daemon" "$(tail -3 "$TMP/install.out")"
[ ! -e "$SOCKET" ] && ! grep -q "^Sockets=" "$UNIT" && ok "non-loopback bind gets no socket unit" \
  || bad "non-loopback bind gets no socket unit"
rm -rf "$TMP"

for body in "" "AUGMENTAGENT_PHONE_ENABLED=0"; do
  phone_case "$body"
  # A socket left behind by an earlier phone-enabled install is retired.
  mkdir -p "$(dirname "$SOCKET")"; printf '[Socket]\nListenStream=127.0.0.1:8878\n' > "$SOCKET"
  run_installer install-autostart.sh || bad "phone-disabled install succeeds ($body)" "$(tail -3 "$TMP/install.out")"
  [ ! -e "$SOCKET" ] && ok "phone disabled (${body:-unset}) retires the socket unit" \
    || bad "phone disabled (${body:-unset}) retires the socket unit"
  grep -q "^Sockets=\|$SOCKET_NAME" "$UNIT" && bad "phone disabled (${body:-unset}) daemon has no socket" "$(grep -n "$SOCKET_NAME" "$UNIT")" \
    || ok "phone disabled (${body:-unset}) daemon has no socket"
  grep -qx -- "--user disable --now $SOCKET_NAME" "$TMP/systemctl.calls" && ok "phone disabled (${body:-unset}) stops the old socket" \
    || bad "phone disabled (${body:-unset}) stops the old socket" "$(cat "$TMP/systemctl.calls")"
  rm -rf "$TMP"
done

# The process environment wins over the checkout .env, as for serve itself.
phone_case "AUGMENTAGENT_PHONE_ENABLED=0"
( export AUGMENTAGENT_PHONE_ENABLED=1; run_installer install-autostart.sh )
[ -s "$SOCKET" ] && ok "environment AUGMENTAGENT_PHONE_ENABLED=1 overrides .env" \
  || bad "environment AUGMENTAGENT_PHONE_ENABLED=1 overrides .env"
rm -rf "$TMP"

# --- tenant unit ------------------------------------------------------------
echo "install-tenant.sh unit resource limits (#902):"
make_case
if run_installer install-tenant.sh t1; then ok "tenant installer runs against a throwaway HOME"
else bad "tenant installer runs against a throwaway HOME" "$(tail -3 "$TMP/install.out")"; fi
[ -s "$TENANT_UNIT" ] && ok "renders the tenant unit" || bad "renders the tenant unit" "no file at $TENANT_UNIT"
expect_directives "$TENANT_UNIT" "tenant unit"
rm -rf "$TMP"

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
