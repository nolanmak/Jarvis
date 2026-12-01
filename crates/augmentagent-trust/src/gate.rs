//! D6/D7 — the one gate between stored message text and a model.
//!
//! Every path that hands inbound iMessage or Gmail text to a model asks the
//! gate for the view its purpose may see. A missing verdict is `unknown`
//! (`unclassified`). The untrusted-data marker stays with the prompt
//! builders (`channel_core::prompt::sanitize_untrusted`); the gate decides
//! *what* text may be shown, not how it is wrapped.
//!
//! v4 policy (owner direction: protect against links and clear scams, keep
//! utility): `trusted`, `known` and `bulk` are unchanged; `unknown` gets its
//! links defanged on unattended paths and removed for the wiki; `junk` and
//! `scam` never reach a model.

use augmentagent_store::Store;

use crate::classify::Level;
use crate::urls;

/// Who is asking for the text (spec §1 "Purpose").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Triage and owner-alert backfill (P1, P2, P8 triage).
    Triage,
    /// Drafting a reply (P3–P5, P7, P8 draft).
    Draft,
    /// The owner asked for this draft (P5 owner CLI).
    OwnerDraft,
    /// Opening links for draft context (P6).
    LinkFetch,
    /// Writing the wiki (P9–P11).
    WikiWrite,
    /// An agent reading messages through tools (P12–P14).
    AgentRead { owner_present: bool },
    /// Autonomy planning and heartbeat (P15, P16).
    Autonomy,
    /// The daily digest (P17).
    Digest,
}

/// What a purpose may see of one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustedView {
    /// The text, unchanged.
    Full(String),
    /// The text with links defanged (or removed, for the wiki).
    Altered(String),
    /// Nothing; the caller skips the message or counts it as withheld.
    Withheld,
}

impl TrustedView {
    /// The text to use, if any.
    pub fn text(&self) -> Option<&str> {
        match self {
            TrustedView::Full(t) | TrustedView::Altered(t) => Some(t),
            TrustedView::Withheld => None,
        }
    }
}

/// Platforms the classifier covers (iMessage, Gmail). Other platforms are
/// not gated on triage, draft or wiki paths (spec N3); agent reads treat
/// them as `unknown`.
pub fn classified(platform: &str) -> bool {
    matches!(platform, "imessage" | "gmail")
}

/// The stored level, or `unknown` when there is no verdict.
pub fn level_of(store: &Store, platform: &str, message_id: &str) -> Level {
    store
        .message_trust(platform, message_id)
        .ok()
        .flatten()
        .and_then(|v| Level::parse(&v.level))
        .unwrap_or(Level::Unknown)
}

/// Rank used by provenance: scam 0 … trusted 5.
pub fn rank(level: Level) -> i64 {
    match level {
        Level::Scam => 0,
        Level::Junk => 1,
        Level::Unknown => 2,
        Level::Bulk => 3,
        Level::Known => 4,
        Level::Trusted => 5,
    }
}

/// D6 for one message at `level`.
pub fn view_at(level: Level, purpose: Purpose, text: &str) -> TrustedView {
    if level.quarantined() {
        return TrustedView::Withheld;
    }
    if level >= Level::Bulk {
        return TrustedView::Full(text.to_string());
    }
    // `unknown`
    match purpose {
        Purpose::Triage | Purpose::Draft | Purpose::OwnerDraft => TrustedView::Altered(urls::defang(text)),
        Purpose::AgentRead { owner_present: false } => TrustedView::Altered(urls::defang(text)),
        Purpose::AgentRead { owner_present: true } | Purpose::Digest => TrustedView::Full(text.to_string()),
        Purpose::WikiWrite => TrustedView::Altered(urls::strip_links(text)),
        Purpose::LinkFetch | Purpose::Autonomy => TrustedView::Withheld,
    }
}

