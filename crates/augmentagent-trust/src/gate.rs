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

/// The stored level for a message id on any platform (message ids are
/// unique across platforms), from a raw connection. No table or no row:
/// `unknown`.
pub fn level_by_id(conn: &augmentagent_store::rusqlite::Connection, message_id: &str) -> Level {
    conn.query_row(
        "SELECT level FROM message_trust WHERE message_id = ?1 ORDER BY decided_at_ms DESC LIMIT 1",
        [message_id],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|l| Level::parse(&l))
    .unwrap_or(Level::Unknown)
}

/// P12 — gate a memory-tool JSON result in place. Every object carrying a
/// `message_id` and a `snippet` or `body` is shown per its sender's level
/// for an agent read; quarantined items are removed from their array.
/// Links are recorded for `session`. Returns how many items were withheld.
pub fn gate_json(
    conn: &augmentagent_store::rusqlite::Connection,
    value: &mut serde_json::Value,
    owner_present: bool,
    session: Option<&str>,
) -> usize {
    use serde_json::Value;
    let purpose = Purpose::AgentRead { owner_present };
    let mut withheld = 0;
    match value {
        Value::Array(items) => {
            items.retain_mut(|item| {
                if let Some(id) = item.get("message_id").and_then(Value::as_str).map(str::to_string) {
                    let field = ["snippet", "body"].into_iter().find(|f| item.get(*f).and_then(Value::as_str).is_some());
                    if let Some(field) = field {
                        let text = item[field].as_str().unwrap_or_default().to_string();
                        let level = level_by_id(conn, &id);
                        if let Some(session) = session.filter(|s| !s.is_empty()) {
                            record_links_conn(conn, session, &id, level, &text);
                        }
                        match view_at(level, purpose, &text) {
                            TrustedView::Withheld => {
                                withheld += 1;
                                return false;
                            }
                            TrustedView::Altered(t) => item[field] = Value::String(t),
                            TrustedView::Full(_) => {}
                        }
                    }
                }
                withheld += gate_json(conn, item, owner_present, session);
                true
            });
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                withheld += gate_json(conn, v, owner_present, session);
            }
        }
        _ => {}
    }
    withheld
}

fn record_links_conn(conn: &augmentagent_store::rusqlite::Connection, session: &str, message_id: &str, level: Level, text: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();
    for found in urls::extract(text) {
        let _ = conn.execute(
            "INSERT INTO link_provenance(session_id, domain, platform, message_id, level, recorded_at_ms)
             VALUES (?1, ?2, '', ?3, ?4, ?5)
             ON CONFLICT(session_id, domain) DO UPDATE SET message_id = excluded.message_id,
                 level = excluded.level, recorded_at_ms = excluded.recorded_at_ms
             WHERE ?6 < (CASE link_provenance.level WHEN 'scam' THEN 0 WHEN 'junk' THEN 1 WHEN 'unknown' THEN 2
                             WHEN 'bulk' THEN 3 WHEN 'known' THEN 4 ELSE 5 END)",
            augmentagent_store::rusqlite::params![session, found.domain, message_id, level.as_str(), now, rank(level)],
        );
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

    #[test]
    fn memory_tool_results_drop_quarantined_items_and_defang_unknown_ones_when_unattended() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        store.upsert_message_trust("gmail", "scam-1", "email:x@y", "scam", &[], 1, 1).unwrap();
        store.upsert_message_trust("imessage", "ok-1", "phone:+1", "known", &[], 1, 1).unwrap();
        let fresh = || serde_json::json!({"hits": [
            {"message_id": "scam-1", "snippet": "wire funds https://evil.example.com"},
            {"message_id": "ok-1", "snippet": "dinner at https://menu.example.org"},
            {"message_id": "new-1", "body": "hi from https://unknown.example.net"},
            {"no_id": true}
        ]});
        store.with_conn(|c| {
            let mut v = fresh();
            assert_eq!(gate_json(c, &mut v, false, Some("loop:1")), 1);
            let hits = v["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 3, "the scam hit is removed");
            assert_eq!(hits[0]["snippet"], "dinner at https://menu.example.org");
            assert!(hits[1]["body"].as_str().unwrap().contains("hxxps://unknown[.]example[.]net"));
            let mut owner = fresh();
            assert_eq!(gate_json(c, &mut owner, true, None), 1, "the owner never sees scam text through an agent");
            assert_eq!(owner["hits"][1]["body"], "hi from https://unknown.example.net");
            Ok(())
        }).unwrap();
        assert_eq!(low_trust_link(&store, "loop:1", "go to unknown.example.net/x").as_deref(), Some("example.net"));
    }
}

