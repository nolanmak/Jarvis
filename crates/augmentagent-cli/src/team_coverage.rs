//! #1700 — the reconcile sweep's teammate-coverage rule for email cards.
//!
//! A pending email card C (inbound I from asker S, inbound time t0) is
//! *covered* when some stored message M satisfies ALL of:
//! 1. M is on C's thread in the same mailbox;
//! 2. M's sender classifies as a rostered teammate (#1698);
//! 3. M arrived strictly after t0;
//! 4. S is in M's To ∪ Cc — the teammate answered the asker, not just the
//!    owner internally;
//! 5. M does not hand the request back to the owner. The triage agent's
//!    verdict on M decides: `reply` (the owner must act) never covers;
//!    `flag`/`skip` (no reply needed from the owner) pass even when M names
//!    the owner. Only an untriaged M falls back to the alias rule: its new
//!    text (quoted history stripped) must name no owner alias;
//! 6. M's recipients are known (#1699). Unknown never covers.
//!
//! Inert unless the roster AND the owner aliases are configured: without
//! aliases the untriaged fallback cannot be checked, so the rule refuses to
//! run rather than retire hand-backs. `AUGMENTAGENT_TEAM_COVERAGE` selects
//! `off | shadow | on`, default `on` (cards retire on the next sweep, with
//! Recompose to undo); `shadow` records decisions without retiring.

use augmentagent_messages::team::{OwnerIdentities, TeamRoster};
use augmentagent_store::{PendingActionRow, Store};

pub const MODE_ENV: &str = "AUGMENTAGENT_TEAM_COVERAGE";
pub const ALIASES_ENV: &str = "AUGMENTAGENT_OWNER_ALIASES";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    Shadow,
    On,
}

impl Mode {
    /// Unset or unrecognised → `On` (the owner's default). `shadow` records
    /// decisions without retiring; `off` disables the rule.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|r| r.trim().to_ascii_lowercase()).as_deref() {
            Some("shadow") => Mode::Shadow,
            Some("off") => Mode::Off,
            _ => Mode::On,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Shadow => "shadow",
            Mode::On => "on",
        }
    }
}

pub struct Config {
    pub mode: Mode,
    pub roster: TeamRoster,
    pub owner: OwnerIdentities,
    pub aliases: Vec<String>,
}

impl Config {
    /// From the environment plus the owner's connected mailboxes.
    pub fn from_env(store: &Store) -> Self {
        let mut owner_ids: Vec<String> = Vec::new();
        match store.get_active_gmail_accounts() {
            Ok(accounts) => {
                for a in accounts {
                    owner_ids.push(a.entity_id);
                    if !a.email.is_empty() {
                        owner_ids.push(a.email);
                    }
                }
            }
            Err(e) => tracing::warn!("team coverage: loading owner accounts failed: {e:#}"),
        }
        Config {
            mode: Mode::parse(std::env::var(MODE_ENV).ok().as_deref()),
            roster: TeamRoster::from_env(),
            owner: OwnerIdentities::new(owner_ids),
            aliases: std::env::var(ALIASES_ENV)
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(String::from)
                .collect(),
        }
    }

    /// Whether the rule may run at all.
    pub fn active(&self) -> bool {
        self.mode != Mode::Off && !self.roster.is_empty() && !self.aliases.is_empty()
    }
}

/// The message that covered a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coverage {
    pub teammate: String,
    pub covering_message_id: String,
    pub covered_at_ms: i64,
}

/// Body with quoted reply history removed (Gmail `On … wrote:`, `>` lines,
/// Outlook `-----Original Message-----` / `From:`+`Sent:` headers).
pub fn new_text(body: &str) -> String {
    let text = augmentagent_channel_email::sigextract::strip_quoted_reply(body);
    let lines: Vec<&str> = text.lines().collect();
    let cut = lines.iter().enumerate().position(|(i, l)| {
        let l = l.trim();
        l.starts_with("-----Original Message-----")
            || l.starts_with("________________________________")
            || (l.starts_with("From:")
                && lines.get(i + 1).is_some_and(|n| n.trim_start().starts_with("Sent:")))
    });
    lines[..cut.unwrap_or(lines.len())].join("\n").trim().to_string()
}

/// Whole-word, case-insensitive alias match (multi-word aliases allowed).
pub fn mentions_alias(text: &str, aliases: &[String]) -> bool {
    let words = |s: &str| -> String {
        let normalized: String = s
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect();
        format!(" {} ", normalized.split_whitespace().collect::<Vec<_>>().join(" "))
    };
    let haystack = words(text);
    aliases.iter().any(|a| {
        let needle = words(a);
        needle.trim() != "" && haystack.contains(&needle)
    })
}

/// Platforms the rule supports. Email, plus the chat adapters that can raise
/// a card for a group conversation AND store every group member's messages
/// with sender, time and the card's thread id (#1701 inventory). iMessage
/// joined with group reply cards (#1738), WhatsApp archive cards with #1766
/// (senders stored as `Name <+phone>` once the exporter maps `@lid`),
/// Instagram and SocialAPI with #1721 (per-message senders plus a persisted
/// group/1:1 verdict, gated by
/// [`augmentagent_store::team_coverage::CLASSIFIED_CHAT_PLATFORMS`]).
/// LinkedIn drops groups before drafting. Twitter states nothing about group
/// vs 1:1 (docs/twitter-protocol.md), so it stays inert here.
pub const CHAT_PLATFORMS: [&str; 7] =
    ["slack", "discord", "telegram", "imessage", "whatsapp", "instagram", "socialapi"];

