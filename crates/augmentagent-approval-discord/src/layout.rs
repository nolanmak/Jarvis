//! Block-kit-ish layout for approval messages.
//!
//! Serenity's model builders are verbose; we build simple component collections
//! here so the broker stays readable.

use augmentagent_store::Email;
use serenity::all::{
    ActionRowComponent, ButtonStyle, CreateActionRow, CreateButton, CreateEmbed, CreateEmbedFooter,
    CreateInputText, CreateModal, CreateMessage, CreateSelectMenu, CreateSelectMenuKind,
    CreateSelectMenuOption, EditMessage, InputTextStyle,
};

use crate::custom_id::{CustomId, Verb};
use crate::presets::{MAX_REDRAFT_ITERATIONS, PRESETS};

const MAX_EMBED_DESCRIPTION: usize = 3800;
const SEPARATOR: &str = "\n\n— DRAFT —\n\n";

/// Names of the display-only envelope markers the card carries as trailing
/// `[name: value]` lines — `[to:]`/`[cc:]`/`[bcc:]` (#439/#473),
/// `[attachment:]` (#417), `[sends:]` (#502) and `[subject:]` (#652). Mirrors
/// the grammar the CLI's `strip_approval_envelope_markers` recognises, kept
/// local because the dep edge runs CLI→approval (as with [`label_for`]).
const ENVELOPE_MARKER_NAMES: [&str; 6] = ["to", "cc", "bcc", "subject", "attachment", "sends"];

/// The subset of [`ENVELOPE_MARKER_NAMES`] whose value is an address LIST, so
/// the only ones with recipient boundaries to preserve. `[subject:]`,
/// `[attachment:]` and `[sends:]` each carry one value, in which a comma is
/// just text.
const RECIPIENT_MARKER_NAMES: [&str; 3] = ["to", "cc", "bcc"];

/// Sentinel that fences the "needs your input" payload appended to the
/// persisted draft body by the email channel (#35 Phase 5). It is an HTML
/// comment so it never reaches a recipient even if a code path skipped the
/// strip, and its presence is the ONLY trigger for the card's needs-input
/// field + button. The off / shadow ask-resolve paths never emit it, so a
/// draft with no marker renders byte-identically to pre-#35.
///
/// Body format (one ask per line, between the open/close fences):
/// ```text
/// <!--aa:needs-input
/// share_doc|the Q4 board deck
/// intro|Sarah Chen
/// -->
/// ```
const NEEDS_INPUT_OPEN: &str = "<!--aa:needs-input\n";
const NEEDS_INPUT_CLOSE: &str = "\n-->";

/// One ask the resolver could not auto-fill, decoded from the draft marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsInput {
    /// Resolver-kind tag (`scheduling`, `share_doc`, …). Opaque to the card;
    /// only used to label the field row and key the modal.
    pub kind: String,
    /// The ask paraphrase, shown verbatim so the user knows what to supply.
    pub text: String,
}

/// Append the needs-input marker to a draft body for persistence. Called by
/// the email channel ONLY when live ask-resolve produced unresolved asks;
/// `asks` empty ⇒ the draft is returned unchanged (byte-identical path).
/// `(kind, text)` pairs are sanitized so the marker stays single-block and
/// round-trips through [`split_needs_input`].
pub fn append_needs_input_marker(draft: &str, asks: &[(String, String)]) -> String {
    if asks.is_empty() {
        return draft.to_string();
    }
    let mut out = String::with_capacity(draft.len() + 64 + asks.len() * 48);
    out.push_str(draft.trim_end());
    out.push_str("\n\n");
    out.push_str(NEEDS_INPUT_OPEN);
    for (kind, text) in asks {
        // `|` is the field delimiter and newlines end a record — strip both
        // from the payload so a pathological ask text can't break the frame.
        let k = sanitize_marker_field(kind);
        let t = sanitize_marker_field(text);
        out.push_str(&k);
        out.push('|');
        out.push_str(&t);
        out.push('\n');
    }
    // Trim the trailing record newline so CLOSE's leading `\n` is the only one.
    out.pop();
    out.push_str(NEEDS_INPUT_CLOSE);
    out
}

fn sanitize_marker_field(s: &str) -> String {
    s.replace(['|', '\n', '\r'], " ").trim().to_string()
}

/// Sentinel fencing the "assumed facts" payload the drafter appends when its
/// reply rests on material facts neither the thread nor the resolved context
/// established (#785). Same carrier discipline as the needs-input marker: an
/// HTML comment so it can never reach a recipient, card-only, and absent by
/// default — a draft with no fence renders byte-identically to pre-#785.
///
/// Body format (one assumed fact per line, between the fences):
/// ```text
/// <!--aa:assumes
/// you're free on the 14th - not verified against calendar
/// -->
/// ```
///
/// The lines are model-authored, so an inbound email could in principle steer
/// the drafter into emitting a bogus one. That is tolerable: the payload is a
/// read-only caution on the approval card and drives no action, so the worst
/// case is a warning the owner dismisses.
const ASSUMES_OPEN: &str = "<!--aa:assumes\n";
const ASSUMES_CLOSE: &str = "\n-->";
/// [`ASSUMES_OPEN`] without its newline — lets [`strip_assumes_for_send`]
/// catch a fence the model opened but never closed.
const ASSUMES_OPEN_PREFIX: &str = "<!--aa:assumes";

/// Cap on assumption lines carried by a card. Mirrors the limit stated in the
/// draft prompt so a runaway model can't flood the embed field.
const MAX_ASSUMES: usize = 5;

/// Append the assumed-facts marker to a draft body. `facts` empty (or all
/// blank) ⇒ the draft is returned unchanged, keeping the no-assumptions path
/// byte-identical. Newlines are stripped from each fact so the frame stays a
/// single block and round-trips through [`split_assumes`].
pub fn append_assumes_marker(draft: &str, facts: &[String]) -> String {
    let lines: Vec<String> = facts
        .iter()
        .map(|f| f.replace(['\n', '\r'], " ").trim().to_string())
        .filter(|f| !f.is_empty())
        .take(MAX_ASSUMES)
        .collect();
    if lines.is_empty() {
        return draft.to_string();
    }
    let mut out = String::with_capacity(draft.len() + 32 + lines.len() * 48);
    out.push_str(draft.trim_end());
    out.push_str("\n\n");
    out.push_str(ASSUMES_OPEN);
    out.push_str(&lines.join("\n"));
    out.push_str(ASSUMES_CLOSE);
    out
}

/// Sentinel fencing the register (casing) warning the delivery layer attaches
/// to a drafted DM whose sentence starts contradict the register the recipient
/// writes in (#2014). Same carrier discipline as [`ASSUMES_OPEN`]: an HTML
/// comment, card-only, absent by default, and scrubbed by
/// [`strip_assumes_for_send`] before anything ships. Advisory by construction
/// — it annotates the card and drives no decision, so a mismatch never
/// refuses the compose, the card or the send.
const REGISTER_OPEN: &str = "<!--aa:register\n";
const REGISTER_CLOSE: &str = "\n-->";
/// [`REGISTER_OPEN`] without its newline, so an unclosed fence is still
/// scrubbed from a body bound for a recipient.
const REGISTER_OPEN_PREFIX: &str = "<!--aa:register";

/// Attach the register warning to a draft body. An empty warning returns the
/// draft unchanged, keeping the matching-register path byte-identical. Append
/// this BEFORE any needs-input marker: [`split_needs_input`] truncates at its
/// own fence, so a register fence behind it would never render.
pub fn append_register_warning(draft: &str, warning: &str) -> String {
    let line = warning.replace(['\n', '\r'], " ").trim().to_string();
    if line.is_empty() {
        return draft.to_string();
    }
    format!("{}\n\n{REGISTER_OPEN}{line}{REGISTER_CLOSE}", draft.trim_end())
}

/// Split a persisted draft into the human-facing draft and the register
/// warning carried in its marker. No marker ⇒ `(draft, None)`. Splices the
/// fence out rather than truncating at it, like [`split_assumes`].
pub fn split_register(draft: &str) -> (String, Option<String>) {
    let Some(open_at) = draft.rfind(REGISTER_OPEN) else {
        return (draft.to_string(), None);
    };
    let after_open = open_at + REGISTER_OPEN.len();
    let Some(rel_close) = draft[after_open..].find(REGISTER_CLOSE) else {
        return (draft.to_string(), None);
    };
    let warning = draft[after_open..after_open + rel_close].trim();
    if warning.is_empty() {
        return (draft.to_string(), None);
    }
    let before = draft[..open_at].trim_end();
    let after = draft[after_open + rel_close + REGISTER_CLOSE.len()..].trim_start();
    let human = if after.is_empty() { before.to_string() } else { format!("{before}\n\n{after}") };
    (human, Some(warning.to_string()))
}

/// Split a persisted draft into the human-facing draft and the assumed facts
/// carried in its marker. No marker ⇒ `(draft, vec![])`. Tolerant: a malformed
/// marker is treated as absent, so a half-parsed HTML comment is never
/// rendered as a warning.
///
/// Unlike [`split_needs_input`], this SPLICES the fence out instead of
/// truncating at it. The fence can legitimately have text after it — the #629
/// `[to:]`/`[cc:]` envelope display markers and the needs-input marker are
/// both appended later — and truncating would silently drop them from the card.
pub fn split_assumes(draft: &str) -> (String, Vec<String>) {
    // #2014 — the register warning is a separate concern, read by
    // [`split_register`]. Splice it out here too so a surface that renders
    // only the assumes payload shows a clean draft instead of raw markup.
    let without_register = split_register(draft).0;
    let draft: &str = &without_register;
    let Some(open_at) = draft.rfind(ASSUMES_OPEN) else {
        return (draft.to_string(), Vec::new());
    };
    let after_open = open_at + ASSUMES_OPEN.len();
    let Some(rel_close) = draft[after_open..].find(ASSUMES_CLOSE) else {
        return (draft.to_string(), Vec::new());
    };
    let facts: Vec<String> = draft[after_open..after_open + rel_close]
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .take(MAX_ASSUMES)
        .collect();
    if facts.is_empty() {
        return (draft.to_string(), Vec::new());
    }
    let before = draft[..open_at].trim_end();
    let after = draft[after_open + rel_close + ASSUMES_CLOSE.len()..].trim_start();
    let human = if after.is_empty() {
        before.to_string()
    } else {
        format!("{before}\n\n{after}")
    };
    (human, facts)
}

/// Scrub every trace of the assumes marker from a body bound for a real
/// recipient. Also strips needs-input metadata now shared by all messaging
/// adapters (#1690) and the register warning (#2014); context warnings belong
/// on the card, never in a text.
/// Stricter than [`split_assumes`], which deliberately leaves a
/// malformed fence alone so the card never shows half-parsed markup: a Gmail
/// body has no such luxury, so an unclosed `<!--aa:assumes` is truncated away.
pub fn strip_assumes_for_send(body: &str) -> String {
    let clean = strip_markers_for_send(body);
    // #2177 — a reply the drafter wrapped whole in a code fence must not
    // reach the recipient as literal backticks.
    unwrap_code_fence(&clean).unwrap_or(clean)
}

/// A draft the model returned wrapped whole in one markdown code fence
/// (```` ``` ```` or ```` ```text ````), unwrapped: a message reply is prose,
/// and the fence reached recipients as literal backticks (#2177). `None`
/// unless the fence opens the body, closes it, and has no other fence inside,
/// so a draft that merely contains a code block is left alone.
pub fn unwrap_code_fence(text: &str) -> Option<String> {
    let rest = text.trim().strip_prefix("```")?;
    let (info, body) = rest.split_once('\n')?;
    let info = info.trim();
    if info.len() > 16 || !info.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    let inner = body.trim_end().strip_suffix("```")?;
    if inner.contains("```") {
        return None;
    }
    let inner = inner.trim();
    (!inner.is_empty()).then(|| inner.to_string())
}

/// [`unwrap_code_fence`] for a stored draft, which may carry card metadata
/// after the reply (needs-input asks, assumptions, the register warning).
/// The metadata is set aside, the visible reply unwrapped, and the metadata
/// reattached, so the card shows the same text [`strip_assumes_for_send`]
/// delivers (review of #2177: the email adapter appends asks before
/// `guard_draft`, so the fence survived on the card). Unchanged when the
/// reply is not wrapped whole in a fence.
pub fn unwrap_fenced_draft(draft: &str) -> String {
    let (human, needs) = split_needs_input(draft);
    let (human, register) = split_register(&human);
    let (prose, assumes) = split_assumes(&human);
    let Some(reply) = unwrap_code_fence(&prose) else {
        return draft.to_string();
    };
    let mut out = append_assumes_marker(&reply, &assumes);
    if let Some(warning) = register {
        out = append_register_warning(&out, &warning);
    }
    let asks: Vec<(String, String)> = needs.into_iter().map(|n| (n.kind, n.text)).collect();
    append_needs_input_marker(&out, &asks)
}

fn strip_markers_for_send(body: &str) -> String {
    let (mut clean, _) = split_assumes(body);
    let mut touched = false;
    // A complete marker comment anywhere (the model sometimes writes a
    // one-line `<!--aa:assumes …-->` before the reply) is spliced out; only
    // an unclosed one truncates, since everything after it is marker text.
    while let Some(at) = [ASSUMES_OPEN_PREFIX, REGISTER_OPEN_PREFIX, "<!--aa:needs-input"].iter()
        .filter_map(|marker| clean.find(marker)).min()
    {
        touched = true;
        match clean[at..].find("-->") {
            Some(len) => clean.replace_range(at..at + len + 3, ""),
            None => clean.truncate(at),
        }
    }
    // A marker-free draft goes out byte-identical (Gmail keeps its CRLFs).
    if touched { clean.trim().to_string() } else { clean }
}

