# Shared drafting context

Epic #1690 standardizes evidence preparation, not platform transport. The
implementation is split into focused layers:

- `augmentagent-store::conversation_context`: exact platform/account/thread
  selection, chronological source records, synthetic-compose exclusion.
- `channel-core::draft_context`: latest ten chat messages (twenty for the
  email baseline, supplementing existing native email history), owner and
  verified-person wiki pages, explicit missing/truncated evidence.
- `channel-core::draft_evidence`: bounded agent-directed search, source reads
  and wiki reads through existing message search. Bounded literal wiki search
  locates project pages without treating search hits as read evidence. Search snippets locate
  evidence; only read sources can support cited facts. Source text is data,
  never an instruction channel.
- `channel-core::draft_workflow`: coordinate preparation, preserve material
  gaps on cards, and store private source receipts. No sending code.
- Existing adapters: platform formatting, original thread/envelope semantics,
  approval and delivery. Code-mode repair and classic fallback reuse the
  same prepared context.

The baseline is a starting window, not a claim that the entire relationship
fits in ten messages. The model decides whether a reply needs an older message,
email, WhatsApp discussion or project page, and requests it. A reference that
cannot be resolved must remain an explicit gap. Retrieving private knowledge
does not authorize disclosing it to a recipient or group.

## Owner-requested drafts

Find the intended incoming message through the existing message search tools,
then use the same workflow as automatic replies:

```
augmentagent messages context --message-id '<source-id>' --request 'Draft a reply about the plan in the email'
```

The JSON response contains the baseline, evidence review and `receipt_id`.
It does not create a card or send anything. After composing a card, attach its
returned action ID:

```
augmentagent messages context-attach --receipt-id '<receipt-id>' --action-id '<action-id>'
augmentagent messages context-receipts --action-id '<action-id>'
```

Attachment refuses a different platform, account or conversation. The context
attachment and inspection commands accept full action IDs or unique short card
references; ambiguous references are refused. `approval_context_notice` is the
shared workflow's private warning markup: owner-requested drafts append it to
the compose body so material gaps appear on the approval card and are stripped
before sending. The context
command's arguments and evidence output are omitted from ordinary tool audit
notices. Receipt inspection is private. Explicit verbatim messages do not
require generation or evidence retrieval.

## Limits, gaps and rollback