pub fn supported(platform: &str) -> bool {
    platform == augmentagent_channel_email::inbound::PLATFORM || CHAT_PLATFORMS.contains(&platform)
}

/// A stored message time in ms: RFC 2822 / RFC 3339 / epoch (s or ms), or a
/// Slack `ts` (`"1700000000.000100"`). `0` when unparseable.
pub fn message_time_ms(raw: &str) -> i64 {
    let ms = augmentagent_channel_email::outbound::parse_rfc2822_or_ms(raw);
    if ms != 0 {
        return ms;
    }
    augmentagent_store::slack_ingest::ts_order(raw.trim())
        .and_then(|(secs, micros)| i64::try_from(secs * 1000 + micros / 1000).ok())
        .unwrap_or(0)
}

/// A conversation id that is 1:1 by construction: Slack `D…` channels,
/// positive Telegram chat ids, iMessage threads keyed by a person's phone or
/// email (groups are keyed by a chat id), and every WhatsApp thread outside the
/// archive's group namespace. The rule never runs on these.
fn one_to_one_by_id(platform: &str, thread: &str) -> bool {
    match platform {
        "slack" => thread.starts_with('D'),
        "telegram" => thread.parse::<i64>().is_ok_and(|id| id > 0),
        // Only the archive raises a WhatsApp group card with every member's
        // messages stored; the live bridge drops groups, so a thread outside
        // `whatsapp-history:` is 1:1 as far as this rule is concerned.
        "whatsapp" => !thread
            .strip_prefix(augmentagent_channel_whatsapp_history::THREAD_PREFIX)
            .is_some_and(|jid| jid.ends_with("@g.us")),
        // Same handle shape the iMessage allowlist treats as a person.
        "imessage" => thread.strip_prefix("imessage:").is_none_or(|id| {
            id.strip_prefix('+').is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                || id.contains('@')
        }),
        _ => false,
    }
}

/// Structured `<@ID>` / `<@!ID>` / `<@ID|name>` mentions as canonical handles.
fn structured_mentions(platform: &str, body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find("<@") {
        rest = &rest[i + 2..];
        let Some(end) = rest.find('>') else { break };
        let id = rest[..end].trim_start_matches(['!', '&']).split('|').next().unwrap_or("");
        if !id.is_empty() {
            out.push(augmentagent_messages::handles::canonical(&format!("{platform}:{id}")));
        }
        rest = &rest[end..];
    }
    out
}

/// Whether one card is covered. `after_ms` is the card's inbound bound
/// (receivedAt, else createdAt — the same bound Rule 1 uses).
///
/// Email: conditions 1–6 in the module docs. Group chat (#1701): 1–3 and 5
/// apply; 4 holds by construction (every member sees a group message) except
/// that a Slack thread reply must be in the asker's thread; 6 has no chat
/// analogue. On top of that a chat message never covers when it is from the
/// asker themself or structurally mentions anyone but the asker or a
/// teammate (the owner included), and 1:1 conversations are exempt.
pub fn find_coverage(
    store: &Store,
    row: &PendingActionRow,
    after_ms: i64,
    cfg: &Config,
) -> anyhow::Result<Option<Coverage>> {
    use augmentagent_messages::{handles, team::TeamClass};

    let (Some(thread), Some(account)) = (row.thread_id.as_deref(), row.account_entity_id.as_deref())
    else {
        return Ok(None);
    };
    let email = row.platform == augmentagent_channel_email::inbound::PLATFORM;
    if !supported(&row.platform) || one_to_one_by_id(&row.platform, thread) {
        return Ok(None);
    }
    // #1721 — adapters with no group/1:1 id shape must have said so when the
    // row was stored. Unclassified (legacy, webhook-only, malformed) never
    // retires a card.
    if !store.clears_group_gate(&row.platform, &row.message_id)? {
        return Ok(None);
    }
    let asker_addr = augmentagent_store::recipients::parse_addresses(&row.from_email).into_iter().next();
    if email && asker_addr.is_none() {
        return Ok(None);
    }
    let asker_handle = handles::canonical(&row.from_email);
    let card_thread = if row.platform == "slack" {
        store.slack_thread_position(&row.message_id)?.map(|(root, _)| root)
    } else {
        None
    };

    let mut best: Option<Coverage> = None;
    for m in store.thread_messages_in_mailbox(thread, account)? {
        let TeamClass::Teammate { label } = cfg.roster.classify(&m.from, &cfg.owner) else {
            continue;
        };
        let at = message_time_ms(&m.received_at);
        if at <= 0 || at <= after_ms {
            continue;
        }
        if email {
            let Some(r) = &m.recipients else {
                continue;
            };
            let asker = asker_addr.as_deref().unwrap_or_default();
            if !r.to.iter().chain(&r.cc).any(|a| a == asker) {
                continue;
            }
        } else {
            if handles::canonical(&m.from) == asker_handle {
                continue;
            }
            let foreign_mention = structured_mentions(&row.platform, &m.body).iter().any(|h| {
                *h != asker_handle
                    && !matches!(cfg.roster.classify(h, &cfg.owner), TeamClass::Teammate { .. })
            });
            if foreign_mention {
                continue;
            }
            if row.platform == "slack" {
                if let Some((root, true)) = store.slack_thread_position(&m.message_id)? {
                    if card_thread.as_deref() != Some(root.as_str()) {
                        continue;
                    }
                }
            }
        }
        // Hand-back check. The triage agent already read M with the
        // conversation in view: `reply` means the owner still has to act,
        // `flag`/`skip` mean no reply is needed from them. Its verdict
        // decides; the alias rule only stands in for untriaged messages.
        match m.triage.as_deref() {
            Some("reply") => continue,
            Some("flag" | "skip") => {}
            _ if mentions_alias(&new_text(&m.body), &cfg.aliases) => continue,
            _ => {}
        }
        // Earliest covering message: the moment the asker was answered.
        if best.as_ref().is_none_or(|b| at < b.covered_at_ms) {
            best = Some(Coverage { teammate: label, covering_message_id: m.message_id, covered_at_ms: at });
        }
    }
    Ok(best)
}