#[cfg(test)]
mod unwrap_code_fence_tests {
    use super::*;

    /// #2177: a reply wrapped whole in a fence is unwrapped at send time on
    /// every channel; anything else ships unchanged.
    #[test]
    fn only_a_fence_around_the_whole_reply_is_removed() {
        for (fenced, clean) in [
            ("```\nSounds good, 5 works.\n```", "Sounds good, 5 works."),
            ("```text\nSounds good.\n```\n", "Sounds good."),
            ("  ```\r\nline one\r\nline two\r\n```  ", "line one\r\nline two"),
        ] {
            assert_eq!(unwrap_code_fence(fenced).as_deref(), Some(clean), "{fenced:?}");
            assert_eq!(strip_assumes_for_send(fenced), clean, "{fenced:?}");
        }
        for kept in [
            "Sounds good, 5 works.",
            "Run this:\n```\ncargo test\n```",
            "```\nfirst\n```\nand\n```\nsecond\n```",
            "```this is not an info string\nx\n```",
            "```\n```",
            "Hi\r\nthere",
        ] {
            assert_eq!(unwrap_code_fence(kept), None, "{kept:?}");
            assert_eq!(strip_assumes_for_send(kept), kept, "byte-identical: {kept:?}");
        }
        // Card metadata is scrubbed first, then the fence.
        let carded = append_assumes_marker("```\nSee you at 7.\n```", &["they said 7".to_string()]);
        assert_eq!(strip_assumes_for_send(&carded), "See you at 7.");
    }

    /// Review of #2177: a fenced reply that already carries card metadata
    /// (the email adapter appends asks before `guard_draft`) is unwrapped on
    /// the card too, with every marker kept, so the owner approves exactly
    /// what is delivered.
    #[test]
    fn a_fenced_reply_with_card_metadata_is_unwrapped_and_keeps_the_metadata() {
        let fenced = "```\nSee you at 7.\n```";
        let asks = [("scheduling".to_string(), "which day?".to_string())];
        let with_assumes = append_assumes_marker(fenced, &["they said 7".to_string()]);
        let with_register = append_register_warning(&with_assumes, "register mismatch: example");
        let carded = append_needs_input_marker(&with_register, &asks);
        let unwrapped = unwrap_fenced_draft(&carded);
        let (human, needs) = split_needs_input(&unwrapped);
        let (human, register) = split_register(&human);
        let (prose, assumes) = split_assumes(&human);
        assert_eq!(prose, "See you at 7.", "{unwrapped}");
        assert_eq!(assumes, ["they said 7"]);
        assert_eq!(register.as_deref(), Some("register mismatch: example"));
        assert_eq!(needs.iter().map(|n| (n.kind.as_str(), n.text.as_str())).collect::<Vec<_>>(), [("scheduling", "which day?")]);
        assert_eq!(strip_assumes_for_send(&unwrapped), strip_assumes_for_send(&carded));
        // Not fenced: the stored draft is untouched, metadata and all.
        let plain = append_needs_input_marker("See you at 7.", &asks);
        assert_eq!(unwrap_fenced_draft(&plain), plain);
    }
}

/// Split a persisted draft into the human-facing draft and any needs-input
/// asks carried in the trailing marker. No marker ⇒ `(draft, vec![])`, so
/// every legacy / off-path draft is unaffected. Tolerant: a malformed marker
/// is treated as absent (the raw text is returned, never shown half-parsed).
pub fn split_needs_input(draft: &str) -> (String, Vec<NeedsInput>) {
    let Some(open_at) = draft.rfind(NEEDS_INPUT_OPEN) else {
        return (draft.to_string(), Vec::new());
    };
    let after_open = open_at + NEEDS_INPUT_OPEN.len();
    let Some(rel_close) = draft[after_open..].find(NEEDS_INPUT_CLOSE) else {
        return (draft.to_string(), Vec::new());
    };
    let body = &draft[after_open..after_open + rel_close];
    let mut asks = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((kind, text)) = line.split_once('|') {
            let kind = kind.trim();
            let text = text.trim();
            if !kind.is_empty() && !text.is_empty() {
                asks.push(NeedsInput {
                    kind: kind.to_string(),
                    text: text.to_string(),
                });
            }
        }
    }
    if asks.is_empty() {
        return (draft.to_string(), Vec::new());
    }
    let human = draft[..open_at].trim_end().to_string();
    (human, asks)
}

/// Render the user's supplied values as a structured Revise-feedback string.
/// Reuses the existing redraft path: the drafter re-writes the reply with the
/// concrete values substituted, exactly as if a resolver had filled them. The
/// `<resolved_asks>`-style framing keeps the anti-placeholder contract.
pub fn fill_feedback(filled: &[(NeedsInput, String)]) -> String {
    let mut s = String::from(
        "The user has supplied the previously-missing concrete values below. \
         Rewrite the draft so each is used EXACTLY as given. Do NOT write a \
         placeholder and do NOT say \"I'll send it shortly\". Keep everything \
         else about the draft the same.\n",
    );
    for (ask, value) in filled {
        s.push_str(&format!(
            "- {} (for \"{}\"): {}\n",
            label_for(&ask.kind),
            ask.text,
            value.trim()
        ));
    }
    s
}

/// Human label for a resolver-kind tag. Mirrors
/// `augmentagent_channel_core::ResolverKind::label` but kept local so the
/// approval crate doesn't take a dependency on channel-core (the dep edge
/// runs the other way).
fn label_for(kind: &str) -> &'static str {
    match kind {
        "scheduling" => "Proposed meeting time",
        "calendly" => "Booking link",
        "meeting_link" => "Video-call link",
        "share_doc" => "Document link",
        "intro" => "Introduction",
        _ => "Detail",
    }
}

/// Plain-text "heads up" card for triage-flagged emails. No buttons, no draft.
pub fn flag_notice_message(email: &Email, reason: &str) -> CreateMessage {
    let subject = truncate(&email.subject, 256);
    let from = truncate(&email.from, 200);
    let reason = truncate(reason, 500);
    let content = format!(
        "🚩 **Important** — from `{from}`\n**{subject}**\n_reason: {reason}_"
    );
    CreateMessage::new().content(content)
}

/// #1190 — durable in-channel notice posted when a Revise/QuickRefine redraft
/// produced NO new card (LLM error/refusal, #962 re-address failure, missing
/// entity, …). The redraft flow's only other failure signal is an *ephemeral*
/// followup, which vanishes and is easily mistaken for a coincidental 🚩 triage
/// flag that lands nearby. This is a persistent, content-only ⚠️ message — no
/// buttons, no embed — so the owner always sees that Revise did nothing and the
/// card above is unchanged. Deliberately distinct from [`flag_notice_message`]
/// (🚩) so neither reads as the other.
///
/// `email` is `Option` because a `NotFound` outcome (the action row was
/// resolved/removed before revise ran) has no pre-revise snapshot to name — yet
/// the owner must still be told, so the notice degrades to a subject-less form
/// rather than being suppressed.
pub fn revise_failure_notice(email: Option<&Email>, reason: &str) -> CreateMessage {
    let reason = truncate(reason, 500);
    let subject_clause = match email {
        Some(e) => format!(" for **{}**", truncate(&e.subject, 256)),
        None => String::new(),
    };
    let content = format!(
        "⚠️ **Revise produced no new draft** — the approval card above{subject_clause} \
         is unchanged.\n_reason: {reason}_\nRetry **Revise** or **Skip** the draft."
    );
    CreateMessage::new().content(content)
}

/// #1190 — header prepended (via `.content(...)`) to the reposted approval card
/// after a successful Revise, so the redrafted card is unmistakably the Revise
/// *result* and can never be confused with a coincidental 🚩 triage notice.
/// [`approval_message`] builds only `.embed().components()` and never sets
/// `.content()`, so this prepends cleanly without clobbering the card.
pub fn revise_result_prefix() -> &'static str {
    "🔁 **Revised draft** — your requested changes are applied below."
}

/// Build an approval card. `redraft_count` is how many times this draft has
/// already been refined (0 on first post). When the count is under
/// [`MAX_REDRAFT_ITERATIONS`] a second action row — the "Quick refine…"
/// `StringSelect` (#34) — is attached so presets can stack. At/above the cap
/// the menu is dropped (the footer says so) and only Approve/Revise/Skip
/// remain, forcing a terminal action or free-form Revise.
pub fn approval_message(
    action_id: &str,
    email: &Email,
    draft: &str,
    redraft_count: i64,
) -> CreateMessage {
    let (embed, rows) = approval_embed_and_rows(action_id, email, draft, redraft_count);
    CreateMessage::new().embed(embed).components(rows)
}

/// #1833 D6 — [`approval_message`] for an active trusted contact the
/// autonomy gate held back: the same embed and buttons, plus a
/// `Not auto-sent: <reason>` line as message content.
pub fn approval_message_noted(
    action_id: &str,
    email: &Email,
    draft: &str,
    redraft_count: i64,
    note: &str,
) -> CreateMessage {
    approval_message(action_id, email, draft, redraft_count)
        .content(truncate(&format!("Not auto-sent: {note}"), 1900))
}

/// #1188 — the in-place edit form of [`approval_message`]. When
/// `gmail update-draft` repoints a pending card at a replacement draft, the
/// visible Discord message is edited to this so "what the card shows equals
/// what Approve will send". Built from the exact same `(embed, rows)` as
/// [`approval_message`], so the redrawn card is byte-identical to a freshly
/// posted one for the same inputs.
pub fn approval_edit_message(
    action_id: &str,
    email: &Email,
    draft: &str,
    redraft_count: i64,
) -> EditMessage {
    let (embed, rows) = approval_embed_and_rows(action_id, email, draft, redraft_count);
    EditMessage::new().embed(embed).components(rows)
}

/// Shared body of [`approval_message`] / [`approval_edit_message`]: everything
/// that turns `(action_id, email, draft, redraft_count)` into the card's embed
/// and its component rows, minus the final `CreateMessage`/`EditMessage`
/// wrapper. Keeping the two entry points on this one builder is what
/// guarantees a redrawn card and a freshly posted one render identically.
fn approval_embed_and_rows(
    action_id: &str,
    email: &Email,
    draft: &str,
    redraft_count: i64,
) -> (CreateEmbed, Vec<CreateActionRow>) {
    let public = crate::conversation_card::dashboard_public_base();
    card_embed_and_rows(action_id, email, draft, redraft_count, public.as_deref())
}