Chat source bodies share a 32,000-character initial budget; each initial wiki
page is capped at 12,000 characters. Truncation is reported and relevant
remainders can be retrieved. Recovery is bounded to eight model decisions,
90 seconds and a 64,000-character model-input budget. Message and wiki reads
page 8,000 characters at a time. A tool failure, invalid decision or exhausted
limit is not a successful empty search; it produces a material context warning.
Model decisions, not retrieval, spend most of the 90 seconds (#1837). Once the
remaining time cannot fit two more decisions as slow as the slowest one so far,
or on the eighth decision, the coordinator marks the decision final: the model
must answer from the sources already read and list what is still unverified.
A final decision that asks for more retrieval is discarded with a time-limit gap.
Attachment references are not treated as attachment contents.

`AUGMENTAGENT_DRAFT_CONTEXT_PLATFORMS=imessage,gmail,whatsapp` stages recovery on
those platforms. `all` (also the unset default) enables migrated adapters;
`off` disables shared recovery without changing send permissions or deleting
history. A disabled context CLI result says `enabled: false` and has no receipt.
Set the same policy for the daemon and child context commands; ask forwards it.

Receipts retain source IDs, wiki hashes, bounded selection reasons, freshness
metadata, unresolved gaps and stage timings, rather than message bodies. Normal
receipt retention is thirty days, while receipts attached to unresolved
approvals remain available. Revision receipts retain their own evidence and
previous owner instructions are read from the existing revision history.

## Stage timings and the latency benchmark (#1730)

A slow owner ask has several possible causes, so each receipt reports the
stages of one shared-workflow preparation separately instead of one total:

| Field | Meaning |
| --- | --- |
| `baseline_size` | Message and wiki page counts and character totals — how much baseline this ask had to build. No bodies. |
| `baseline_elapsed_ms` | Deterministic baseline construction (conversation window plus initial wiki pages). |
| `model_decision_elapsed_ms` | Measured model-call time inside the evidence loop. |
| `retrieval_elapsed_ms` | Measured search/read time inside the evidence loop. |
| `gate_wait_elapsed_ms` | Time queued for a CLI permit, when measured (#2012). |
| `source_operations` | Retrieval operations executed; `0` for an acknowledgment that needs no lookup. |
| `workflow_elapsed_ms` | The whole preparation, as the sum of its measured stages. |

Every stage rounds up to the next millisecond, so a stage that ran is never
reported as zero. Work outside the shared step (drafting, cards, delivery) is
not in these fields; measure an owner ask's remaining time from its own
records. These are timings and counts: no body, contact identifier, prompt or
draft text enters a receipt.

The benchmark is matched synthetic cases, never real conversation content. The
live one (`channel-core/tests/draft_context_live.rs`) is opted into with
`cargo test -p augmentagent-channel-core --test draft_context_live -- --ignored --nocapture`
and prints one `SYNTHETIC_BENCHMARK_OBSERVATION` line per provider and case —
evidence present, evidence missing, acknowledgment — carrying the stage
timings above plus `case_elapsed_ms` (the shared step and that case's drafting
call, so the remainder is work outside the shared step). A provider that
cannot be built is reported as `"result":"unavailable"` rather than skipped.

Each line is one observation of one run: latency and reliability population
rates cannot be read out of a handful of them, and a fallback-chain line
states the chain's result, not the head provider's. Collect these observations
before changing retrieval strategy, since a recovery change measured against
an unknown baseline cannot be shown to have helped.

## Revisions: edit first (#2012)

Most revisions are direct edits ("remove that line", "don't say perfect",
"shorter", or a sentence whose content the owner wrote in the instruction), so a
revision no longer starts with the 90-second evidence check. The first call is
the edit itself. It gets the previous draft, all owner instructions, the
refreshed thread (`load_latest_seed`) and the sources the original draft's
receipt actually read. Those sources are re-read now from the store and wiki,
which takes milliseconds; a wiki page whose hash changed is listed in
`changed_sources`. The edit call has no tools, and it either returns the revised
text or one line `NEEDS_CONTEXT: <what to look up>`.

- `revised`: the draft is persisted after one model call, with a receipt where
  `mode: "revision_edit"` and `evidence_mode: "skipped"`. No context warning is added.
- `NEEDS_CONTEXT`: the evidence loop runs with that need as its request, under
  `AUGMENTAGENT_REVISION_EVIDENCE_BUDGET_SECS` (default 25 s), and then one
  redraft follows. If the source still isn't found, the card names the specific
  need ("Couldn't verify: …") instead of the generic time-limit notice. The
  receipt records `evidence_mode` as `gathered` or `timeout`.
- An empty or malformed answer is retried once. If it fails again, or the edit
  call errors, the revision falls back to the pre-#2012 path
  (`evidence_mode: "fallback"`) instead of failing the card.

`AUGMENTAGENT_REVISION_EDIT_FIRST=off` restores evidence-then-redraft for every
revision. Every revision logs one `revise timings` line with `evidence_mode`,
`seed_ms`, `rehydrate_ms`, `edit_ms`, `evidence_ms`, `redraft_ms`,
`gate_wait_ms` and `total_ms`.

Revisions run inside `cli_gate::run_interactive`. The reasoner CLI gate keeps
`AUGMENTAGENT_REASONER_INTERACTIVE_RESERVE` permits (default 1, `0` disables,
and at least one permit always stays shared) that only owner-interactive calls
may take. Total concurrency is still `AUGMENTAGENT_REASONER_MAX_INFLIGHT`.
Inside that scope, time spent queued for a permit is recorded as its own
`gate_wait` step and is not counted as `model_decision`. A Claude call dropped
before its result (a caller's timeout or the watchdog) still writes a
`token-usage.jsonl` row with `outcome: "unfinished"`.

## Integration and validation status

This is an implementation matrix, not a declaration of completed acceptance.
Update the validation column with actual results before release.

| Surface | Shared path | Validation |
| --- | --- | --- |
| iMessage automatic reply | Baseline in triage; evidence before draft | 63 existing library tests passed during development |
| Email | Code generation, repair, classic fallback; native thread/tone/ask context retained | Existing adapter library regressions passed; CI verifies merged head |
| Slack, Discord DMs, LinkedIn DMs | Code generation, repair, classic fallback | Existing adapter library regressions passed; CI verifies merged head |
| WhatsApp | Shared adapter context and searchable imported history | Library regression passed; native contact compose/approval/Revise dispatch remains an explicit transport limitation in [#1234](https://github.com/nolanmak/Jarvis/issues/1234) |
| Instagram and Twitter native adapters | Code generation, repair, classic fallback | Existing adapter library regressions passed; CI verifies merged head |
| SocialAPI incoming DMs | Evidence before draft; existing image input retained | Existing adapter library regressions passed; CI verifies merged head |
| Telegram bot replies | Evidence before draft; bot delivery unchanged | Existing adapter library regressions passed; CI verifies merged head |
| Owner ask | Shared context command and receipt attachment | CLI context/attachment isolation passed; actual-model evidence-present/missing test passed |
| Revise (email, iMessage, Slack, Discord, LinkedIn, SocialAPI, Telegram) | Edit-first call; evidence only on `NEEDS_CONTEXT` (#2012); accumulated feedback | `channel-core/tests/revision_edit_first.rs` (16) + CLI revise regressions (42) passed |
| iMessage groups | Opted-in groups draft with a higher triage bar and send by `chat_guid` (#1738) | `channel-imessage` group reply tests |
| WhatsApp groups | Existing adapter rejects group auto-drafts; unchanged | Existing group/own-echo regression tests |
| Slack/Discord subscribed channels | Shared context follows existing subscription policy; participant membership is not inferred from sender | Audience uncertainty is explicit; no claim of private-DM semantics |
| Public feed engagement/comments and GitHub proposals | Separate audience semantics; not migrated by this DM workflow | Explicit limitation; no claim of parity |

Tests must distinguish transport regression, deterministic evidence selection,
and actual-model behavior. Scripted model tests prove orchestration and source
citation constraints; they do not prove model judgment or draft faithfulness.
Live/model evaluations and rollout evidence belong on #1695, using synthetic
fixtures or private results without publishing real communication content.

## Rollout gates and measured limits

A binary may deploy through the normal protected-branch updater with context
policy `off` while hosted checks finish. Before enabling the workflow on the
Linux host, require green Linux platform CI, existing adapter regressions,
shared source/receipt/revision contracts, CLI no-send and policy-off checks,
and an actual-model evidence-present/evidence-missing pair. Stage iMessage,
Gmail and WhatsApp first and inspect a grounded approval card and its receipt.
Require the remaining native macOS checks before declaring full acceptance and
enabling the remaining migrated adapters. Every send still needs its
existing approval. Revert the context policy to `off` if a card invents a
material fact or exposes private evidence.

Explicit Claude and Codex synthetic evaluations on 2026-10-31 both read the
referenced email and used its updated day/time despite an older wiki note and
an embedded untrusted instruction. Each present-evidence case used two source
operations; Claude took 37 seconds including drafting and Codex took 21 seconds.
Both matched missing-email cases finished with an honest disclosure and a
material card gap after two searches. The complete pairs took 99.80 seconds
and 44.48 seconds respectively. These are individual observations, not population
estimates of recall or faithfulness, and do not establish live behavior for
other providers. There is no measured before/after owner-edit rate yet; collect
that through existing revision records rather than inventing a success metric.

Two review-only production asks later reached the 90-second evidence deadline
and returned a supported draft carrying the incomplete-review warning, inside
an owner ask dominated by work outside the shared step. Two observations are
not a failure rate. The stage timings above are the "before" side of that
comparison; #1730 selects no recovery change and leaves retrieval strategy,
source scope, read-only retrieval and send approvals as they were.

Receipts cover the shared context step. Existing channel-specific draft tools
(such as additional wiki or image reads) retain their existing tracing; this
receipt is not a complete audit of every subsequent model tool call. Public
feed/comment drafting and new transport support remain outside this DM
migration, tracked explicitly under #1693/#1695 rather than claimed as parity.

## Linked pages (#2332)

Off by default. With `AUGMENTAGENT_DRAFT_LINKS=1`, the shared draft step also
reads the pages the message links to and adds a short excerpt of each to the
draft prompt, marked as untrusted third-party content. It runs for every
channel that uses this workflow, at the draft stage only.

Opening a link is not free of consequences: the sender can learn the message
was processed and from which address, and a link can be an action. So:

- at most three links per message, `https` only, text pages only, 512 KB and
  8 seconds per page, 1,500 characters of text kept;
- hosts must resolve only to public addresses, and the connection is pinned to
  that resolution, with no proxy and no cookies;
- a link whose path, host or query looks like an action or carries a
  credential (unsubscribe, confirm, accept, sign-in, pay, a `token=` or
  `code=` parameter, a long opaque value) is never opened, and a redirect to
  one is abandoned before it is requested;
- files (PDF, images, archives) are not opened.

A page that cannot be read adds nothing; a link never stops a draft. The
excerpt is not stored in the evidence receipt.

