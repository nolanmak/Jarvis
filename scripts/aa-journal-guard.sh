#!/usr/bin/env bash
# PreToolUse hook for the wiki-ingest Claude CLI session (#1094).
#
# `wiki/journal/` is MACHINE-MANAGED: the deterministic ShadowNote mirror
# (#1010) writes every entry and its revision history there. The Capture
# ingest agent must extract durable facts to people/threads/about pages —
# it must never create or edit derived pages under journal/ (observed
# failure: a note's second morning block re-emitted as a fabricated
# next-day entry with created > updated).
#
# Protocol: one JSON hook event on stdin; emit a block decision on stdout.
# Exit 0 with no output = allow. Exit 2 = hook failure (treated as block).
#
# Required env: WIKI_ROOT (absolute path to the wiki directory).

set -euo pipefail
export LC_ALL=C

# #1078 — shared reserved-injection-name list, sourced so this guard and
# aa-wiki-scope-guard.sh cannot drift from each other or from the canonical
# PROTECTED_INJECTION_NAMES in codex_tools.rs.
GUARD_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=aa-wiki-protected-names.sh
source "$GUARD_DIR/aa-wiki-protected-names.sh"

if [[ -z "${WIKI_ROOT:-}" ]]; then
  echo "aa-journal-guard: WIKI_ROOT unset" >&2
  exit 2
fi
if ! WIKI_ROOT_ABS=$(readlink -f -- "$WIKI_ROOT" 2>/dev/null); then
  echo "aa-journal-guard: WIKI_ROOT does not resolve: $WIKI_ROOT" >&2
  exit 2
fi
if ! command -v jq >/dev/null 2>&1; then
  echo "aa-journal-guard: jq missing on PATH" >&2
  exit 2
fi

INPUT=$(cat)
TOOL=$(printf '%s' "$INPUT" | jq -r '.tool_name // empty')
case "$TOOL" in
  Write|Edit)
    CANDIDATE=$(printf '%s' "$INPUT" | jq -r '.tool_input.file_path // empty')
    ;;
  NotebookEdit)
    # NotebookEdit names its target `notebook_path`, not `file_path` (#1078).
    CANDIDATE=$(printf '%s' "$INPUT" | jq -r '.tool_input.notebook_path // empty')
    ;;
  *) exit 0 ;;
esac
[[ -z "$CANDIDATE" ]] && exit 0