/// [`approval_embed_and_rows`] with the dashboard origin passed in, so the
/// conversation link is testable without touching the environment.
fn card_embed_and_rows(
    action_id: &str,
    email: &Email,
    draft: &str,
    redraft_count: i64,
    public_base: Option<&str>,
) -> (CreateEmbed, Vec<CreateActionRow>) {
    // Strip the needs-input marker BEFORE anything else so the human never
    // sees the raw `<!--aa:needs-input …-->` fence and the draft preview is
    // the real reply text. No marker ⇒ `human == draft`, byte-identical card.
    let (human_draft, needs) = split_needs_input(draft);
    // #2014 — then the register warning, so a casing mismatch with the
    // recipient's own messages is visible on the card without touching the
    // draft the owner approves.
    let (human_draft, register) = split_register(&human_draft);
    // #785 — then lift out the assumed facts, so the preview is the reply the
    // recipient would get and the assumptions get their own field.
    let (human_draft, assumes) = split_assumes(&human_draft);
    let at_cap = redraft_count >= MAX_REDRAFT_ITERATIONS;
    let footer = if redraft_count == 0 {
        "AugmentAgent approval".to_string()
    } else if at_cap {
        format!(
            "AugmentAgent approval · draft v{} · refine cap reached — Approve/Skip or use Revise",
            redraft_count + 1
        )
    } else {
        format!("AugmentAgent approval · draft v{}", redraft_count + 1)
    };
    // #1635 — a composed message (`kind = compose`: a Slack or iMessage text
    // the owner started) has no inbound. Its address field is the recipient,
    // so label it To, and show the draft alone instead of an empty quoted
    // message above the separator.
    let composed = email.kind == "compose" && matches!(email.platform.as_str(), "imessage" | "slack" | "whatsapp");
    let description = if composed {
        truncate_within(&human_draft, MAX_EMBED_DESCRIPTION)
    } else {
        format_body(&discord_body(&email.body), &human_draft)
    };
    let mut embed = CreateEmbed::new()
        .title(match (composed, email.platform.as_str()) {
            // #2283 — an SMS/RCS compose names its service after " · via " in
            // the To field (`imessage_compose::COMPOSE_SERVICE_SEPARATOR`).
            (true, "imessage") => match email.from.rsplit_once(" · via ") {
                Some((_, service)) if !service.trim().is_empty() => {
                    truncate(&format!("New message · {}", service.trim()), 256)
                }
                _ => "New message · iMessage".to_string(),
            },
            (true, "whatsapp") => "New message · WhatsApp".to_string(),
            _ => truncate(&email.subject, 256),
        })
        .description(description)
        .field(if composed { "To" } else { "From" }, truncate(&email.from, 256), true);
    // #1738/#1764 — a group reply goes to every member; say so.
    if !composed && matches!(email.platform.as_str(), "imessage" | "whatsapp") && !email.to.trim().is_empty() {
        embed = embed.field("To (group)", truncate(&email.to, 256), true);
    }
    let mut embed = embed.field("MessageId", truncate(&email.message_id, 256), true);
    if !needs.is_empty() {
        embed = embed.field(
            "⚠️ Needs your input",
            truncate(&format_needs_input(&needs), 1024),
            false,
        );
    }
    if !assumes.is_empty() {
        embed = embed.field("⚠ Assumes", truncate(&format_assumes(&assumes), 1024), false);
    }
    if let Some(warning) = &register {
        embed = embed.field("⚠️ Register", truncate(warning, 1024), false);
    }
    let embed = embed.footer(CreateEmbedFooter::new(footer));

    // #927 — a merge card carries evidence, not a draft: nothing to redraft,
    // so Approve (which runs the merge) and Skip are the only verbs offered.
    // #1224 — an RSVP card carries a provider write, not a draft.
    // #2039 — so does a reschedule card (its body is the JSON move request).
    if email.kind == "identity_merge"
        || email.platform == "document-signing"
        || email.kind == "rsvp"
        || email.kind == "reschedule"
    {
        let row = CreateActionRow::Buttons(vec![
            CreateButton::new(CustomId::new(action_id, Verb::Approve).with_revision(draft).to_string())
                .label(if email.platform == "document-signing" {
                    "Approve & Sign"
                } else if email.kind == "rsvp" {
                    "Send RSVP"
                } else if email.kind == "reschedule" {
                    "Move meeting"
                } else {
                    "Approve & Merge"
                })
                .style(ButtonStyle::Success),
            CreateButton::new(CustomId::new(action_id, Verb::Skip).to_string())
                .label("Skip")
                .style(ButtonStyle::Secondary),
        ]);
        return (embed, vec![row]);
    }

    let mut buttons = vec![
        CreateButton::new(CustomId::new(action_id, Verb::Approve).with_revision(draft).to_string())
            .label("Approve & Send")
            .style(ButtonStyle::Success),
        CreateButton::new(CustomId::new(action_id, Verb::Revise).to_string())
            .label("Revise")
            .style(ButtonStyle::Primary),
        CreateButton::new(CustomId::new(action_id, Verb::Skip).to_string())
            .label("Skip")
            .style(ButtonStyle::Secondary),
    ];
    buttons.extend(conversation_buttons(action_id, email, public_base));

    // Discord allows 5 buttons per row; the verbs plus the conversation
    // controls fill at most one, and any overflow takes its own row.
    let mut rows: Vec<CreateActionRow> = buttons
        .chunks(MAX_BUTTONS_PER_ROW)
        .map(|chunk| CreateActionRow::Buttons(chunk.to_vec()))
        .collect();
    // Row 2: the "Provide missing info" button — ONLY when the draft carries
    // unresolved asks. Sits on its own row so the existing quick-refine
    // StringSelect (also row-2-or-later) and the unchanged row-1 buttons are
    // untouched.
    if !needs.is_empty() {
        rows.push(CreateActionRow::Buttons(vec![CreateButton::new(
            CustomId::new(action_id, Verb::FillAsk).to_string(),
        )
        .label("Provide missing info")
        .style(ButtonStyle::Danger)]));
    }
    if !at_cap {
        rows.push(quick_refine_row(action_id));
    }
    // #501 — the Schedule select, last and independent of the `!at_cap`
    // gate above: an at-cap card must still be schedulable. Offered only on
    // cards the scheduled pipeline can actually fire (a deferred Gmail
    // send_draft) — the handler refuses non-email schedules too, but the
    // control shouldn't be rendered where it can only fail (#501 review).
    // Worst case is 4 of Discord's 5 rows (buttons + FillAsk + QuickRefine +
    // Schedule) — comfortably inside the row budget.
    if is_schedulable(email) {
        rows.push(schedule_row(action_id));
    }
    (embed, rows)
}

/// Discord's per-row button limit.
const MAX_BUTTONS_PER_ROW: usize = 5;

/// #3108 — the conversation controls on a reply card: a link into the
/// dashboard's conversation drawer when a public URL is configured, and the
/// ephemeral "Show conversation" button. A composed message starts a new
/// conversation, so it gets the link only.
fn conversation_buttons(action_id: &str, email: &Email, public_base: Option<&str>) -> Vec<CreateButton> {
    let mut buttons = Vec::new();
    if let Some(base) = public_base {
        buttons.push(
            CreateButton::new_link(crate::conversation_card::conversation_url(base, action_id))
                .label("View conversation"),
        );
    }
    if email.kind != "compose" {
        buttons.push(
            CreateButton::new(CustomId::new(action_id, Verb::ShowConversation).to_string())
                .label("Show conversation")
                .style(ButtonStyle::Secondary),
        );
    }
    buttons
}

/// #501 — can this card's action ride the scheduled-send pipeline? Only the
/// Gmail fallthrough path in `run_approve` can: platform `gmail` and not a
/// LinkedIn-entity row (LinkedIn reuses platform `gmail` on legacy rows and
/// is identified by its `linkedin:` account-entity prefix — kept as a local
/// literal because the dep edge to `augmentagent-channel-linkedin` runs the
/// other way, mirroring `ACCOUNT_PREFIX` there).
fn is_schedulable(email: &Email) -> bool {
    // #1640 — iMessage cards too: the engine queues them for the Mac sender
    // when due.
    email.platform == "imessage"
        || email.platform == "gmail"
            && !email
                .account_entity_id
                .as_deref()
                .unwrap_or("")
                .starts_with("linkedin:")
}

/// One bullet per unresolved ask for the card field.
fn format_needs_input(needs: &[NeedsInput]) -> String {
    let mut s = String::new();
    for n in needs {
        s.push_str("• **");
        s.push_str(label_for(&n.kind));
        s.push_str("** — ");
        s.push_str(n.text.trim());
        s.push('\n');
    }
    s.push_str("_Click **Provide missing info** to supply these; the draft re-renders with your values._");
    s
}

/// One bullet per assumed fact for the card field (#785). The caption is what
/// turns the list into an actionable choice: the approver either accepts the
/// assumption or hits Revise.
fn format_assumes(facts: &[String]) -> String {
    let mut s = String::new();
    for f in facts {
        s.push_str("• ");
        s.push_str(f);
        s.push('\n');
    }
    s.push_str("_Not verified — Revise if any of these is wrong._");
    s
}

/// Modal that collects a value for each unresolved ask. One paragraph input
/// per ask (Discord caps modals at 5 inputs — resolver kinds top out at 5, so
/// this is always within budget; extra asks beyond 5 are dropped from the
/// modal but stay listed on the card field).
pub fn fill_ask_modal(action_id: &str, needs: &[NeedsInput]) -> CreateModal {
    let inputs: Vec<CreateActionRow> = needs
        .iter()
        .take(5)
        .enumerate()
        .map(|(i, n)| {
            // custom_id of each input encodes the kind so the submit handler
            // can pair value→ask without relying on positional order.
            let input = CreateInputText::new(
                InputTextStyle::Paragraph,
                truncate(&format!("{} — {}", label_for(&n.kind), n.text), 45),
                format!("ask{i}:{}", n.kind),
            )
            .required(false)
            .placeholder("Paste the value, or leave blank to skip")
            .max_length(1000);
            CreateActionRow::InputText(input)
        })
        .collect();
    CreateModal::new(
        CustomId::new(action_id, Verb::FillAskModal).to_string(),
        "Provide missing info",
    )
    .components(inputs)
}

/// Pair submitted modal inputs back to their asks. Each input's `custom_id`
/// is `ask<i>:<kind>`; the value is the user's text. Blank values are
/// dropped (the user chose to skip that one). Returns `(NeedsInput, value)`
/// pairs ready for [`fill_feedback`].
pub fn extract_fill_values(
    rows: &[serenity::all::ActionRow],
    needs: &[NeedsInput],
) -> Vec<(NeedsInput, String)> {
    let mut out = Vec::new();
    for row in rows {
        for c in &row.components {
            if let ActionRowComponent::InputText(input) = c {
                let Some(val) = input.value.as_ref() else {
                    continue;
                };
                if val.trim().is_empty() {
                    continue;
                }
                // `ask<i>:<kind>` — recover the kind, then match by position
                // or kind back to the original ask for its text.
                let kind = input
                    .custom_id
                    .split_once(':')
                    .map(|(_, k)| k.to_string())
                    .unwrap_or_default();
                let idx = input
                    .custom_id
                    .strip_prefix("ask")
                    .and_then(|r| r.split_once(':'))
                    .and_then(|(i, _)| i.parse::<usize>().ok());
                let ask = idx
                    .and_then(|i| needs.get(i))
                    .filter(|a| a.kind == kind)
                    .or_else(|| needs.iter().find(|a| a.kind == kind))
                    .cloned();
                if let Some(ask) = ask {
                    out.push((ask, val.clone()));
                }
            }
        }
    }
    out
}

/// The "Quick refine…" `StringSelect` action row (#34). Each option's value is
/// a preset id; the handler maps it to a canned `redraft_message` feedback
/// string. Re-attached on every re-render so presets stack until the cap.
fn quick_refine_row(action_id: &str) -> CreateActionRow {
    let options: Vec<CreateSelectMenuOption> = PRESETS
        .iter()
        .map(|p| CreateSelectMenuOption::new(p.label, p.id))
        .collect();
    let menu = CreateSelectMenu::new(
        CustomId::new(action_id, Verb::QuickRefine).to_string(),
        CreateSelectMenuKind::String { options },
    )
    .placeholder("Quick refine… (no typing)")
    .min_values(1)
    .max_values(1);
    CreateActionRow::SelectMenu(menu)
}

/// Select value that opens the custom-time modal instead of resolving to a
/// concrete offset (#501). Kept as a named constant so the event handler's
/// branch and the option list below can't drift apart.
pub const SCHEDULE_CUSTOM_VALUE: &str = "custom";

/// The Schedule select's options: label → SYMBOLIC value (#501). Values are
/// resolved to epoch-ms at CLICK time by `timeparse::resolve_token`, never at
/// render time — cards sit for hours/days, and a render-time "in 1 hour"
/// would be stale by the time it's picked.
///
/// #2286 — the presets are `timeparse::SCHEDULE_PRESETS`, shared with Slack,
/// followed by Custom….
fn schedule_options() -> impl Iterator<Item = (&'static str, &'static str)> {
    crate::timeparse::SCHEDULE_PRESETS
        .iter()
        .copied()
        .chain(std::iter::once(("Custom…", SCHEDULE_CUSTOM_VALUE)))
}

/// The "Schedule send…" `StringSelect` action row (#501). Attached to EVERY
/// approval card (including at-cap re-renders — see `approval_message`).
fn schedule_row(action_id: &str) -> CreateActionRow {
    let options: Vec<CreateSelectMenuOption> = schedule_options()
        .map(|(label, value)| CreateSelectMenuOption::new(label, value))
        .collect();
    // #2286 — say which clock "Next 9am" reads.
    let zone = crate::timeparse::owner_zone();
    let abbreviation = crate::timeparse::zone_abbreviation(&zone, chrono::Utc::now().timestamp_millis());
    let menu = CreateSelectMenu::new(
        CustomId::new(action_id, Verb::SchedulePick).to_string(),
        CreateSelectMenuKind::String { options },
    )
    .placeholder(format!("Schedule send… (times in {abbreviation})"))
    .min_values(1)
    .max_values(1);
    CreateActionRow::SelectMenu(menu)
}

/// Compact scheduled-notice message (#501) — the card's replacement once a
/// schedule is armed. Deliberately NOT an approval card: it must never carry
/// Approve/Revise/Skip (the draft is already approved-for-later), only the
/// three schedule escape hatches. `to_display` is the actual send target the
/// caller resolved — the #473 envelope To when one was recorded, else the
/// card's From line — so an overridden routing (intro pattern) shows the
/// real recipient, not the reply-to.
pub fn scheduled_notice_message(
    action_id: &str,
    email: &Email,
    sends_at_local: &str,
    sends_at_ms: i64,
    to_display: &str,
) -> CreateMessage {
    let sends_at_unix = sends_at_ms.div_euclid(1_000);
    let embed = CreateEmbed::new()
        .title(format!("Scheduled: {}", truncate(&email.subject, 245)))
        .description("This email is armed and will send automatically.")
        .field("To", truncate(to_display, 256), true)
        .field(
            "Sends automatically",
            format!(
                "{sends_at_local}\n<t:{sends_at_unix}:F> · <t:{sends_at_unix}:R>"
            ),
            false,
        )
        .footer(CreateEmbedFooter::new("AugmentAgent scheduled send"));
    let buttons = CreateActionRow::Buttons(vec![
        CreateButton::new(CustomId::new(action_id, Verb::SendNow).to_string())
            .label("Send now instead")
            .style(ButtonStyle::Secondary),
        CreateButton::new(CustomId::new(action_id, Verb::BackToQueue).to_string())
            .label("Back to queue")
            .style(ButtonStyle::Secondary),
        CreateButton::new(CustomId::new(action_id, Verb::CancelSchedule).to_string())
            .label("Cancel")
            .style(ButtonStyle::Danger),
    ]);
    CreateMessage::new().embed(embed).components(vec![buttons])
}