/// The gate: look up the message's level and apply D6. With a `session`,
/// every link in the text is recorded with that level (D12) so fetch and
/// send checks can refuse links from senders below `known`.
pub fn view(store: &Store, platform: &str, message_id: &str, text: &str, purpose: Purpose, session: Option<&str>) -> TrustedView {
    let level = level_of(store, platform, message_id);
    if let Some(session) = session.filter(|s| !s.is_empty()) {
        record_links(store, session, platform, message_id, level, text);
    }
    view_at(level, purpose, text)
}

fn record_links(store: &Store, session: &str, platform: &str, message_id: &str, level: Level, text: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();
    for found in urls::extract(text) {
        if let Err(e) = store.record_link_provenance(session, &found.domain, platform, message_id, level.as_str(), rank(level), now) {
            tracing::warn!(error = %e, "could not record link provenance");
        }
    }
}

/// D10/D11/D12 — whether `text` (a send body, a fetch URL, a wiki write)
/// contains a link whose domain this session saw from a sender ranked
/// `unknown` or lower. Returns the first such domain.
pub fn low_trust_link(store: &Store, session: &str, text: &str) -> Option<String> {
    urls::extract(text).into_iter().find_map(|found| {
        let level = store.link_provenance_level(session, &found.domain).ok().flatten()?;
        Level::parse(&level).filter(|l| *l <= Level::Unknown).map(|_| found.domain)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINKY: &str = "pay now at https://evil.example.com/pay or call";

    #[test]
    fn trusted_known_and_bulk_see_everything_unchanged() {
        for level in [Level::Trusted, Level::Known, Level::Bulk] {
            for purpose in [Purpose::Triage, Purpose::Draft, Purpose::LinkFetch, Purpose::WikiWrite, Purpose::AgentRead { owner_present: false }, Purpose::Autonomy] {
                assert_eq!(view_at(level, purpose, LINKY), TrustedView::Full(LINKY.into()), "{level:?} {purpose:?}");
            }
        }
    }

    #[test]
    fn unknown_links_are_defanged_unattended_removed_for_the_wiki_and_never_fetched() {
        let defanged = |p| view_at(Level::Unknown, p, LINKY);
        assert!(defanged(Purpose::Triage).text().unwrap().contains("hxxps://evil[.]example[.]com/pay"));
        assert!(defanged(Purpose::AgentRead { owner_present: false }).text().unwrap().contains("hxxps://"));
        assert_eq!(defanged(Purpose::AgentRead { owner_present: true }), TrustedView::Full(LINKY.into()));
        assert_eq!(defanged(Purpose::WikiWrite).text().unwrap(), "pay now at [link removed] or call");
        assert_eq!(defanged(Purpose::LinkFetch), TrustedView::Withheld);
        assert_eq!(defanged(Purpose::Autonomy), TrustedView::Withheld);
    }

    #[test]
    fn junk_and_scam_never_reach_a_model() {
        for level in [Level::Junk, Level::Scam] {
            for purpose in [Purpose::Triage, Purpose::Draft, Purpose::OwnerDraft, Purpose::WikiWrite, Purpose::AgentRead { owner_present: true }, Purpose::Digest] {
                assert_eq!(view_at(level, purpose, LINKY), TrustedView::Withheld, "{level:?} {purpose:?}");
            }
        }
    }

    #[test]
    fn a_missing_verdict_is_unknown_and_links_are_recorded_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let v = view(&store, "gmail", "nope", LINKY, Purpose::Triage, Some("web:t:1"));
        assert!(matches!(v, TrustedView::Altered(_)), "unclassified is unknown");
        assert_eq!(low_trust_link(&store, "web:t:1", "see hxxps://evil[.]example[.]com/other").as_deref(), Some("example.com"));
        assert_eq!(low_trust_link(&store, "web:t:1", "see https://fine.example.org"), None);
        assert_eq!(low_trust_link(&store, "other-session", LINKY), None, "provenance is per session");
        store.upsert_message_trust("gmail", "ok", "email:a@b", "known", &[], 1, 1).unwrap();
        view(&store, "gmail", "ok", "https://docs.example.net/x", Purpose::Draft, Some("web:t:1"));
        assert_eq!(low_trust_link(&store, "web:t:1", "https://docs.example.net/y"), None, "known links are fine");
    }
}