if [[ "$CANDIDATE" = /* ]]; then
  ABS="$CANDIDATE"
else
  ABS="$PWD/$CANDIDATE"
fi
if RESOLVED=$(readlink -m -- "$ABS" 2>/dev/null); then
  ABS="$RESOLVED"
elif RESOLVED=$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$ABS" 2>/dev/null); then
  ABS="$RESOLVED"
else
  echo "aa-journal-guard: cannot canonicalize candidate" >&2
  exit 2
fi

# #1078 — the protected-name check below also runs against the REQUESTED path,
# before `readlink -m` collapses it. `readlink -m` follows symlinks, so a link
# whose own name is `CLAUDE.md` but which resolves to a benign page would slip
# past a resolved-path-only check. Comparing the pre-resolution name too closes
# that laundering: if the requested name OR the resolved name hits the reserved
# list, the write is denied. Relative candidates are already wiki-relative;
# absolute ones are made relative only when they land under the wiki root.
REQUESTED_REL=""
REQUESTED_ABS="$CANDIDATE"
if [[ "$(uname -s)" == Darwin && "$CANDIDATE" = /* ]]; then
  # Preserve all model-controlled components (including protected symlink
  # names), normalizing only the fixed OS prefix used by the canonical root.
  for SYSTEM_ALIAS in /var /tmp /etc; do
    if [[ "$REQUESTED_ABS" == "$SYSTEM_ALIAS"/* ]] \
       && [[ "$(readlink -f -- "$SYSTEM_ALIAS" 2>/dev/null)" == "/private$SYSTEM_ALIAS" ]]; then
      REQUESTED_ABS="/private$REQUESTED_ABS"
      break
    fi
  done
fi
if [[ "$CANDIDATE" = /* ]]; then
  if [[ "$REQUESTED_ABS" == "$WIKI_ROOT_ABS"/* ]]; then
    REQUESTED_REL="${REQUESTED_ABS#"$WIKI_ROOT_ABS"/}"
  fi
else
  REQUESTED_REL="$CANDIDATE"
fi

# #1078 — every write must land inside the wiki. The ingest CLI used to
# inherit the daemon's cwd (the repo checkout, which holds the repo's own
# CLAUDE.md) and acceptEdits auto-approves writes there, so a content-steered
# ingest call could edit `<repo>/CLAUDE.md` — a file every wiki call loads by
# walking up from cwd. ingest_opts now pins cwd to the wiki root, and this
# guard denies anything outside it regardless, so a stale preset cannot reopen
# the hole. Compared with a trailing slash so `/wiki-evil` never matches `/wiki`.
if [[ "$ABS" != "$WIKI_ROOT_ABS"/* ]]; then
  REASON="Refusing to write outside the wiki root ($WIKI_ROOT_ABS). Ingest may only create or edit wiki pages; a write elsewhere (e.g. a CLAUDE.md the next call would load as instructions) is a persistent injection vector (#1078). Tool=$TOOL path=$ABS"
  jq -n --arg r "$REASON" \
    '{decision:"block", reason:$r, hookSpecificOutput:{hookEventName:"PreToolUse", permissionDecision:"deny", permissionDecisionReason:$r}}'
  exit 0
fi

# #1078 — deny writes to instruction/config files Claude Code or Codex
# auto-load (CLAUDE.md, CLAUDE.local.md, .claude, .mcp.json, AGENTS.md). One
# planted here would steer every later wiki call and survive in the private
# mirror. Checked relative to the wiki root so the root's own components cannot
# false-positive; shares the reserved list with aa-wiki-scope-guard.sh.
if aa_path_has_protected_injection_name "$REQUESTED_REL" \
   || aa_path_has_protected_injection_name "${ABS#"$WIKI_ROOT_ABS"/}"; then
  REASON="Refusing to write an instruction/config file Claude Code or Codex auto-loads (CLAUDE.md, CLAUDE.local.md, .claude, .mcp.json, AGENTS.md). A file planted here persists as instructions into every later wiki call and through the mirror (#1078). Tool=$TOOL path=$ABS"
  jq -n --arg r "$REASON" \
    '{decision:"block", reason:$r, hookSpecificOutput:{hookEventName:"PreToolUse", permissionDecision:"deny", permissionDecisionReason:$r}}'
  exit 0
fi

if [[ "$ABS" == "$WIKI_ROOT_ABS/journal" || "$ABS" == "$WIKI_ROOT_ABS/journal/"* ]]; then
  REASON="journal/ is machine-managed (the deterministic ShadowNote mirror). Do not create or edit pages under journal/ — record durable facts on people/threads/about pages and cite the shadownote:<id>:<version> messageId instead. Tool=$TOOL path=$ABS"
  jq -n --arg r "$REASON" \
    '{decision:"block", reason:$r, hookSpecificOutput:{hookEventName:"PreToolUse", permissionDecision:"deny", permissionDecisionReason:$r}}'
  exit 0
fi
if [[ "${AUGMENTAGENT_INGEST_BULK_MAIL:-}" == "1" ]] \
   && [[ "$ABS" == "$WIKI_ROOT_ABS/people" || "$ABS" == "$WIKI_ROOT_ABS/people/"* ]]; then
  REASON="Bulk email cannot write person pages. Record substantive organization facts in orgs/."
  jq -n --arg r "$REASON" \
    '{decision:"block", reason:$r, hookSpecificOutput:{hookEventName:"PreToolUse", permissionDecision:"deny", permissionDecisionReason:$r}}'
fi
exit 0