/// #1224 — the notice posted after calendar auto-accept answered an invite.
/// Plain content (no embed) plus one Decline button keyed to the auto-RSVP's
/// receipt row, so a wrong answer is one click to undo.
pub fn auto_rsvp_notice_message(action_id: &str, text: &str) -> CreateMessage {
    CreateMessage::new()
        .content(truncate(text, 1900))
        .components(vec![CreateActionRow::Buttons(vec![CreateButton::new(
            CustomId::new(action_id, Verb::CalendarDecline).to_string(),
        )
        .label("Decline")
        .style(ButtonStyle::Danger)])])
}

/// #1203 — the single-button action row the #1199 recovery ephemeral carries
/// when a superseded draft is recomposable (`offers_recompose`). Clicking it
/// fires `Verb::Recompose` against `action_id`. Kept here beside the other
/// button builders; the event handler decides *when* to attach it.
pub fn recompose_button_row(action_id: &str) -> CreateActionRow {
    CreateActionRow::Buttons(vec![CreateButton::new(
        CustomId::new(action_id, Verb::Recompose).to_string(),
    )
    .label("Recompose")
    .style(ButtonStyle::Primary)])
}

/// #1135 — the Acknowledge / Dismiss button row appended to a `/loop` reminder
/// nag; both verbs close the open cycle (see `Store::acknowledge_nag_cycle`).
/// The `action_id` slot packs `loop_id@cycle_ms` so a button is cycle-specific:
/// a stale button on an older re-fire carries the old marker and won't match.
/// Loop ids are UUIDs (no `@`), so the separator is unambiguous.
pub fn reminder_buttons(loop_id: &str, cycle_ms: i64) -> CreateActionRow {
    let action_id = reminder_action_id(loop_id, cycle_ms);
    CreateActionRow::Buttons(vec![
        CreateButton::new(CustomId::new(&action_id, Verb::LoopAck).to_string())
            .label("Acknowledge")
            .style(ButtonStyle::Success),
        CreateButton::new(CustomId::new(&action_id, Verb::LoopDismiss).to_string())
            .label("Dismiss")
            .style(ButtonStyle::Secondary),
    ])
}

/// #1135 — pack a loop id and its open-cycle marker into a CustomId
/// `action_id` slot. [`parse_reminder_action_id`] is the inverse.
fn reminder_action_id(loop_id: &str, cycle_ms: i64) -> String {
    format!("{loop_id}@{cycle_ms}")
}

/// #1135 — inverse of [`reminder_action_id`]. Returns `(loop_id, cycle_ms)`,
/// or `None` if the slot isn't a loop-nag action id.
pub fn parse_reminder_action_id(action_id: &str) -> Option<(&str, i64)> {
    let (loop_id, cycle) = action_id.rsplit_once('@')?;
    Some((loop_id, cycle.parse().ok()?))
}

/// Custom-time modal opened by the `custom` schedule token (#501). One short
/// text input; the placeholder doubles as the format cheat-sheet. Known
/// cosmetic artifact: dismissing the modal leaves the select displaying
/// "Custom…" — re-picking still works.
pub fn schedule_modal(action_id: &str) -> CreateModal {
    let input = CreateInputText::new(InputTextStyle::Short, "When?", "when")
        .required(true)
        .placeholder("9am / 9am et / tomorrow 2pm pt / fri 14:30 / in 8h / 2026-12-01 09:00")
        .max_length(100);
    CreateModal::new(
        CustomId::new(action_id, Verb::ScheduleModal).to_string(),
        "Schedule send",
    )
    .components(vec![CreateActionRow::InputText(input)])
}

pub fn revise_modal(action_id: &str, previous_feedback: Option<&str>) -> CreateModal {
    let input = CreateInputText::new(InputTextStyle::Paragraph, "Revision feedback", "feedback")
        .required(true)
        .placeholder("What should change about the draft?")
        .max_length(1500)
        .value(previous_feedback.unwrap_or(""));

    CreateModal::new(
        CustomId::new(action_id, Verb::ReviseModal).to_string(),
        "Revise draft",
    )
    .components(vec![CreateActionRow::InputText(input)])
}

/// Discord-only projection of a stored inbound body (#2426).
///
/// Mail is persisted as the sender transmitted it: a MIME `multipart/*`
/// container, a whole HTML document, or plain text. Discord renders none of
/// the first two — the card shows `<head>`/`<style>` noise or raw markup
/// where the message should be — so every Discord renderer that quotes an
/// inbound body passes it through here first. The projection is applied ONLY
/// at this rendering boundary: `Email.body` and every non-Discord consumer
/// keep the stored bytes, and plain text passes through unchanged so existing
/// cards render byte-identically.
///
/// The argument is the inbound body alone. A renderer that puts its own notice
/// above the quoted body — the reminder header in [`crate::nudge`] — projects
/// the body first and prefixes afterwards, so nothing here has to tell a
/// renderer's prose apart from a sender's MIME headers.
pub(crate) fn discord_body(email_body: &str) -> String {
    if let Some(part) = mime_display_part(email_body) {
        return part;
    }
    if looks_like_html(email_body) {
        return html_display_text(email_body);
    }
    email_body.to_string()
}

/// The displayable part of a MIME `multipart/*` container: the sender's
/// plain-text alternative when there is one, else its HTML part as text.
/// `None` for anything that is not a container, which is the passthrough.
fn mime_display_part(body: &str) -> Option<String> {
    let (headers, _) = split_mime_headers(body)?;
    let lowered = headers.to_ascii_lowercase();
    if !lowered.contains("multipart/") {
        return None;
    }
    let delimiter = format!("--{}", mime_boundary(headers, &lowered)?);
    let mut html = None;
    for part in body.split(&delimiter).skip(1) {
        let Some((part_headers, part_body)) = split_mime_headers(part) else {
            continue;
        };
        let part_type = part_headers.to_ascii_lowercase();
        if part_type.contains("multipart/") {
            if let Some(nested) = mime_display_part(part) {
                return Some(nested);
            }
        } else if part_type.contains("text/plain") {
            return Some(part_body.trim_end_matches(['\r', '\n']).to_string());
        } else if html.is_none() && part_type.contains("text/html") {
            html = Some(html_display_text(part_body));
        }
    }
    html
}

/// Split a MIME entity into its header block and its body at the first blank
/// line. `None` when there is no blank line, i.e. nothing to split.
fn split_mime_headers(part: &str) -> Option<(&str, &str)> {
    let part = part.trim_start_matches(['\r', '\n']);
    part.find("\r\n\r\n")
        .map(|at| (&part[..at], &part[at + 4..]))
        .or_else(|| part.find("\n\n").map(|at| (&part[..at], &part[at + 2..])))
}

/// The `boundary=` parameter, read out of `headers` (case preserved — the
/// delimiter is matched literally) using `lowered` only to locate it.
fn mime_boundary(headers: &str, lowered: &str) -> Option<String> {
    let at = lowered.find("boundary=")? + "boundary=".len();
    let value = headers[at..].trim_start();
    let boundary = match value.strip_prefix(['"', '\'']) {
        Some(quoted) => quoted.split(['"', '\'']).next()?,
        None => value.split([';', '\r', '\n']).next()?.trim(),
    };
    (!boundary.is_empty()).then(|| boundary.to_string())
}

/// Does this body look like an HTML document rather than plain text?
fn looks_like_html(body: &str) -> bool {
    let head = body.chars().take(4000).collect::<String>().to_ascii_lowercase();
    ["<html", "<body", "<div", "<table", "<p>", "<p ", "<br", "<span", "</a>"]
        .iter()
        .any(|tag| head.contains(tag))
}

/// Block-level tags whose boundary is a line break in the rendered text.
const HTML_BLOCK_TAGS: [&str; 11] = [
    "br", "p", "div", "tr", "li", "h1", "h2", "h3", "h4", "table", "blockquote",
];

/// Visible text of an HTML document: tags removed, `<head>`/`<title>`/
/// `<script>`/`<style>` contents dropped, block tags as line breaks, entities
/// decoded. A hyperlink whose destination differs from its label keeps that
/// destination in parentheses, so the owner can still see where a link in the
/// mail actually goes. Tag names and attribute values never reach the output.
fn html_display_text(html: &str) -> String {
    let lowered = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() / 3);
    let mut link: Option<(usize, String)> = None;
    let mut i = 0;
    while i < html.len() {
        if !html[i..].starts_with('<') {
            let next = html[i..].find('<').map_or(html.len(), |at| i + at);
            out.push_str(&html[i..next]);
            i = next;
            continue;
        }
        let Some(rel) = html[i..].find('>') else { break };
        let tag = &html[i + 1..i + rel];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .flat_map(char::to_lowercase)
            .collect();
        i += rel + 1;
        if !closing && matches!(name.as_str(), "head" | "title" | "script" | "style") {
            // Skip the whole element: its text is never shown to a reader.
            let Some(end) = lowered[i..].find(&format!("</{name}")) else {
                break;
            };
            i += end;
            if let Some(gt) = html[i..].find('>') {
                i += gt + 1;
            }
            continue;
        }
        match (name.as_str(), closing) {
            ("a", false) => link = tag_href(tag).map(|href| (out.len(), href)),
            ("a", true) => {
                if let Some((label_at, href)) = link.take() {
                    push_link_destination(&mut out, label_at, &href);
                }
            }
            _ => {}
        }
        out.push(if HTML_BLOCK_TAGS.contains(&name.as_str()) { '\n' } else { ' ' });
    }
    collapse_lines(&decode_entities(&out))
}

/// `href` of an `<a …>` tag, with its case preserved. Only a whole attribute
/// name matches, so `data-href=` is not mistaken for the destination.
fn tag_href(tag: &str) -> Option<String> {
    let lowered = tag.to_ascii_lowercase();
    for (at, _) in lowered.match_indices("href") {
        if at > 0 && !lowered.as_bytes()[at - 1].is_ascii_whitespace() {
            continue;
        }
        let Some(value) = tag[at + 4..].trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let href = match value.strip_prefix(['"', '\'']) {
            Some(quoted) => quoted.split(['"', '\'']).next().unwrap_or_default(),
            None => value.split_whitespace().next().unwrap_or_default(),
        };
        return Some(href.to_string());
    }
    None
}

/// Append ` (destination)` after a link's label when the two differ — the
/// label alone ("click here") tells the owner nothing about where it goes.
fn push_link_destination(out: &mut String, label_at: usize, href: &str) {
    let label = out[label_at..].trim();
    let destination = href.trim();
    if destination.is_empty() || destination.starts_with('#') || label.contains(destination) {
        return;
    }
    out.push_str(&format!(" ({destination})"));
}

/// Decode the HTML entities that appear in mail bodies; anything unrecognised
/// is left as the literal `&…` the sender wrote.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest.as_bytes().iter().take(12).position(|b| *b == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" | "#160" => Some(' '),
            _ => entity
                .strip_prefix("#x")
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Collapse runs of whitespace within each line and drop the empty lines the
/// tag stripping leaves behind, so an HTML preview spends its embed budget on
/// text rather than on the sender's layout.
fn collapse_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            out.push_str(&collapsed);
            out.push('\n');
        }
    }
    out
}

fn format_body(email_body: &str, draft: &str) -> String {
    let budget = MAX_EMBED_DESCRIPTION.saturating_sub(SEPARATOR.len());
    // #963: the envelope markers are the LAST lines of the draft, so a plain
    // tail-truncation drops recipients off exactly the cards that need them
    // most — a reply on a long quoted chain, addressed to everyone. Reserve
    // the whole block off the description budget up front, then split what is
    // left between the inbound mail and the draft prose, so no length of
    // either can push a recipient off the card. No markers ⇒ the reservation
    // is zero and the split is byte-identical to the pre-#963 one.
    let (prose, markers) = split_trailing_envelope_markers(draft);
    // The reservation is capped at two thirds so the envelope can never claim
    // the card outright: approving a reply you cannot read is worse than a Cc
    // that says `(+N more)`. Two thirds still clears a reply-all envelope of
    // ~2.5KiB whole, far past any real chain.
    let markers = fit_markers(&markers, budget * 2 / 3);
    let reserved = if markers.is_empty() {
        0
    } else {
        markers.len() + 1 // the newline rejoining prose and markers
    };
    let rest = budget.saturating_sub(reserved);
    let email_part = truncate_within(email_body, rest / 2);
    let mut draft_part = truncate_within(&prose, rest - email_part.len());
    if !markers.is_empty() {
        if !draft_part.is_empty() {
            draft_part.push('\n');
        }
        draft_part.push_str(&markers);
    }
    format!("{email_part}{SEPARATOR}{draft_part}")
}

/// Fit the envelope-marker block into `budget`. The block is kept WHOLE
/// whenever it fits, which is the point of #963 — the card has to name
/// everyone on the chain. Only a block that cannot fit the card at all is
/// shortened, and then line by line, dropping whole addresses and saying how
/// many are hidden, so the card never quietly under-reports the recipients.
fn fit_markers(markers: &str, budget: usize) -> String {
    // The block is fitted as a WHOLE, not line by line: a long `[to: …]` next
    // to a short `[cc: …]` is the common reply-all shape, and as long as the
    // two together clear the reservation neither is touched.
    if markers.len() <= budget {
        return markers.to_string();
    }
    let lines: Vec<&str> = markers.lines().collect();
    // Past that, the newlines rejoining the lines come off the top and the
    // rest is shared max-min fairly: visit the lines SHORTEST first, so one
    // that needs less than its share leaves the remainder to the longer lines
    // still to come. Visiting in card order instead would hand a long `[to:]`
    // only an equal share and then strand what the short `[cc:]` below it
    // never used, dropping recipients the card had the room to show.
    let mut left = budget.saturating_sub(lines.len() - 1);
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by_key(|&i| lines[i].len());
    let mut fitted = vec![String::new(); lines.len()];
    for (rank, &i) in order.iter().enumerate() {
        fitted[i] = shorten_marker_line(lines[i], left / (lines.len() - rank));
        left -= fitted[i].len();
    }
    fitted.retain(|line| !line.is_empty());
    fitted.join("\n")
}

