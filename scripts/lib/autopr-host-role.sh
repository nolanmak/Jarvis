#!/usr/bin/env bash
# #3037 — which half of auto-ship this host runs.
#
#   ${XDG_CONFIG_HOME:-~/.config}/augmentagent/autopr-host-role
#
# One word, surrounding whitespace ignored:
#   combined     the daemon and the auto-ship worker on this host (today's
#                behaviour, and what an absent file means)
#   daemon-only  the daemon only; the worker is hosted on another machine
#   worker-only  the worker only (treated as combined until it gains meaning)
# Anything else fails closed: empty content, another word, a symlink, a
# non-regular file, a file not owned by this user, or more than 64 bytes.
#
# autopr_host_role prints the role, or prints nothing and returns 1. It reads
# the file on every call. The Rust reader is crates/augmentagent-cli/src/
# autopr_host_role.rs; keep the two in step.

autopr_host_role_file() { printf '%s/augmentagent/autopr-host-role\n' "${XDG_CONFIG_HOME:-$HOME/.config}"; }

autopr_host_role() {
  local file size value
  file=$(autopr_host_role_file)
  if [ -L "$file" ]; then return 1; fi
  if [ ! -e "$file" ]; then printf 'combined\n'; return 0; fi
  [ -f "$file" ] && [ -O "$file" ] || return 1
  size=$(wc -c < "$file" | tr -d '[:space:]') || return 1
  [ "$size" -le 64 ] 2>/dev/null || return 1
  # Command substitution drops NUL bytes; refuse them rather than join words.
  [ "$(tr -d '\000' < "$file" | wc -c | tr -d '[:space:]')" = "$size" ] || return 1
  value=$(cat "$file") || return 1
  value="${value#"${value%%[![:space:]]*}"}"
  value="${value%"${value##*[![:space:]]}"}"
  case "$value" in
    combined|daemon-only|worker-only) printf '%s\n' "$value" ;;
    *) return 1 ;;
  esac
}