// ---- #1702: decision report and owner review ----

/// Report totals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub decisions: usize,
    pub reviewed: usize,
    pub wrong: usize,
    pub replied_anyway: usize,
    /// Earliest decision in the window; shadow mode started no later.
    pub first_decided_ms: Option<i64>,
}

pub fn summarize(rows: &[augmentagent_store::team_coverage::TeamCoverageReportRow]) -> Summary {
    Summary {
        decisions: rows.len(),
        reviewed: rows.iter().filter(|r| r.review.is_some()).count(),
        wrong: rows.iter().filter(|r| r.review.as_deref() == Some("wrong")).count(),
        replied_anyway: rows.iter().filter(|r| r.owner_replied_anyway).count(),
        first_decided_ms: rows.iter().map(|r| r.decision.decided_at_ms).min(),
    }
}

/// One-line health summary (autopr-health style).
pub fn summary_line(s: &Summary) -> String {
    format!(
        "team-coverage: {} decision(s), {} reviewed, {} wrong, {} replied-anyway",
        s.decisions, s.reviewed, s.wrong, s.replied_anyway
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::{ActionStatus, ConversationKind, Email};

    const ASKER: &str = "Dana Rivera <dana@labs.example.com>"; // pii-ok: synthetic
    const T0: &str = "2026-01-01T00:00:00Z";
    const AFTER: &str = "2026-01-02T00:00:00Z";

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data.db")).unwrap();
        (dir, store)
    }

    fn cfg(mode: Mode) -> Config {
        Config {
            mode,
            roster: TeamRoster::parse("Ana=ana@team.example.net"),
            owner: OwnerIdentities::new(["owner@example.com"]),
            aliases: vec!["Sam".into(), "Sam Owner".into()],
        }
    }

    fn upsert(store: &Store, id: &str, from: &str, to: &str, cc: &str, date: &str, body: &str) {
        store
            .upsert_email(&Email {
                message_id: id.into(),
                thread_id: Some("T1".into()),
                from: from.into(),
                to: to.into(),
                cc: cc.into(),
                attachments: Vec::new(),
                subject: "Proposal".into(),
                body: body.into(),
                date: date.into(),
                account_entity_id: Some("acc".into()),
                platform: "gmail".into(),
                kind: "dm".into(),
            })
            .unwrap();
    }

    /// The owner's pending card for the asker's inbound at T0.
    fn seed_card(store: &Store, id: &str, date: &str) -> String {
        upsert(store, id, ASKER, "owner@example.com", "", date, "Can you send the proposal?");
        store
            .log_action(id, Some("T1"), ASKER, "Proposal", Some("Can you send the proposal?"), Some("a draft"), ActionStatus::Pending)
            .unwrap()
    }

    fn teammate_reply(store: &Store, to: &str, date: &str, body: &str) {
        upsert(store, "m-team", "Ana Example <ana@team.example.net>", to, "", date, body);
    }

    fn status(store: &Store, id: &str) -> (String, Option<String>) {
        store
            .with_conn(|c| {
                c.query_row(
                    "SELECT status, errorMessage FROM actions WHERE id = ?1",
                    augmentagent_store::rusqlite::params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            })
            .unwrap()
    }

    fn tick(store: &Store, c: &Config) -> usize {
        crate::reconcile_stale_approvals_tick_with(store, c).unwrap()
    }

    #[test]
    fn teammate_reply_to_asker_retires_card() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "dana@labs.example.com, owner@example.com", AFTER, "Attached, Dana!"); // pii-ok
        assert_eq!(tick(&store, &cfg(Mode::On)), 1);
        assert_eq!(
            status(&store, &card),
            ("superseded".into(), Some("superseded: covered by teammate Ana".into()))
        );
        let decisions = store.team_coverage_decisions(0).unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!((decisions[0].mode.as_str(), decisions[0].teammate.as_str()), ("on", "Ana"));
    }

    #[test]
    fn group_participant_reply_does_not_retire() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        upsert(&store, "m-other", "Eli <eli@vendor.example.org>", "dana@labs.example.com", "", AFTER, "Sending it now"); // pii-ok
        assert_eq!(tick(&store, &cfg(Mode::On)), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn teammate_message_before_inbound_does_not_retire() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", AFTER);
        teammate_reply(&store, "dana@labs.example.com", T0, "Earlier note"); // pii-ok
        assert_eq!(tick(&store, &cfg(Mode::On)), 0);
        // Equal timestamps do not retire either (strictly after).
        teammate_reply(&store, "dana@labs.example.com", AFTER, "Same instant"); // pii-ok
        assert_eq!(tick(&store, &cfg(Mode::On)), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn teammate_internal_forward_to_owner_does_not_retire() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "owner@example.com", AFTER, "FYI, see below");
        assert_eq!(tick(&store, &cfg(Mode::On)), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn teammate_hands_back_to_owner_does_not_retire() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "dana@labs.example.com, owner@example.com", AFTER, "sam, can you take this one?"); // pii-ok
        assert_eq!(tick(&store, &cfg(Mode::On)), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn alias_only_in_quoted_history_still_retires() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(
            &store,
            "dana@labs.example.com", // pii-ok
            AFTER,
            "Handled, attached.\n\nOn Thu, Jan 1, 2026 Sam Owner <owner@example.com> wrote:\n> Sam here",
        );
        assert_eq!(tick(&store, &cfg(Mode::On)), 1);
        assert_eq!(status(&store, &card).0, "superseded");
    }

    #[test]
    fn unknown_recipients_do_not_retire() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "", AFTER, "Attached");
        assert_eq!(tick(&store, &cfg(Mode::On)), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn newer_inbound_card_survives() {
        let (_d, store) = temp_store();
        let older = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "dana@labs.example.com", AFTER, "Attached"); // pii-ok
        let newer = seed_card(&store, "m-in-2", "2026-01-03T00:00:00Z");
        assert_eq!(tick(&store, &cfg(Mode::On)), 1);
        assert_eq!(status(&store, &older).0, "superseded");
        assert_eq!(status(&store, &newer).0, "pending");
    }

    #[test]
    fn recomposed_card_is_never_re_retired() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "dana@labs.example.com", AFTER, "Attached"); // pii-ok
        assert_eq!(tick(&store, &cfg(Mode::On)), 1);
        assert!(store.recompose_action(&card, "test").unwrap());
        assert_eq!(tick(&store, &cfg(Mode::On)), 0, "owner restored it; never re-retire");
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn shadow_mode_logs_but_changes_nothing() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "dana@labs.example.com", AFTER, "Attached"); // pii-ok
        assert_eq!(tick(&store, &cfg(Mode::Shadow)), 0);
        assert_eq!(status(&store, &card).0, "pending");
        let d = store.team_coverage_decisions(0).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].action_id.as_str(), d[0].mode.as_str()), (card.as_str(), "shadow"));
        assert_eq!(d[0].covering_message_id, "m-team");
    }

    #[test]
    fn off_mode_and_missing_config_are_inert() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "dana@labs.example.com", AFTER, "Attached"); // pii-ok
        assert_eq!(tick(&store, &cfg(Mode::Off)), 0);
        let no_aliases = Config { aliases: vec![], ..cfg(Mode::On) };
        assert!(!no_aliases.active());
        assert_eq!(tick(&store, &no_aliases), 0);
        let no_roster = Config { roster: TeamRoster::parse(""), ..cfg(Mode::On) };
        assert_eq!(tick(&store, &no_roster), 0);
        assert_eq!(status(&store, &card).0, "pending");
        assert!(store.team_coverage_decisions(0).unwrap().is_empty());
    }

    #[test]
    fn mode_parse_defaults_to_on() {
        assert_eq!(Mode::parse(None), Mode::On);
        assert_eq!(Mode::parse(Some(" SHADOW ")), Mode::Shadow);
        assert_eq!(Mode::parse(Some("off")), Mode::Off);
        assert_eq!(Mode::parse(Some("bogus")), Mode::On);
    }

    fn triage(store: &Store, id: &str, t: augmentagent_store::TriageResult) {
        store.mark_email_processed(id, t).unwrap();
    }

    #[test]
    fn agent_judged_no_reply_needed_covers_even_when_owner_is_named() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "dana@labs.example.com, owner@example.com", AFTER, "Looping Sam in; Dana, attached."); // pii-ok
        triage(&store, "m-team", augmentagent_store::TriageResult::Flag);
        assert_eq!(tick(&store, &cfg(Mode::On)), 1);
        assert_eq!(status(&store, &card).0, "superseded");
    }

    #[test]
    fn agent_judged_owner_must_reply_blocks_coverage() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "dana@labs.example.com, owner@example.com", AFTER, "Over to you for pricing."); // pii-ok
        triage(&store, "m-team", augmentagent_store::TriageResult::Reply);
        assert_eq!(tick(&store, &cfg(Mode::On)), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn agent_skip_verdict_also_covers() {
        let (_d, store) = temp_store();
        let card = seed_card(&store, "m-in", T0);
        teammate_reply(&store, "dana@labs.example.com", AFTER, "Sam is cc'd, all handled."); // pii-ok
        triage(&store, "m-team", augmentagent_store::TriageResult::Skip);
        assert_eq!(tick(&store, &cfg(Mode::On)), 1);
        assert_eq!(status(&store, &card).0, "superseded");
    }

    #[test]
    fn new_text_strips_gmail_and_outlook_history() {
        assert_eq!(new_text("Done.\nOn Mon, X wrote:\n> old"), "Done.");
        assert_eq!(new_text("Done.\n-----Original Message-----\nFrom: Sam"), "Done.");
        assert_eq!(new_text("Done.\nFrom: Sam Owner\nSent: Monday\nTo: Ana"), "Done.");
        assert_eq!(new_text("Done.\n> quoted\nmore"), "Done.\nmore");
    }

    #[test]
    fn mentions_alias_is_whole_word_and_case_insensitive() {
        let a = vec!["Sam".to_string(), "Sam Owner".to_string()];
        assert!(mentions_alias("hey SAM, thoughts?", &a));
        assert!(mentions_alias("cc sam owner.", &a));
        assert!(!mentions_alias("same here, samples attached", &a));
    }
    // ---- #1702 ----

    const DAY: i64 = 86_400_000;

    #[test]
    fn report_rows_summarize_and_render_a_summary_line() {
        use augmentagent_store::team_coverage::{TeamCoverageDecision, TeamCoverageReportRow};
        let row = |id: &str, decided: i64, review: Option<&str>, anyway: bool| TeamCoverageReportRow {
            decision: TeamCoverageDecision {
                action_id: id.into(),
                mode: "shadow".into(),
                teammate: "Ana".into(),
                covering_message_id: "m".into(),
                thread_id: "T".into(),
                covered_at_ms: decided - 1,
                decided_at_ms: decided,
            },
            platform: "gmail".into(),
            owner_replied_anyway: anyway,
            review: review.map(String::from),
        };
        let rows = vec![row("a", 5 * DAY, Some("correct"), false), row("b", 3 * DAY, Some("wrong"), true), row("c", 4 * DAY, None, false)];
        let s = summarize(&rows);
        assert_eq!(
            s,
            Summary { decisions: 3, reviewed: 2, wrong: 1, replied_anyway: 1, first_decided_ms: Some(3 * DAY) }
        );
        assert_eq!(
            summary_line(&s),
            "team-coverage: 3 decision(s), 2 reviewed, 1 wrong, 1 replied-anyway"
        );
    }

    // ---- #1701: group chats ----

    use augmentagent_store::slack_ingest::{SlackIngestSource, SlackMessageKey};

    // 2026-01-01T00:00:00Z / 2026-01-02 in Slack ts form.
    const TS0: &str = "1767225600.000100";
    const TS1: &str = "1767312000.000200";
    const TS2: &str = "1767398400.000300";

    fn chat_cfg() -> Config {
        Config {
            mode: Mode::On,
            roster: TeamRoster::parse("Ana=slack:UANA,Ana=discord:111,Ana=telegram:111"),
            owner: OwnerIdentities::new(["owner@example.com"]),
            aliases: vec!["Sam".into()],
        }
    }

    fn chat_email(platform: &str, thread: &str, id: &str, from: &str, date: &str, body: &str) -> Email {
        Email {
            message_id: id.into(),
            thread_id: Some(thread.into()),
            from: from.into(),
            to: String::new(),
            cc: String::new(),
            attachments: Vec::new(),
            subject: String::new(),
            body: body.into(),
            date: date.into(),
            account_entity_id: Some(format!("{platform}:acct")),
            platform: platform.into(),
            kind: "dm".into(),
        }
    }

    /// Store a Slack message (with its thread) the way the Slack channel does.
    fn slack(store: &Store, channel: &str, ts: &str, thread_ts: Option<&str>, from: &str, body: &str) -> String {
        let key = SlackMessageKey::new("T1", channel, ts).unwrap();
        let email = chat_email("slack", channel, &key.message_id(), from, ts, body);
        store.record_slack_message(&key, thread_ts, &email, SlackIngestSource::Live, 0).unwrap();
        key.message_id()
    }

    fn card_for(store: &Store, message_id: &str, thread: &str, from: &str) -> String {
        store
            .log_action(message_id, Some(thread), from, "", Some("question"), Some("a draft"), ActionStatus::Pending)
            .unwrap()
    }

    const DANA_SLACK: &str = "Dana <slack:UDANA>";
    const ANA_SLACK: &str = "Ana <slack:UANA>";

    #[test]
    fn slack_group_teammate_reply_retires() {
        let (_d, store) = temp_store();
        let m = slack(&store, "C1", TS0, None, DANA_SLACK, "where is the deck?");
        let card = card_for(&store, &m, "C1", DANA_SLACK);
        slack(&store, "C1", TS1, None, ANA_SLACK, "here you go");
        assert_eq!(tick(&store, &chat_cfg()), 1);
        assert_eq!(status(&store, &card), ("superseded".into(), Some("superseded: covered by teammate Ana".into())));
    }

    #[test]
    fn discord_and_telegram_group_teammate_replies_retire() {
        let (_d, store) = temp_store();
        store.upsert_email(&chat_email("discord", "G1", "d-in", "Dana <discord:222>", "2026-01-01T00:00:00Z", "deck?")).unwrap();
        let discord = card_for(&store, "d-in", "G1", "Dana <discord:222>");
        store.upsert_email(&chat_email("discord", "G1", "d-ana", "Ana <discord:111>", "2026-01-02T00:00:00Z", "sent")).unwrap();
        // Telegram groups have negative chat ids; dates are Unix seconds.
        store.upsert_email(&chat_email("telegram", "-1001", "t-in", "Dana <telegram:222>", "1767225600", "deck?")).unwrap();
        let telegram = card_for(&store, "t-in", "-1001", "Dana <telegram:222>");
        store.upsert_email(&chat_email("telegram", "-1001", "t-ana", "Ana <telegram:111>", "1767312000", "sent")).unwrap();
        assert_eq!(tick(&store, &chat_cfg()), 2);
        assert_eq!(status(&store, &discord).0, "superseded");
        assert_eq!(status(&store, &telegram).0, "superseded");
    }

    #[test]
    fn group_non_team_member_reply_does_not_retire() {
        let (_d, store) = temp_store();
        let m = slack(&store, "C1", TS0, None, DANA_SLACK, "where is the deck?");
        let card = card_for(&store, &m, "C1", DANA_SLACK);
        slack(&store, "C1", TS1, None, "Eli <slack:UELI>", "here you go");
        assert_eq!(tick(&store, &chat_cfg()), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn teammate_mentions_owner_does_not_retire() {
        let (_d, store) = temp_store();
        let m = slack(&store, "C1", TS0, None, DANA_SLACK, "where is the deck?");
        let card = card_for(&store, &m, "C1", DANA_SLACK);
        slack(&store, "C1", TS1, None, ANA_SLACK, "<@UOWNER> can you grab this?");
        slack(&store, "C1", TS2, None, ANA_SLACK, "sam, thoughts?");
        assert_eq!(tick(&store, &chat_cfg()), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn teammate_mentioning_the_asker_still_retires() {
        let (_d, store) = temp_store();
        let m = slack(&store, "C1", TS0, None, DANA_SLACK, "where is the deck?");
        let card = card_for(&store, &m, "C1", DANA_SLACK);
        slack(&store, "C1", TS1, None, ANA_SLACK, "<@UDANA|dana> here you go");
        assert_eq!(tick(&store, &chat_cfg()), 1);
        assert_eq!(status(&store, &card).0, "superseded");
    }

    #[test]
    fn slack_reply_in_different_thread_does_not_retire() {
        let (_d, store) = temp_store();
        let m = slack(&store, "C1", TS1, Some(TS0), DANA_SLACK, "where is the deck?");
        let card = card_for(&store, &m, "C1", DANA_SLACK);
        // Ana answers in some other thread.
        slack(&store, "C1", TS2, Some("1767225000.000000"), ANA_SLACK, "here you go");
        assert_eq!(tick(&store, &chat_cfg()), 0);
        assert_eq!(status(&store, &card).0, "pending");
        // In Dana's thread it covers.
        slack(&store, "C1", "1767398500.000000", Some(TS0), ANA_SLACK, "here you go");
        assert_eq!(tick(&store, &chat_cfg()), 1);
        assert_eq!(status(&store, &card).0, "superseded");
    }

    #[test]
    fn one_to_one_dm_never_retired_by_team_rule() {
        let (_d, store) = temp_store();
        // A teammate's own DM: their follow-up never covers their own card.
        let m = slack(&store, "C9", TS0, None, ANA_SLACK, "quick q");
        let own = card_for(&store, &m, "C9", ANA_SLACK);
        slack(&store, "C9", TS1, None, ANA_SLACK, "nvm, also this");
        // Slack D… channels and positive Telegram chat ids are 1:1 by id.
        let m = slack(&store, "D1", TS0, None, DANA_SLACK, "deck?");
        let slack_dm = card_for(&store, &m, "D1", DANA_SLACK);
        slack(&store, "D1", TS1, None, ANA_SLACK, "sent");
        store.upsert_email(&chat_email("telegram", "555", "t-in", "Dana <telegram:222>", "1767225600", "deck?")).unwrap();
        let tg_dm = card_for(&store, "t-in", "555", "Dana <telegram:222>");
        store.upsert_email(&chat_email("telegram", "555", "t-ana", "Ana <telegram:111>", "1767312000", "sent")).unwrap();
        assert_eq!(tick(&store, &chat_cfg()), 0);
        for id in [own, slack_dm, tg_dm] {
            assert_eq!(status(&store, &id).0, "pending");
        }
    }

    #[test]
    fn imessage_group_teammate_reply_retires_but_one_to_one_never_does() {
        let (_d, store) = temp_store();
        let cfg = Config {
            roster: TeamRoster::parse("Ana=+14155550123"), // pii-ok synthetic
            ..chat_cfg()
        };
        let msg = |thread: &str, id: &str, from: &str, date: &str| Email {
            account_entity_id: Some("imessage".into()),
            ..chat_email("imessage", thread, id, from, date, "deck?")
        };
        const DANA: &str = "+14155550124"; // pii-ok synthetic
        const ANA: &str = "+14155550123"; // pii-ok synthetic
        let group = "imessage:01052e1cb4f44dba881fe97c5729e1ca";
        store.upsert_email(&msg(group, "g-in", DANA, "2026-01-01T00:00:00-05:00")).unwrap();
        let g = card_for(&store, "g-in", group, DANA);
        store.upsert_email(&msg(group, "g-ana", ANA, "2026-01-02T00:00:00-05:00")).unwrap();
        let dm = format!("imessage:{DANA}");
        store.upsert_email(&msg(&dm, "d-in", DANA, "2026-01-01T00:00:00-05:00")).unwrap();
        let d = card_for(&store, "d-in", &dm, DANA);
        store.upsert_email(&msg(&dm, "d-ana", ANA, "2026-01-02T00:00:00-05:00")).unwrap();
        assert_eq!(tick(&store, &cfg), 1);
        assert_eq!(status(&store, &g).0, "superseded");
        assert_eq!(status(&store, &d).0, "pending");
    }

    // ---- #1766: WhatsApp archive group cards ----

    fn wa_msg(thread: &str, id: &str, from: &str, date: &str, body: &str) -> Email {
        Email {
            account_entity_id: Some("whatsapp-history".into()),
            ..chat_email("whatsapp", thread, id, from, date, body)
        }
    }

    const WA_GROUP: &str = "whatsapp-history:120363001234567890@g.us";
    const WA_DANA: &str = "Dana <+14155550124>"; // pii-ok synthetic
    const WA_ANA: &str = "Ana <+14155550123>"; // pii-ok synthetic

    fn wa_cfg() -> Config {
        Config { roster: TeamRoster::parse("Ana=+14155550123"), ..chat_cfg() } // pii-ok synthetic
    }

    #[test]
    fn whatsapp_group_teammate_reply_retires_card() {
        let (_d, store) = temp_store();
        store.upsert_email(&wa_msg(WA_GROUP, "g-in", WA_DANA, "2026-01-01T00:00:00-05:00", "deck?")).unwrap();
        let card = card_for(&store, "g-in", WA_GROUP, WA_DANA);
        store.upsert_email(&wa_msg(WA_GROUP, "g-ana", WA_ANA, "2026-01-02T00:00:00-05:00", "sent it")).unwrap();
        assert_eq!(tick(&store, &wa_cfg()), 1);
        assert_eq!(status(&store, &card), ("superseded".into(), Some("superseded: covered by teammate Ana".into())));
    }

    #[test]
    fn whatsapp_one_to_one_never_retired_by_team_rule() {
        let (_d, store) = temp_store();
        for dm in ["whatsapp-history:14155550124@s.whatsapp.net", "whatsapp-history:111111111111111@lid"] { // pii-ok synthetic
            store.upsert_email(&wa_msg(dm, &format!("{dm}-in"), WA_DANA, "2026-01-01T00:00:00-05:00", "deck?")).unwrap();
            let card = card_for(&store, &format!("{dm}-in"), dm, WA_DANA);
            store.upsert_email(&wa_msg(dm, &format!("{dm}-ana"), WA_ANA, "2026-01-02T00:00:00-05:00", "sent")).unwrap();
            assert_eq!(tick(&store, &wa_cfg()), 0);
            assert_eq!(status(&store, &card).0, "pending");
        }
    }

    #[test]
    fn whatsapp_group_jid_outside_the_archive_never_retires() {
        let (_d, store) = temp_store();
        // A bare group JID is the live bridge's thread shape, and that channel
        // drops groups: only the archive namespace stores every member.
        let thread = "120363001234567890@g.us";
        store.upsert_email(&chat_email("whatsapp", thread, "l-in", WA_DANA, "2026-01-01T00:00:00-05:00", "deck?")).unwrap();
        let card = card_for(&store, "l-in", thread, WA_DANA);
        store.upsert_email(&chat_email("whatsapp", thread, "l-ana", WA_ANA, "2026-01-02T00:00:00-05:00", "sent it")).unwrap();
        assert_eq!(tick(&store, &wa_cfg()), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    #[test]
    fn whatsapp_teammate_naming_owner_does_not_retire() {
        let (_d, store) = temp_store();
        store.upsert_email(&wa_msg(WA_GROUP, "g-in", WA_DANA, "2026-01-01T00:00:00-05:00", "deck?")).unwrap();
        let card = card_for(&store, "g-in", WA_GROUP, WA_DANA);
        store.upsert_email(&wa_msg(WA_GROUP, "g-ana", WA_ANA, "2026-01-02T00:00:00-05:00", "Sam can you send it?")).unwrap();
        assert_eq!(tick(&store, &wa_cfg()), 0);
        assert_eq!(status(&store, &card).0, "pending");
    }

    // Senders exactly as the importer writes them, so coverage only ever
    // sees the exporter's own identity map. A `@lid` is a WhatsApp-internal
    // privacy id, never the member's phone number.
    use augmentagent_channel_imessage::{Conversation, MessageEntry};

    const ANA_LID: &str = "555000111222333@lid";
    const ANA_JID: &str = "14155550123@s.whatsapp.net"; // pii-ok synthetic
    const DANA_JID: &str = "14155550124@s.whatsapp.net"; // pii-ok synthetic

    /// The group as `conversations/index.json` describes it: the member names
    /// the exporter resolved, plus its `@lid` → phone-JID identity map.
    fn wa_conversation(ana_lid: &str, identity: &[(&str, &str)]) -> Conversation {
        Conversation {
            identifier: "120363001234567890@g.us".into(),
            dir: "deck-crew".into(),
            title: "Deck crew".into(),
            participants: vec![ana_lid.into(), DANA_JID.into()],
            service: "WhatsApp".into(),
            participant_names: [(ana_lid, "Ana"), (DANA_JID, "Dana")]
                .into_iter()
                .map(|(handle, name)| (handle.to_string(), name.to_string()))
                .collect(),
            identity: identity.iter().map(|(lid, jid)| (lid.to_string(), jid.to_string())).collect(),
            ..Default::default()
        }
    }

    /// Import one archive entry the way the poll does, so `from` is whatever
    /// the identity map yields and never a hand-written sender.
    fn wa_import(store: &Store, conv: &Conversation, idx: usize, sender: &str, timestamp: &str, body: &str) -> Email {
        let entry = MessageEntry {
            timestamp: timestamp.into(),
            sender: sender.into(),
            body: body.into(),
            attachments: Vec::new(),
        };
        let email = augmentagent_channel_whatsapp_history::email(conv, idx, &entry);
        store.upsert_email(&email).unwrap();
        email
    }

    fn wa_card(store: &Store, inbound: &Email) -> String {
        card_for(store, &inbound.message_id, inbound.thread_id.as_deref().unwrap(), &inbound.from)
    }

    #[test]
    fn whatsapp_lid_sender_matches_roster_phone_only_via_identity_map() {
        let (_d, store) = temp_store();
        let conv = wa_conversation(ANA_LID, &[(ANA_LID, ANA_JID)]);
        let inbound = wa_import(&store, &conv, 0, DANA_JID, "2026-01-01T00:00:00-05:00", "where is the deck?");
        let card = wa_card(&store, &inbound);
        let reply = wa_import(&store, &conv, 1, ANA_LID, "2026-01-02T00:00:00-05:00", "sent it");
        assert_eq!(reply.from, format!("Ana <{ANA_JID}>"), "the identity map resolves the lid");
        assert_eq!(tick(&store, &wa_cfg()), 1);
        assert_eq!(status(&store, &card), ("superseded".into(), Some("superseded: covered by teammate Ana".into())));
        let decisions = store.team_coverage_decisions(0).unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].covering_message_id, reply.message_id);
    }

    #[test]
    fn whatsapp_unmapped_lid_sender_never_covers() {
        let (_d, store) = temp_store();
        // No identity-map entry for Ana, and a privacy id whose digits read
        // like her rostered phone: unmapped stays unclassifiable, never
        // guessed, however familiar the display name looks.
        let unmapped = "14155550123@lid"; // pii-ok synthetic
        let conv = wa_conversation(unmapped, &[]);
        let inbound = wa_import(&store, &conv, 0, DANA_JID, "2026-01-01T00:00:00-05:00", "where is the deck?");
        let card = wa_card(&store, &inbound);
        let reply = wa_import(&store, &conv, 1, unmapped, "2026-01-02T00:00:00-05:00", "sent it");
        assert_eq!(reply.from, format!("Ana <{unmapped}>"), "unmapped lid stays raw");
        assert_eq!(tick(&store, &wa_cfg()), 0);
        assert_eq!(status(&store, &card).0, "pending");
        assert!(store.team_coverage_decisions(0).unwrap().is_empty());
    }

    #[test]
    fn unsupported_platforms_are_inert() {
        let (_d, store) = temp_store();
        store.upsert_email(&chat_email("linkedin", "conv", "l-in", "Dana <linkedin:urn:li:fsd_profile:D>", "2026-01-01T00:00:00Z", "hi")).unwrap();
        let card = card_for(&store, "l-in", "conv", "Dana <linkedin:urn:li:fsd_profile:D>");
        store.upsert_email(&chat_email("linkedin", "conv", "l-ana", "Ana <slack:UANA>", "2026-01-02T00:00:00Z", "sent")).unwrap();
        assert_eq!(tick(&store, &chat_cfg()), 0);
        assert_eq!(status(&store, &card).0, "pending");
        // #1721 — Twitter DMs carry their own sender, but nothing in that
        // feed states group vs 1:1, so the platform stays unenrolled too.
        assert!(!supported("twitter"));
    }

    // ---- #1721: Instagram and SocialAPI group cards ----

    /// Instagram and socialapi rows canonicalize to the same `instagram:`
    /// namespace, so one roster entry covers both.
    fn ig_cfg() -> Config {
        Config { roster: TeamRoster::parse("Ana=instagram:111"), ..chat_cfg() }
    }

    /// A chat row plus the group/1:1 verdict its source adapter stated.
    fn classified(store: &Store, platform: &str, thread: &str, id: &str, from: &str, date: &str, kind: Option<ConversationKind>) {
        let email = chat_email(platform, thread, id, from, date, "where is the deck?");
        store.upsert_email_with_conversation_kind(&email, kind).unwrap();
    }

    /// One group thread per platform: the asker, a stranger and a rostered
    /// teammate, each message stored under its own sender.
    const IG_THREAD: [&str; 4] =
        ["instagram", "340282", "Dana <instagram:222>", "Ana <instagram:111>"];
    const SAPI_THREAD: [&str; 4] =
        ["socialapi", "conv_g", "Dana <socialapi:instagram:222>", "Ana <socialapi:instagram:111>"];

    /// The teammate's answer on a group thread retires the card — but only
    /// once the adapter has stated the conversation IS a group. A stranger
    /// never covers, and an unclassified row (legacy, or a webhook push that
    /// stated nothing) and a stated 1:1 both fail closed.
    #[test]
    fn instagram_and_socialapi_group_teammate_reply_retires_only_when_stated_group() {
        for [platform, thread, dana, ana] in [IG_THREAD, SAPI_THREAD] {
            let (_d, store) = temp_store();
            let asker = |kind| classified(&store, platform, thread, "in", dana, "2026-01-01T00:00:00Z", kind);
            asker(None);
            let card = card_for(&store, "in", thread, dana);
            classified(&store, platform, thread, "eli", "Eli <instagram:333>", "2026-01-02T00:00:00Z", None);
            assert_eq!(tick(&store, &ig_cfg()), 0, "{platform}: a stranger never covers");
            classified(&store, platform, thread, "ana", ana, "2026-01-03T00:00:00Z", None);
            assert_eq!(tick(&store, &ig_cfg()), 0, "{platform}: unclassified never retires");
            asker(Some(ConversationKind::OneToOne));
            assert_eq!(tick(&store, &ig_cfg()), 0, "{platform}: a stated 1:1 is not a group");
            assert_eq!(status(&store, &card).0, "pending");
            asker(Some(ConversationKind::Group));
            assert_eq!(tick(&store, &ig_cfg()), 1, "{platform}");
            assert_eq!(status(&store, &card), ("superseded".into(), Some("superseded: covered by teammate Ana".into())));
        }
    }
}