/// Shorten one `[to: a@…, b@…]` marker line to `max` bytes by dropping whole
/// RECIPIENTS off the tail and naming how many it dropped, so a card that
/// cannot show everyone still says truthfully how many it hid. Boundaries
/// come from [`split_address_list`], never from a bare comma scan — a
/// display name is one recipient, comma and all. A marker that is not an
/// address list has no boundaries to respect and takes a plain ellipsis
/// rather than a fabricated recipient count.
fn shorten_marker_line(line: &str, max: usize) -> String {
    let line = line.trim();
    if line.len() <= max {
        return line.to_string();
    }
    let recipients = line
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .and_then(|s| s.split_once(':'))
        .filter(|(name, _)| {
            RECIPIENT_MARKER_NAMES.contains(&name.trim().to_ascii_lowercase().as_str())
        });
    let Some((name, values)) = recipients else {
        return truncate_within(line, max);
    };
    let values = split_address_list(values);
    let mut shown = String::new();
    let mut count = 0;
    for value in &values {
        let candidate = if shown.is_empty() {
            (*value).to_string()
        } else {
            format!("{shown}, {value}")
        };
        if render_marker_line(name, &candidate, values.len() - count - 1).len() > max {
            break;
        }
        shown = candidate;
        count += 1;
    }
    if count == 0 {
        return String::new();
    }
    render_marker_line(name, &shown, values.len() - count)
}

/// Split an RFC 5322 address list on the commas that actually separate
/// recipients: one inside a quoted display name (`"Doe, Jane" <j@…>`) or
/// inside angle brackets belongs to the address. Mirrors the email channel's
/// `split_recipient_entries`, kept local because the dep edge runs
/// channel→approval.
fn split_address_list(values: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let mut start = 0;
    let (mut quoted, mut angled) = (false, false);
    for (i, c) in values.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '<' if !quoted => angled = true,
            '>' if !quoted => angled = false,
            ',' if !quoted && !angled => {
                entries.push(values[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    entries.push(values[start..].trim());
    entries.retain(|e| !e.is_empty());
    entries
}

fn render_marker_line(name: &str, values: &str, hidden: usize) -> String {
    if hidden == 0 {
        format!("[{name}: {values}]")
    } else {
        format!("[{name}: {values} (+{hidden} more)]")
    }
}

/// Split the trailing envelope-marker lines off a draft. Scans from the END
/// and lifts consecutive [`is_envelope_marker_line`] lines, stopping at the
/// first line that is not one — so a `[to: …]` sitting inside the body stays
/// body. No trailing markers ⇒ `(draft, "")`, the byte-identical path.
pub(crate) fn split_trailing_envelope_markers(draft: &str) -> (String, String) {
    let mut end = draft.trim_end().len();
    let scanned_from = end;
    while end > 0 {
        let line_start = draft[..end].rfind('\n').map(|i| i + 1).unwrap_or(0);
        if !is_envelope_marker_line(&draft[line_start..end]) {
            break;
        }
        // Also drop the newline that separated this line from the one above.
        end = line_start.saturating_sub(1);
    }
    if end == scanned_from {
        return (draft.to_string(), String::new());
    }
    (draft[..end].to_string(), draft[end..].trim().to_string())
}

/// Is this line one of the card's display-only envelope markers?
fn is_envelope_marker_line(line: &str) -> bool {
    let Some(inner) = line
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
    else {
        return false;
    };
    let Some((name, value)) = inner.split_once(':') else {
        return false;
    };
    !value.trim().is_empty()
        && ENVELOPE_MARKER_NAMES.contains(&name.trim().to_ascii_lowercase().as_str())
}

/// [`truncate`], but yielding "" rather than a bare `...` when not even the
/// ellipsis fits: once the envelope block is reserved off the top, the budget
/// left for the inbound mail or the prose can legitimately reach zero.
fn truncate_within(s: &str, max: usize) -> String {
    let out = truncate(s, max);
    if out.len() > max {
        String::new()
    } else {
        out
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut end = max.saturating_sub(3);
        while !s.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

/// Extract the user-entered feedback from a submitted modal. Returns `None`
/// if the modal didn't contain a text input (should not happen with our layout).
pub fn extract_feedback(rows: &[serenity::all::ActionRow]) -> Option<String> {
    for row in rows {
        for c in &row.components {
            if let ActionRowComponent::InputText(input) = c {
                if let Some(v) = &input.value {
                    return Some(v.clone());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reminder_action_id_packs_and_unpacks_the_cycle_marker() {
        // #1135 — the loop id + cycle marker survive packing so the click
        // handler can resolve the exact cycle a button was minted for.
        let loop_id = "550e8400-e29b-41d4-a716-446655440000";
        let packed = reminder_action_id(loop_id, 12_345);
        assert_eq!(parse_reminder_action_id(&packed), Some((loop_id, 12_345)));
        // A raw action id with no cycle marker isn't a loop-nag id.
        assert_eq!(parse_reminder_action_id(loop_id), None);
    }

    #[test]
    fn truncate_respects_char_boundary() {
        let s = "aéb"; // é = 2 bytes, total 4 bytes
        let t = truncate(s, 3);
        assert!(t.is_char_boundary(t.len()));
    }

    #[test]
    fn format_body_fits_budget() {
        let big = "a".repeat(10_000);
        let out = format_body(&big, &big);
        assert!(out.len() <= MAX_EMBED_DESCRIPTION);
        assert!(out.contains(SEPARATOR));
    }

    // ---------------------------------------------------------------------
    // #35 Phase 5: needs-input marker round-trip + card UX.
    // ---------------------------------------------------------------------

    fn email() -> Email {
        Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: "m1".into(),
            thread_id: Some("t1".into()),
            from: "peer@example.com".into(),
            subject: "Re: hi".into(),
            body: "the inbound message".into(),
            date: "2026-05-18T00:00:00Z".into(),
            account_entity_id: Some("acc".into()),
            platform: "gmail".into(),
            kind: "dm".into(),
        }
    }

    fn json(m: &CreateMessage) -> String {
        serde_json::to_string(m).expect("CreateMessage serializes")
    }

    #[test]
    fn no_marker_means_no_needs_input_and_unchanged_draft() {
        let (human, needs) = split_needs_input("Hi there,\n\nThanks!\n");
        assert_eq!(human, "Hi there,\n\nThanks!\n");
        assert!(needs.is_empty());
    }

    #[test]
    fn append_then_split_round_trips() {
        let draft = "Hi,\n\nHappy to help.\n\nBest,\nN";
        let asks = vec![
            ("share_doc".to_string(), "the Q4 board deck".to_string()),
            ("intro".to_string(), "Sarah Chen".to_string()),
        ];
        let marked = append_needs_input_marker(draft, &asks);
        assert!(marked.contains(NEEDS_INPUT_OPEN));
        let (human, needs) = split_needs_input(&marked);
        assert_eq!(human, draft.trim_end());
        assert_eq!(needs.len(), 2);
        assert_eq!(needs[0].kind, "share_doc");
        assert_eq!(needs[0].text, "the Q4 board deck");
        assert_eq!(needs[1].kind, "intro");
        assert_eq!(needs[1].text, "Sarah Chen");
    }

    #[test]
    fn append_with_no_asks_is_byte_identical() {
        let draft = "Just a normal reply.";
        assert_eq!(append_needs_input_marker(draft, &[]), draft);
    }

    #[test]
    fn marker_payload_with_pipe_and_newline_is_sanitized() {
        let asks = vec![(
            "share_doc".to_string(),
            "the | deck\nwith newlines".to_string(),
        )];
        let marked = append_needs_input_marker("body", &asks);
        let (_human, needs) = split_needs_input(&marked);
        assert_eq!(needs.len(), 1);
        // No raw pipe/newline survived into the decoded text.
        assert!(!needs[0].text.contains('|'));
        assert!(!needs[0].text.contains('\n'));
        assert!(needs[0].text.contains("deck"));
    }

    #[test]
    fn malformed_marker_is_treated_as_absent() {
        // Open fence but no close fence ⇒ return raw, no asks.
        let broken = format!("body\n{NEEDS_INPUT_OPEN}share_doc|x");
        let (human, needs) = split_needs_input(&broken);
        assert_eq!(human, broken);
        assert!(needs.is_empty());
    }

    #[test]
    fn approval_card_without_marker_is_byte_identical_to_legacy() {
        // The whole off-path guarantee: a marker-free draft must produce the
        // exact same card bytes as before #35 (no extra field, no extra row).
        let plain = "Hello,\n\nSounds good — see you then.\n\nBest,\nN";
        let with = json(&approval_message("act-1", &email(), plain, 0));
        // No needs-input field, no fill button.
        assert!(!with.contains("Needs your input"));
        assert!(!with.contains("Provide missing info"));
        assert!(!with.contains("fill_ask"));
        // Row-1 verbs intact.
        assert!(with.contains("aa:act-1:approve"));
        assert!(with.contains("aa:act-1:revise"));
        assert!(with.contains("aa:act-1:skip"));
        // The draft text is shown verbatim (no marker stripping artifacts).
        assert!(with.contains("Sounds good"));
    }

    #[test]
    fn edit_message_matches_posted_card_embed_and_rows() {
        // #1188 — a redrawn card (EditMessage, produced when `gmail
        // update-draft` repoints a pending card at a replacement draft) must
        // render the SAME embed and the SAME component rows as a freshly
        // posted card (CreateMessage) for identical inputs. Otherwise the
        // in-place redraw could drift the preview, the subject, or the button
        // custom_ids away from what Approve actually sends.
        let e = email();
        let draft = "Hello,\n\nRevised body here.\n\nBest,\nN";
        for (redraft_count, kind) in [(0i64, "dm"), (1, "dm"), (0, "identity_merge")] {
            let mut e = e.clone();
            e.kind = kind.into();
            let post = serde_json::to_value(approval_message("act-9", &e, draft, redraft_count))
                .expect("CreateMessage serializes");
            let edit =
                serde_json::to_value(approval_edit_message("act-9", &e, draft, redraft_count))
                    .expect("EditMessage serializes");
            assert_eq!(
                post["embeds"], edit["embeds"],
                "embed drifted between post and edit ({kind}, v{redraft_count})"
            );
            assert_eq!(
                post["components"], edit["components"],
                "component rows drifted between post and edit ({kind}, v{redraft_count})"
            );
        }
    }

    #[test]
    fn approval_card_with_marker_adds_field_and_button_only() {
        let marked = append_needs_input_marker(
            "Hi,\n\nI'll get you that.\n\nN",
            &[("share_doc".into(), "the pitch deck".into())],
        );
        let v = json(&approval_message("act-2", &email(), &marked, 0));
        // New field + new button present.
        assert!(v.contains("Needs your input"));
        assert!(v.contains("Provide missing info"));
        assert!(v.contains("aa:act-2:fill_ask"));
        assert!(v.contains("Document link"));
        assert!(v.contains("the pitch deck"));
        // Row-1 still exactly Approve/Revise/Skip.
        assert!(v.contains("aa:act-2:approve"));
        assert!(v.contains("aa:act-2:revise"));
        assert!(v.contains("aa:act-2:skip"));
        // The raw marker fence must NOT leak into the rendered card.
        assert!(!v.contains("aa:needs-input"));
    }

    // ---------------------------------------------------------------------
    // #785: assumed-facts marker round-trip + card annotation.
    // ---------------------------------------------------------------------

    #[test]
    fn approval_card_surfaces_assumed_facts_and_hides_the_fence() {
        let draft = "Hi,\n\nThe 14th works.\n\nBest,\nN\n\n<!--aa:assumes\nyou're free on the 14th - not verified against calendar\nthe kickoff is still scoped to Q4\n-->";
        let v = json(&approval_message("act-a1", &email(), draft, 0));
        assert!(v.contains("Assumes"), "missing assumes field: {v}");
        assert!(v.contains("free on the 14th"));
        assert!(v.contains("still scoped to Q4"));
        // The raw fence must never reach the card.
        assert!(!v.contains("aa:assumes"), "raw fence leaked: {v}");
        // Row-1 verbs untouched — the annotation is display-only.
        assert!(v.contains("aa:act-a1:approve"));
        assert!(v.contains("aa:act-a1:revise"));
    }

    #[test]
    fn assumes_marker_round_trips() {
        let draft = "Hi,\n\nThe 14th works.\n\nBest,\nN";
        let facts = vec![
            "you're free on the 14th - not verified against calendar".to_string(),
            "the kickoff is still scoped to Q4".to_string(),
        ];
        let marked = append_assumes_marker(draft, &facts);
        let (human, got) = split_assumes(&marked);
        assert_eq!(human, draft);
        assert_eq!(got, facts);
    }

    #[test]
    fn assumes_marker_with_no_facts_is_byte_identical() {
        let draft = "Just a normal reply.";
        assert_eq!(append_assumes_marker(draft, &[]), draft);
        assert_eq!(append_assumes_marker(draft, &["  ".to_string()]), draft);
        let (human, facts) = split_assumes(draft);
        assert_eq!(human, draft);
        assert!(facts.is_empty());
    }

    #[test]
    fn assumes_marker_caps_at_five_lines() {
        let facts: Vec<String> = (0..9).map(|i| format!("fact {i}")).collect();
        let (_, got) = split_assumes(&append_assumes_marker("body", &facts));
        assert_eq!(got.len(), MAX_ASSUMES);
    }

    #[test]
    fn malformed_assumes_fence_is_treated_as_absent() {
        // Open fence, no close ⇒ raw text back, no field on the card.
        let broken = format!("body\n\n{ASSUMES_OPEN}you're free on the 14th");
        let (human, facts) = split_assumes(&broken);
        assert_eq!(human, broken);
        assert!(facts.is_empty());
        let v = json(&approval_message("act-a2", &email(), &broken, 0));
        assert!(!v.contains("Assumes\""), "half-parsed fence rendered a field: {v}");
    }

    #[test]
    fn assumes_fence_is_spliced_so_later_markers_survive() {
        // Production ordering is body → assumes → [cc:] → needs-input. Every
        // one of them must still reach the card after both splitters run.
        let with_assumes = append_assumes_marker(
            "Hi,\n\nWorks for me.",
            &["you're free on the 14th".to_string()],
        );
        let with_cc = format!("{with_assumes}\n\n[cc: will@example.com]");
        let body = append_needs_input_marker(
            &with_cc,
            &[("share_doc".to_string(), "the pitch deck".to_string())],
        );

        let (human, needs) = split_needs_input(&body);
        let (human, facts) = split_assumes(&human);
        assert_eq!(needs.len(), 1);
        assert_eq!(facts, vec!["you're free on the 14th".to_string()]);
        assert!(human.contains("Works for me."));
        assert!(human.contains("[cc: will@example.com]"), "cc marker spliced away: {human}");

        let v = json(&approval_message("act-a3", &email(), &body, 0));
        assert!(v.contains("Assumes"));
        assert!(v.contains("free on the 14th"));
        assert!(v.contains("Needs your input"));
        assert!(v.contains("[cc: will@example.com]"));
        assert!(!v.contains("aa:assumes"));
        assert!(!v.contains("aa:needs-input"));
    }

    #[test]
    fn strip_assumes_for_send_also_drops_an_unclosed_fence() {
        // The tolerant splitter leaves a malformed fence in place; a body
        // headed for a real inbox must be scrubbed anyway.
        let closed = append_assumes_marker("Hello.", &["a guess".to_string()]);
        assert_eq!(strip_assumes_for_send(&closed), "Hello.");
        let unclosed = format!("Hello.\n\n{ASSUMES_OPEN}a guess");
        assert_eq!(strip_assumes_for_send(&unclosed), "Hello.");
        assert_eq!(strip_assumes_for_send("Hello."), "Hello.");
    }

    #[test]
    fn send_scrubber_removes_context_warnings_even_if_incomplete() {
        let needs=append_needs_input_marker("Hello.", &[("context".into(),"private source unavailable".into())]);
        assert_eq!(strip_assumes_for_send(&needs),"Hello.");
        assert_eq!(strip_assumes_for_send("Hello.\n\n<!--aa:needs-input\ncontext|private"),"Hello.");
        let both=append_needs_input_marker(&append_assumes_marker("Hello.",&["private assumption".into()]),&[("context".into(),"private source".into())]);
        assert_eq!(strip_assumes_for_send(&both),"Hello.");
    }

    #[test]
    fn send_scrubber_keeps_the_reply_around_a_one_line_leading_marker() {
        // Live 2026-11-02: the drafter put a single-line assumes comment
        // before the reply; Approve refused it as "empty after removing card
        // markers" and the owner could not send.
        let draft = "<!--aa:assumes The media is unreadable, so this is a generic acknowledgment.-->\nlemme check it out\n\n<!--aa:needs-input\ncontext|time limit\n-->";
        assert_eq!(strip_assumes_for_send(draft), "lemme check it out");
        assert_eq!(strip_assumes_for_send("Hi <!--aa:assumes guess--> there."), "Hi  there.");
    }

    #[test]
    fn fill_ask_modal_has_one_input_per_ask_keyed_by_kind() {
        let needs = vec![
            NeedsInput {
                kind: "scheduling".into(),
                text: "a 30-min call next week".into(),
            },
            NeedsInput {
                kind: "share_doc".into(),
                text: "the data room".into(),
            },
        ];
        let modal = fill_ask_modal("act-3", &needs);
        let v = serde_json::to_string(&modal).expect("modal serializes");
        assert!(v.contains("aa:act-3:fill_ask_modal"));
        assert!(v.contains("ask0:scheduling"));
        assert!(v.contains("ask1:share_doc"));
    }

    #[test]
    fn fill_feedback_lists_each_value_and_anti_placeholder_rule() {
        let filled = vec![
            (
                NeedsInput {
                    kind: "share_doc".into(),
                    text: "the Q4 deck".into(),
                },
                "https://drive.google.com/file/Q4".to_string(),
            ),
            (
                NeedsInput {
                    kind: "intro".into(),
                    text: "Sarah Chen".into(),
                },
                "Sure, happy to connect you.".to_string(),
            ),
        ];
        let fb = fill_feedback(&filled);
        assert!(fb.contains("Do NOT write a"));
        assert!(fb.contains("EXACTLY as given"));
        assert!(fb.contains("Document link"));
        assert!(fb.contains("the Q4 deck"));
        assert!(fb.contains("drive.google.com/file/Q4"));
        assert!(fb.contains("Introduction"));
        assert!(fb.contains("Sarah Chen"));
    }

    // ---------------------------------------------------------------------
    // #501: schedule row / scheduled notice / custom-time modal.
    // ---------------------------------------------------------------------

    /// Count action rows in a serialized CreateMessage.
    fn row_count(m: &CreateMessage) -> usize {
        let v: serde_json::Value =
            serde_json::from_str(&json(m)).expect("card json parses");
        v["components"].as_array().map(|a| a.len()).unwrap_or(0)
    }

    #[test]
    fn schedule_row_is_unconditional_even_at_cap() {
        // At the refine cap the quick-refine menu is dropped — but a gmail
        // card must STILL be schedulable (#501).
        let at_cap = json(&approval_message(
            "act-s1",
            &email(),
            "plain draft",
            MAX_REDRAFT_ITERATIONS,
        ));
        assert!(at_cap.contains("aa:act-s1:schedule_pick"));
        assert!(!at_cap.contains("quick_refine"), "cap must drop the menu");
        // And on a fresh card alongside the quick-refine menu.
        let fresh = json(&approval_message("act-s1", &email(), "plain draft", 0));
        assert!(fresh.contains("aa:act-s1:schedule_pick"));
        assert!(fresh.contains("quick_refine"));
    }

    /// #927 — Approve (which runs the merge) and Skip are the only verbs the
    /// merge handler implements, so they are the only ones rendered. The
    /// handler rejects the rest by kind, in case a stale card carries one.
    #[test]
    fn identity_merge_card_offers_only_approve_and_skip() {
        let mut e = email();
        e.kind = "identity_merge".into();
        let v = json(&approval_message("act-m1", &e, "evidence", 0));
        assert!(v.contains("aa:act-m1:approve") && v.contains("Approve & Merge"));
        assert!(v.contains("aa:act-m1:skip") && !v.contains(":revise"), "nothing to redraft");
        assert_eq!(row_count(&approval_message("a", &email(), "d", 0)), 3, "other kinds unchanged");
    }

    /// #2039 — a reschedule card is a provider write with nothing to
    /// redraft: Move meeting and Skip only.
    #[test]
    fn reschedule_card_offers_only_move_and_skip() {
        let mut e = email();
        e.platform = "gcal".into();
        e.kind = "reschedule".into();
        let v = json(&approval_message("act-r1", &e, "Move calendar event", 0));
        assert!(v.contains("aa:act-r1:approve") && v.contains("Move meeting"), "{v}");
        assert!(v.contains("aa:act-r1:skip") && !v.contains(":revise"), "nothing to redraft");
    }

    #[test]
    fn schedule_row_absent_on_unschedulable_cards() {
        // The scheduled pipeline is a deferred Gmail send_draft — cards the
        // engine could never fire must not offer the control (#501 review).
        for platform in ["discord", "slack", "telegram", "github", "gcal"] {
            let mut e = email();
            e.platform = platform.into();
            let v = json(&approval_message("act-s6", &e, "d", 0));
            assert!(
                !v.contains("schedule_pick"),
                "{platform} card must not carry the schedule row"
            );
            // The rest of the card is untouched.
            assert!(v.contains("aa:act-s6:approve"));
        }
        // LinkedIn rides platform "gmail" on legacy rows — the entity prefix
        // is the tell.
        let mut e = email();
        e.account_entity_id = Some("linkedin:urn123".into());
        let v = json(&approval_message("act-s6", &e, "d", 0));
        assert!(!v.contains("schedule_pick"), "linkedin-entity card gated");
        // #1375 — an operator-composed LinkedIn card has no entity id at all;
        // the platform column is the only tell, and it must gate too.
        let mut e = email();
        e.platform = "linkedin".into();
        e.account_entity_id = None;
        let v = json(&approval_message("act-s6", &e, "d", 0));
        assert!(!v.contains("schedule_pick"), "linkedin-platform card gated");
    }

    /// #1640 — iMessage cards (replies and composes) offer Schedule: the
    /// engine queues them for the Mac sender when due.
    #[test]
    fn schedule_row_present_on_imessage_cards() {
        for kind in ["dm", "compose"] {
            let mut e = email();
            e.platform = "imessage".into();
            e.kind = kind.into();
            e.account_entity_id = Some("imessage".into());
            let v = json(&approval_message("act-im", &e, "d", 0));
            assert!(v.contains("schedule_pick"), "imessage {kind} card offers Schedule");
        }
    }

    #[test]
    fn worst_case_card_is_four_rows_with_schedule_last() {
        // needs-input + under-cap: buttons + FillAsk + QuickRefine + Schedule
        // = 4 of Discord's 5 rows — the documented worst case.
        let marked = append_needs_input_marker(
            "draft",
            &[("share_doc".into(), "the deck".into())],
        );
        let msg = approval_message("act-s2", &email(), &marked, 0);
        assert_eq!(row_count(&msg), 4);
        let v = json(&msg);
        assert!(v.contains("aa:act-s2:schedule_pick"));
        assert!(v.contains("aa:act-s2:fill_ask"));
        assert!(v.contains("quick_refine"));
        // Plain fresh card: buttons + QuickRefine + Schedule = 3 rows.
        assert_eq!(row_count(&approval_message("a", &email(), "d", 0)), 3);
    }

    #[test]
    fn schedule_row_carries_all_symbolic_tokens() {
        let v = json(&approval_message("act-s3", &email(), "d", 0));
        let mut count = 0;
        for (_, value) in schedule_options() {
            assert!(v.contains(value), "missing schedule option value {value}");
            count += 1;
        }
        assert!(count <= 25, "Discord selects hold at most 25 options");
        assert!(v.contains("Schedule send… (times in "));
    }

    #[test]
    fn scheduled_notice_has_exactly_three_buttons_and_no_approve() {
        let msg = scheduled_notice_message(
            "act-s4",
            &email(),
            "Mon Sep 1, 9:00 AM",
            1_756_716_000_000,
            &email().from,
        );
        let v: serde_json::Value =
            serde_json::from_str(&json(&msg)).expect("notice json parses");
        let rows = v["components"].as_array().expect("components");
        assert_eq!(rows.len(), 1, "notice has ONE button row");
        let buttons = rows[0]["components"].as_array().expect("buttons");
        assert_eq!(buttons.len(), 3, "exactly Send now instead | Back to queue | Cancel");
        let s = json(&msg);
        assert!(s.contains("aa:act-s4:send_now"));
        assert!(s.contains("aa:act-s4:back_to_queue"));
        assert!(s.contains("aa:act-s4:cancel_schedule"));
        // Must NOT carry the approval-card verbs — the draft is already
        // approved-for-later.
        assert!(!s.contains(":approve"));
        assert!(!s.contains(":revise"));
        assert!(!s.contains(":skip"));
        assert!(s.contains("Mon Sep 1, 9:00 AM"));
        assert!(s.contains("This email is armed and will send automatically."));
        assert!(s.contains("<t:1756716000:F>"));
        assert!(s.contains("<t:1756716000:R>"));
        assert!(s.contains("Send now instead"));
    }

    #[test]
    fn scheduled_notice_renders_the_resolved_to_not_the_card_from() {
        // #473 routing override (#501 review): the notice must show the
        // ACTUAL recipient the caller resolved from the envelope, not the
        // card's From line.
        let msg = scheduled_notice_message("act-s7", &email(), "t", 1_700_000_000_000, "omer@example.com");
        let v = json(&msg);
        assert!(v.contains("omer@example.com"));
        assert!(!v.contains("peer@example.com"), "card From must not leak into To");
    }

    #[test]
    fn schedule_modal_has_single_when_input() {
        let modal = schedule_modal("act-s5");
        let v = serde_json::to_string(&modal).expect("modal serializes");
        assert!(v.contains("aa:act-s5:schedule_modal"));
        assert!(v.contains("\"when\""));
        assert!(v.contains("tomorrow 2pm pt"), "the placeholder shows a zone example");
    }

    /// #1203 — the recovery button carries the round-trippable Recompose
    /// custom_id keyed to the action, a single button, no other verbs.
    #[test]
    fn recompose_button_row_encodes_the_recompose_verb() {
        let row = recompose_button_row("act-r9");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&row).expect("row serializes"))
                .expect("row json parses");
        let buttons = v["components"].as_array().expect("buttons");
        assert_eq!(buttons.len(), 1, "exactly one Recompose button");
        let s = serde_json::to_string(&row).unwrap();
        assert!(s.contains("aa:act-r9:recompose"), "got: {s}");
        assert!(s.contains("Recompose"));
        // Must NOT carry any other card/notice verb.
        assert!(!s.contains(":approve"));
        assert!(!s.contains(":skip"));
        assert!(!s.contains(":back_to_queue"));
    }

    // ---------------------------------------------------------------------
    // #963: a long reply card must still list EVERY To/Cc recipient. The
    // envelope markers are the last lines of the draft, so the old
    // truncate-from-the-end chopped them off exactly when the chain was long.
    // ---------------------------------------------------------------------

    /// The embed description as Discord would receive it.
    fn description(m: &CreateMessage) -> String {
        let v: serde_json::Value = serde_json::from_str(&json(m)).expect("card json parses");
        v["embeds"][0]["description"]
            .as_str()
            .expect("embed has a description")
            .to_string()
    }

    const RECIPIENTS: [&str; 7] = [
        "gaurav@example.com",
        "rohit@example.com",
        "sanjay@example.com",
        "mahir@example.com",
        "chris@example.com",
        "casey@example.com",
        "chase@example.com",
    ];

    fn envelope_markers() -> String {
        format!(
            "[to: {}]\n[cc: {}]",
            RECIPIENTS[..4].join(", "),
            RECIPIENTS[4..].join(", ")
        )
    }

    /// Inbound quoted chain long enough to claim its half of the budget.
    fn long_inbound() -> String {
        "> quoted line from the chain\n".repeat(150)
    }

    fn long_draft() -> String {
        "Thanks all - here is the update on the rollout.\n".repeat(55)
    }

    #[test]
    fn long_reply_card_lists_every_recipient() {
        let mut e = email();
        e.body = long_inbound();
        let draft = format!("{}\n{}", long_draft(), envelope_markers());
        let d = description(&approval_message("act-e1", &e, &draft, 0));
        for addr in RECIPIENTS {
            assert!(
                d.contains(addr),
                "recipient {addr} dropped from the card: {d}"
            );
        }
        assert!(d.len() <= MAX_EMBED_DESCRIPTION);
        // The ellipsis lands in the prose, not in the recipient list.
        assert!(d.contains("Thanks all"));
        assert!(d.ends_with(']'));
    }

    #[test]
    fn markers_survive_alongside_the_other_two_carriers() {
        // Production ordering (#785): body → assumes → [to:]/[cc:] →
        // needs-input, under the same long-chain budget pressure.
        let with_assumes = append_assumes_marker(
            &long_draft(),
            &["the rollout date is still the 14th".into()],
        );
        let with_markers = format!("{with_assumes}\n{}", envelope_markers());
        let body = append_needs_input_marker(
            &with_markers,
            &[("share_doc".into(), "the rollout plan".into())],
        );
        let mut e = email();
        e.body = long_inbound();
        let msg = approval_message("act-e2", &e, &body, 0);
        let d = description(&msg);
        for addr in RECIPIENTS {
            assert!(
                d.contains(addr),
                "recipient {addr} dropped from the card: {d}"
            );
        }
        assert!(d.len() <= MAX_EMBED_DESCRIPTION);
        let v = json(&msg);
        assert!(v.contains("Assumes"));
        assert!(v.contains("Needs your input"));
        assert!(!v.contains("aa:assumes"));
        assert!(!v.contains("aa:needs-input"));
    }

    #[test]
    fn marker_free_long_draft_renders_exactly_as_before() {
        let budget = MAX_EMBED_DESCRIPTION - SEPARATOR.len();
        let inbound = long_inbound();
        let draft = long_draft();
        let email_part = truncate(&inbound, budget / 2);
        let legacy = format!(
            "{email_part}{SEPARATOR}{}",
            truncate(&draft, budget - email_part.len())
        );
        assert_eq!(format_body(&inbound, &draft), legacy);
    }

    /// `n` distinct corporate-looking addresses, ~37 bytes apiece.
    fn corporate_recipients(n: usize) -> Vec<String> {
        (0..n)
            .map(|i| format!("person.number{i:03}@northwind-example.com"))
            .collect()
    }

    #[test]
    fn a_reply_all_envelope_over_a_kilobyte_keeps_every_address() {
        // A 36-way corporate reply-all: the envelope alone runs past a KiB but
        // still fits the card, so every address has to render — no reserve cap
        // may clip the block short of the room actually available.
        let addrs = corporate_recipients(36);
        let markers = format!(
            "[to: {}]\n[cc: {}]",
            addrs[..6].join(", "),
            addrs[6..].join(", ")
        );
        assert!(markers.len() > 1024, "case must exercise a >1KiB envelope");
        let mut e = email();
        e.body = long_inbound();
        let draft = format!("{}\n{markers}", long_draft());
        let d = description(&approval_message("act-e3", &e, &draft, 0));
        for addr in &addrs {
            assert!(d.contains(addr), "recipient {addr} dropped from the card");
        }
        assert!(!d.contains("more)]"), "nothing was hidden, so claim nothing");
        assert!(d.len() <= MAX_EMBED_DESCRIPTION);
    }

    #[test]
    fn a_long_to_list_beside_a_short_cc_keeps_both_whole() {
        // ~2KiB of `[to:]` under a one-address `[cc:]`. The block is fitted as
        // a whole and clears the reservation, so neither line may be touched —
        // a per-line share would have clipped the To list to about half.
        let addrs = corporate_recipients(52);
        let markers = format!("[to: {}]\n[cc: {}]", addrs.join(", "), addrs[0]);
        assert!(markers.len() > 2000, "case must exercise a ~2KiB [to:] line");
        let mut e = email();
        e.body = long_inbound();
        let draft = format!("{}\n{markers}", long_draft());
        let d = description(&approval_message("act-e6", &e, &draft, 0));
        assert!(d.ends_with(&markers), "the whole envelope must survive: {d}");
        assert!(d.contains("Thanks all"), "the draft prose must still be shown");
        assert!(d.len() <= MAX_EMBED_DESCRIPTION);
    }

    #[test]
    fn a_short_marker_line_hands_its_slack_to_the_long_one() {
        // Once the block really does overflow, the reservation is shared
        // max-min fairly rather than in equal per-line slices: the `[cc:]`
        // needs 43 of 1000 bytes, so the `[to:]` above it must get the rest.
        let addrs = corporate_recipients(40);
        let cc = format!("[cc: {}]", addrs[0]);
        let fitted = fit_markers(&format!("[to: {}]\n{cc}", addrs.join(", ")), 1000);
        assert!(fitted.len() <= 1000);
        assert!(fitted.ends_with(&cc), "the short line stays whole: {fitted}");
        let to = fitted.lines().next().expect("the [to:] line survives");
        assert!(to.len() > 900, "[to:] got only {} bytes", to.len());
    }

    #[test]
    fn a_list_too_long_for_the_card_reports_what_it_hid() {
        // Only an envelope that cannot fit the embed at all loses addresses,
        // and then the card states the count instead of trailing off.
        let addrs = corporate_recipients(400);
        let draft = format!("{}\n[cc: {}]", long_draft(), addrs.join(", "));
        let mut e = email();
        e.body = long_inbound();
        let d = description(&approval_message("act-e4", &e, &draft, 0));
        assert!(d.len() <= MAX_EMBED_DESCRIPTION);
        let line = d.lines().last().expect("card ends with the marker line");
        let hidden: usize = line
            .rsplit_once("(+")
            .and_then(|(_, tail)| tail.strip_suffix(" more)]"))
            .expect("an over-long list states its overflow")
            .parse()
            .expect("the overflow count is a number");
        let shown = line.matches("@northwind-example.com").count();
        assert_eq!(shown + hidden, addrs.len(), "the count must be truthful");
        assert!(shown > 0, "some recipients must still be visible");
    }

    #[test]
    fn a_giant_envelope_still_leaves_the_draft_on_the_card() {
        // The recipient list may never crowd out the draft itself: approving a
        // reply you cannot read is worse than a shortened Cc. However long the
        // envelope, both halves of the card keep their room.
        let addrs = corporate_recipients(400);
        let draft = format!("{}\n[cc: {}]", long_draft(), addrs.join(", "));
        let mut e = email();
        e.body = long_inbound();
        let d = description(&approval_message("act-e5", &e, &draft, 0));
        let (inbound, reply) = d.split_once(SEPARATOR).expect("card has both halves");
        assert!(
            inbound.contains("quoted line from the chain"),
            "the inbound mail must still be shown: {d}"
        );
        assert!(
            reply.contains("Thanks all"),
            "the draft prose must still be shown: {d}"
        );
        assert!(d.len() <= MAX_EMBED_DESCRIPTION);
    }

    #[test]
    fn shortening_a_list_never_splits_a_name_on_its_own_comma() {
        // `"Doe, Jane" <…>` is ONE recipient. A bare comma scan sees two,
        // which both mis-states the hidden count and can end the line on
        // half a name.
        let line = r#"[cc: "Doe, Jane" <jane@example.com>, "Roe, Rick" <rick@example.com>, ann@example.com]"#;
        let one = r#"[cc: "Doe, Jane" <jane@example.com> (+2 more)]"#;
        assert_eq!(shorten_marker_line(line, one.len()), one);
        // Not even one whole recipient fits ⇒ drop the line rather than
        // render a fragment of a name.
        assert_eq!(shorten_marker_line(line, 20), "");
        // A single-valued marker has no recipient boundaries at all, so it
        // gets an ellipsis instead of an invented "(+N more)".
        let subject = "[subject: Rollout, phase two, and the follow-up]";
        assert!(!shorten_marker_line(subject, 30).contains("more)"));
    }

    #[test]
    fn only_trailing_marker_lines_are_lifted() {
        // A body line that merely looks like a marker stays in the prose: the
        // scan stops at the first non-marker line from the end.
        let draft = "Hi,\n\n[to: earlier@example.com]\nstill body\n\n[cc: a@example.com]";
        let (prose, markers) = split_trailing_envelope_markers(draft);
        assert_eq!(markers, "[cc: a@example.com]");
        assert!(prose.contains("[to: earlier@example.com]"));
        assert!(prose.contains("still body"));
        // No trailing markers ⇒ the draft comes back untouched.
        let plain = "Hi,\n\nSee you then.\n";
        let (prose, markers) = split_trailing_envelope_markers(plain);
        assert_eq!(prose, plain);
        assert!(markers.is_empty());
        // A bracketed line that isn't an envelope name is prose.
        let (prose, markers) = split_trailing_envelope_markers("body\n[note: hi]");
        assert_eq!(prose, "body\n[note: hi]");
        assert!(markers.is_empty());
    }

    // ---------------------------------------------------------------------
    // #1190: the Revise result must be unmistakable in both directions — a
    // durable ⚠️ notice when no card is produced, a 🔁 header when one is.
    // ---------------------------------------------------------------------

    #[test]
    fn revise_failure_notice_is_a_distinct_warning_with_no_buttons() {
        let e = email();
        let v = json(&revise_failure_notice(
            Some(&e),
            "Failed: provider refused the redraft",
        ));
        // Content-only ⚠️ — carries the warning marker and names the draft.
        assert!(v.contains("\u{26A0}"), "must carry the ⚠️ marker: {v}");
        assert!(v.contains("Re: hi"), "must name the affected draft subject: {v}");
        // No buttons and no action custom_id — it is a plain notice, not a card.
        assert!(!v.contains("aa:"), "notice must carry no action custom_id: {v}");
        let parsed: serde_json::Value =
            serde_json::from_str(&v).expect("notice json parses");
        assert!(
            parsed["components"]
                .as_array()
                .map(|a| a.is_empty())
                .unwrap_or(true),
            "notice must have no component rows: {v}"
        );
        // Distinct from the 🚩 triage flag so a coincidental notice can never be
        // read as this result and vice versa.
        let flag = json(&flag_notice_message(&e, "important sender"));
        assert!(flag.contains("\u{1F6A9}"), "flag notice keeps its 🚩");
        assert!(
            !v.contains("\u{1F6A9}"),
            "revise notice must not use the 🚩 flag glyph: {v}"
        );
    }

    #[test]
    fn revise_failure_notice_still_warns_without_a_snapshot() {
        // #1190 — a NotFound outcome has no pre-revise snapshot, so no subject
        // is available; the notice must still carry the durable ⚠️ warning
        // rather than degrade to nothing (the silent-failure the issue reports).
        let v = json(&revise_failure_notice(None, "Draft/action not found"));
        assert!(v.contains("\u{26A0}"), "subject-less notice keeps the ⚠️: {v}");
        assert!(
            v.contains("produced no new draft"),
            "subject-less notice keeps its explanation: {v}"
        );
        assert!(
            !v.contains("\u{1F6A9}"),
            "revise notice must not use the 🚩 flag glyph: {v}"
        );
    }

    #[test]
    fn revise_result_prefix_is_a_header_that_never_clobbers_the_card() {
        let prefix = revise_result_prefix();
        assert!(!prefix.is_empty(), "the result header must be non-empty");
        // The reposted card is `.embed().components()` only — it must NOT set
        // `content`, or prepending the prefix via `.content()` would clobber it.
        let card: serde_json::Value =
            serde_json::from_str(&json(&approval_message("act-1190", &email(), "draft", 0)))
                .expect("card json parses");
        assert!(
            card.get("content").map(|c| c.is_null()).unwrap_or(true),
            "approval_message must not set content, else the prefix clobbers it: {card}"
        );
    }

    #[test]
    fn label_for_covers_all_kinds() {
        assert_eq!(label_for("scheduling"), "Proposed meeting time");
        assert_eq!(label_for("calendly"), "Booking link");
        assert_eq!(label_for("meeting_link"), "Video-call link");
        assert_eq!(label_for("share_doc"), "Document link");
        assert_eq!(label_for("intro"), "Introduction");
        assert_eq!(label_for("???"), "Detail");
    }

    /// #1738 — a group reply card lists every member it will go to.
    #[test]
    fn imessage_group_card_shows_every_member_in_to() {
        let field_names = |e: &Email| -> Vec<String> {
            let v: serde_json::Value =
                serde_json::from_str(&json(&approval_message("act-g1", e, "yes", 0))).unwrap();
            v["embeds"][0]["fields"].as_array().unwrap().iter()
                .map(|f| format!("{}={}", f["name"].as_str().unwrap(), f["value"].as_str().unwrap()))
                .collect()
        };
        let mut e = email();
        e.platform = "imessage".into();
        e.from = "+15555550100".into(); // pii-ok synthetic
        e.subject = "iMessage group: Ski Trip".into();
        e.to = "+15555550100, +15555550111".into(); // pii-ok synthetic
        let names = field_names(&e);
        assert!(names.contains(&"To (group)=+15555550100, +15555550111".to_string()), "{names:?}"); // pii-ok synthetic
        assert!(names.iter().any(|n| n.starts_with("From=")), "{names:?}");
        e.to.clear();
        assert!(!field_names(&e).iter().any(|n| n.starts_with("To")), "1:1 cards unchanged");
        // #1764 — WhatsApp archive group cards render the same field.
        e.platform = "whatsapp".into();
        e.subject = "WhatsApp group: Ski Trip".into();
        e.to = "Jo <+15555550100>, Ana <+15555550111>".into(); // pii-ok synthetic
        assert!(field_names(&e).contains(&"To (group)=Jo <+15555550100>, Ana <+15555550111>".to_string())); // pii-ok synthetic
    }

    /// #1635 — a composed message (Slack/iMessage `kind = compose`) has no
    /// inbound: the address field is the recipient and the card shows the
    /// draft alone, with the same verbs as a reply card.
    #[test]
    fn composed_card_labels_the_recipient_to_and_shows_the_draft_alone() {
        let mut e = email();
        e.kind = "compose".into();
        e.platform = "imessage".into();
        e.from = "Jane Doe <+15555550100>".into(); // pii-ok synthetic
        e.subject = "New iMessage to Jane Doe".into();
        e.body = "owner original instruction".into();
        let v: serde_json::Value =
            serde_json::from_str(&json(&approval_message("act-c1", &e, "running late, 10 min", 0)))
                .unwrap();
        let embed = &v["embeds"][0];
        assert_eq!(embed["title"], "New message · iMessage");
        let names: Vec<&str> = embed["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"To"), "{names:?}");
        assert!(!names.contains(&"From"), "{names:?}");
        assert_eq!(embed["description"], "running late, 10 min");
        let s = v.to_string();
        assert!(s.contains("aa:act-c1:approve") && s.contains("aa:act-c1:revise") && s.contains("aa:act-c1:skip"));
        // A reply card is untouched: From, and the inbound above the separator.
        let reply: serde_json::Value =
            serde_json::from_str(&json(&approval_message("act-r1", &email(), "ok", 0))).unwrap();
        assert_eq!(reply["embeds"][0]["fields"][0]["name"], "From");
        assert!(reply["embeds"][0]["description"].as_str().unwrap().contains("— DRAFT —"));
    }

    /// #2283 — an SMS/RCS compose shows its service in the title and To.
    #[test]
    fn composed_sms_card_names_the_service_before_approval() {
        let mut e = email();
        e.kind = "compose".into();
        e.platform = "imessage".into();
        e.from = "Sam Lee <+15555550141> · via SMS (Android)".into(); // pii-ok synthetic
        let v: serde_json::Value =
            serde_json::from_str(&json(&approval_message("act-c2", &e, "on my way", 0))).unwrap();
        let embed = &v["embeds"][0];
        assert_eq!(embed["title"], "New message · SMS (Android)");
        assert_eq!(embed["fields"][0]["name"], "To");
        assert!(embed["fields"][0]["value"].as_str().unwrap().ends_with("SMS (Android)"));
    }

    // ---------------------------------------------------------------------
    // #2426: every Discord renderer that quotes an inbound body renders the
    // Discord-only projection, so HTML mail and MIME containers read as text.
    // ---------------------------------------------------------------------

    /// An HTML-only newsletter-shaped body: suppressed document sections, an
    /// entity, and a link whose destination differs from its label.
    const HTML_INBOUND: &str = concat!(
        "<!doctype html><html><head><title>Title noise</title>",
        "<style>.brand { color: #fff }</style>",
        "<script>track('open')</script></head><body><p>Terms &amp; pricing ",
        r#"are <a href="https://billing.example.test/q4-plan">on the plan page</a>.</p>"#,
        "</body></html>",
    );

    /// A `multipart/alternative` body carrying both alternatives.
    const MULTIPART_INBOUND: &str = concat!(
        "Content-Type: multipart/alternative; boundary=\"ab-1\"\r\n\r\n",
        "--ab-1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n",
        "The plain alternative the sender wrote.\r\n",
        "--ab-1\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
        "<p>The derived HTML alternative.</p>\r\n--ab-1--\r\n",
    );

    /// The edited card's embed description as Discord would receive it.
    fn edit_description(m: &EditMessage) -> String {
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(m).expect("EditMessage serializes"))
                .expect("edit json parses");
        v["embeds"][0]["description"]
            .as_str()
            .expect("embed has a description")
            .to_string()
    }

    #[test]
    fn html_only_inbound_reads_as_text_on_the_posted_and_edited_card() {
        let mut e = email();
        e.body = HTML_INBOUND.into();
        let posted = description(&approval_message("act-h1", &e, "Confirmed, thanks.", 0));
        let edited = edit_description(&approval_edit_message("act-h1", &e, "Confirmed, thanks.", 0));
        for d in [&posted, &edited] {
            assert!(d.contains("Terms & pricing"), "entities stay decoded: {d}");
            assert!(!d.contains('<') && !d.contains('>'), "no markup reaches Discord: {d}");
            assert!(!d.contains("Title noise"), "<head> content is dropped: {d}");
            assert!(!d.contains("color:"), "<style> content is dropped: {d}");
            assert!(!d.contains("track("), "<script> content is dropped: {d}");
            assert!(
                d.contains("on the plan page") && d.contains("https://billing.example.test/q4-plan"),
                "a differing link destination stays readable: {d}"
            );
            assert!(d.contains(SEPARATOR), "the draft separator is unchanged: {d}");
            assert!(d.contains("Confirmed, thanks."));
            assert!(d.len() <= MAX_EMBED_DESCRIPTION);
        }
        assert_eq!(posted, edited, "a redrawn card still matches a fresh one");
        assert_eq!(e.body, HTML_INBOUND, "the stored body is never rewritten");
    }

    #[test]
    fn multipart_inbound_shows_the_plain_text_alternative() {
        let mut e = email();
        e.body = MULTIPART_INBOUND.into();
        let posted = description(&approval_message("act-h2", &e, "Noted.", 0));
        let edited = edit_description(&approval_edit_message("act-h2", &e, "Noted.", 0));
        for d in [&posted, &edited] {
            assert!(
                d.contains("The plain alternative the sender wrote."),
                "the sender's plain part is what Discord shows: {d}"
            );
            assert!(
                !d.contains("derived HTML alternative"),
                "the HTML alternative is not used when plain text exists: {d}"
            );
            assert!(!d.contains("Content-Type"), "MIME headers never render: {d}");
            assert!(!d.contains("ab-1"), "MIME boundaries never render: {d}");
        }
        assert_eq!(e.body, MULTIPART_INBOUND, "the stored body is never rewritten");
    }

    #[test]
    fn plain_text_inbound_and_truncation_are_untouched_by_the_projection() {
        // The projection is a no-op for plain text, so the pre-#2426 card is
        // byte-identical — including the long-chain truncation budget.
        let mut e = email();
        assert_eq!(
            description(&approval_message("act-h3", &e, "ok", 0)),
            format!("the inbound message{SEPARATOR}ok")
        );
        e.body = long_inbound();
        let draft = long_draft();
        assert_eq!(
            description(&approval_message("act-h4", &e, &draft, 0)),
            format_body(&long_inbound(), &draft)
        );
        // An HTML body long enough to overflow still fits the embed.
        e.body = format!("<p>{}</p>", "overlong html paragraph ".repeat(500));
        let d = description(&approval_message("act-h5", &e, &draft, 0));
        assert!(d.len() <= MAX_EMBED_DESCRIPTION, "{} bytes", d.len());
    }

    /// A MIME container is projected whether the sender transmitted it with
    /// CRLF or LF line endings.
    #[test]
    fn multipart_inbound_is_projected_for_either_line_ending() {
        let mut e = email();
        e.body = MULTIPART_INBOUND.replace("\r\n", "\n");
        let d = description(&approval_message("act-h6", &e, "Noted.", 0));
        assert!(d.contains("The plain alternative the sender wrote."), "{d}");
        assert!(!d.contains("Content-Type"), "MIME headers never render: {d}");
        assert!(!d.contains("ab-1"), "MIME boundaries never render: {d}");
    }

    // ---------------------------------------------------------------------
    // #3108: conversation controls on reply cards.
    // ---------------------------------------------------------------------

    fn card_rows(e: &Email, draft: &str, base: Option<&str>) -> Vec<serde_json::Value> {
        let (_, rows) = card_embed_and_rows("act-c", e, draft, 0, base);
        rows.iter().map(|r| serde_json::to_value(r).expect("row serializes")).collect()
    }

    fn buttons(row: &serde_json::Value) -> Vec<serde_json::Value> {
        row["components"].as_array().cloned().unwrap_or_default()
    }

    #[test]
    fn reply_card_links_the_conversation_when_a_public_url_is_set() {
        let rows = card_rows(&email(), "Sounds good.", Some("https://jarvis.example"));
        let first = buttons(&rows[0]);
        let link = first.iter().find(|b| b["label"] == "View conversation").expect("link button");
        assert_eq!(link["style"], 5, "link style");
        assert_eq!(link["url"], "https://jarvis.example/web?pane=approvals&action=act-c&view=conversation");
        assert!(first.iter().any(|b| b["custom_id"] == "aa:act-c:show_conv"));
        assert_eq!(first.len(), 5);
    }

    #[test]
    fn no_public_url_means_no_link_button() {
        let rows = card_rows(&email(), "Sounds good.", None);
        let all = serde_json::to_string(&rows).unwrap();
        assert!(!all.contains("View conversation"));
        assert!(!all.contains("\"url\""));
        assert!(all.contains("aa:act-c:show_conv"), "the ephemeral button needs no URL");
    }

    #[test]
    fn conversation_controls_respect_discord_row_limits_on_the_fullest_card() {
        // Needs-input + quick refine + schedule: the most rows a card has.
        let marked = append_needs_input_marker("Hi,\n\nN", &[("share_doc".into(), "the deck".into())]);
        let rows = card_rows(&email(), &marked, Some("https://jarvis.example"));
        assert!(rows.len() <= 5, "{} rows", rows.len());
        for row in &rows {
            assert!(buttons(row).len() <= MAX_BUTTONS_PER_ROW);
        }
        let all = serde_json::to_string(&rows).unwrap();
        assert!(all.contains("View conversation") && all.contains("aa:act-c:show_conv"));
    }

    #[test]
    fn every_reply_platform_gets_the_controls() {
        for platform in ["gmail", "imessage", "slack", "whatsapp", "instagram", "linkedin", "discord", "telegram"] {
            let mut e = email();
            e.platform = platform.into();
            let all = serde_json::to_string(&card_rows(&e, "ok", Some("https://j.example"))).unwrap();
            assert!(all.contains("View conversation"), "{platform}");
            assert!(all.contains("aa:act-c:show_conv"), "{platform}");
        }
    }

    #[test]
    fn compose_card_gets_the_link_but_no_thread_button() {
        let mut e = email();
        e.kind = "compose".into();
        e.platform = "imessage".into();
        let all = serde_json::to_string(&card_rows(&e, "hey", Some("https://j.example"))).unwrap();
        assert!(all.contains("View conversation"));
        assert!(!all.contains("show_conv"));
    }

    #[test]
    fn non_reply_cards_keep_their_two_buttons() {
        let mut e = email();
        e.kind = "rsvp".into();
        let rows = card_rows(&e, "{}", Some("https://j.example"));
        assert_eq!(rows.len(), 1);
        assert_eq!(buttons(&rows[0]).len(), 2);
    }
}
