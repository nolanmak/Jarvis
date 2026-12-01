//! Stage 2 glue: gather a message's signals from the store, classify, and
//! persist the verdict (D1), plus the D4 forward-only upgrades.
//!
//! Channel-specific facts the trust crate cannot compute itself are passed
//! in: whether an email sender is automated (`is_human_sender` lives in the
//! email channel), the owner's own addresses, and an iMessage conversation's
//! exported `contacts` / `is_filtered`.

use augmentagent_store::{Email, Store};

use crate::classify::{classify, Level, Signals, TrustedName, Verdict, CLASSIFIER_VERSION};
use crate::handle::{bare, sender_handle};

/// What the email channel knows about a Gmail message beyond the store.
pub struct GmailFacts<'a> {
    /// `!is_human_sender(from, body)`.
    pub automated: bool,
    /// The connected accounts' addresses, lowercase.
    pub owner_addresses: &'a [String],
}

/// An iMessage conversation's exported trust fields.
#[derive(Debug, Clone, Default)]
pub struct ConversationFacts {
    pub contacts: Vec<String>,
    pub is_filtered: Option<u8>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn trusted_names(store: &Store) -> anyhow::Result<(Vec<TrustedName>, Vec<String>)> {
    let rows = store.trusted_handles()?;
    let handles: Vec<String> = rows.iter().map(|(h, _, _)| h.clone()).collect();
    let mut by_slug: std::collections::BTreeMap<String, TrustedName> = Default::default();
    for (handle, slug, name) in rows {
        let entry = by_slug.entry(slug).or_insert_with(|| TrustedName { name: name.clone(), handles: Vec::new() });
        entry.handles.push(handle);
    }
    Ok((by_slug.into_values().collect(), handles))
}

fn overrides(store: &Store, platform: &str, message_id: &str, sender: &str) -> anyhow::Result<(Option<Level>, Option<Level>)> {
    let message = store.trust_override(platform, "message", message_id)?.and_then(|l| Level::parse(&l));
    let sender = store.trust_override(platform, "sender", sender)?.and_then(|l| Level::parse(&l));
    Ok((message, sender))
}

/// `Name <addr>` → `Some("Name")`.
fn display_name(from: &str) -> Option<String> {
    let (name, _) = from.split_once('<')?;
    let name = name.trim().trim_matches('"').trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// D3 signals for a stored Gmail message.
pub fn gmail_signals(store: &Store, email: &Email, facts: &GmailFacts<'_>) -> anyhow::Result<Signals> {
    let sender = sender_handle("gmail", &email.from);
    let (trusted, trusted_handles) = trusted_names(store)?;
    let (message_override, sender_override) = overrides(store, "gmail", &email.message_id, &sender)?;
    let (dmarc_result, arc_result) = store.email_auth_results(&email.message_id)?.unwrap_or((None, None));
    Ok(Signals {
        platform: "gmail".into(),
        is_owner: facts.owner_addresses.iter().any(|a| a.eq_ignore_ascii_case(bare(&sender))),
        trusted_contact: trusted_handles.contains(&sender),
        owner_replied: store.owner_sent_recipient("gmail", bare(&sender))?.is_some(),
        gmail_labels: store.email_labels(&email.message_id)?.unwrap_or_default(),
        automated_sender: facts.automated,
        list_id: store.email_has_list_header(&email.message_id)?,
        dmarc_result,
        arc_result,
        display_name: display_name(&email.from),
        trusted_names: trusted,
        message_override,
        sender_override,
        sender,
        ..Default::default()
    })
}

/// D3 signals for a stored iMessage entry (`email.from` is the sender
/// handle as the bundle spells it, or `me`).
pub fn imessage_signals(store: &Store, email: &Email, conv: &ConversationFacts) -> anyhow::Result<Signals> {
    let raw = email.from.rsplit_once('<').map(|(_, h)| h.trim_end_matches('>')).unwrap_or(&email.from);
    let sender = sender_handle("imessage", raw);
    let (_, trusted_handles) = trusted_names(store)?;
    let (message_override, sender_override) = overrides(store, "imessage", &email.message_id, &sender)?;
    let in_contacts = conv.contacts.iter().any(|c| sender_handle("imessage", c) == sender);
    Ok(Signals {
        platform: "imessage".into(),
        is_owner: sender == "me",
        trusted_contact: trusted_handles.contains(&sender),
        in_contacts,
        owner_replied: store.owner_sent_recipient("imessage", bare(&sender))?.is_some(),
        apple_filtered: conv.is_filtered,
        message_override,
        sender_override,
        sender,
        ..Default::default()
    })
}

/// Classify and store. Errors are the store's; callers log and continue —
/// a message with no verdict is treated as `unknown` by the gate.
pub fn record(store: &Store, platform: &str, message_id: &str, signals: &Signals) -> anyhow::Result<Verdict> {
    let verdict = classify(signals);
    store.upsert_message_trust(
        platform,
        message_id,
        &signals.sender,
        verdict.level.as_str(),
        &verdict.reasons,
        CLASSIFIER_VERSION,
        now_ms(),
    )?;
    Ok(verdict)
}

/// D4 — the owner wrote to `handle` (bare form): that sender's `unknown`
/// and `bulk` verdicts become `known`. Junk and scam stay (phase 2 wins).
pub fn on_owner_replied(store: &Store, platform: &str, bare_handle: &str) -> anyhow::Result<usize> {
    let sender = sender_handle(platform, bare_handle);
    Ok(store.upgrade_sender_trust(platform, &sender, &["unknown", "bulk"], "known", "owner_replied", now_ms())?)
}

/// D4 — the active trusted set changed: store the snapshot and upgrade newly
/// trusted senders' verdicts (everything but `scam`, which a trusted base
/// does not lift). `rows` are `(trust handle, slug, display name)`.
pub fn on_trusted_set_changed(store: &Store, rows: &[(String, String, String)]) -> anyhow::Result<usize> {
    let added = store.replace_trusted_handles(rows, now_ms())?;
    let mut changed = 0;
    for handle in added {
        for platform in ["gmail", "imessage"] {
            changed += store.upgrade_sender_trust(
                platform,
                &handle,
                &["known", "bulk", "unknown", "junk"],
                "trusted",
                "active_trusted_contact",
                now_ms(),
            )?;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("t.db")).unwrap();
        (dir, s)
    }

    fn email(id: &str, from: &str, platform: &str) -> Email {
        Email {
            message_id: id.into(),
            thread_id: None,
            from: from.into(),
            to: String::new(),
            cc: String::new(),
            attachments: vec![],
            subject: "s".into(),
            body: "b".into(),
            date: String::new(),
            account_entity_id: None,
            platform: platform.into(),
            kind: "dm".into(),
        }
    }

    #[test]
    fn gmail_signals_read_labels_auth_list_and_owner_sends() {
        let (_d, s) = store();
        s.record_email_labels("g1", &["CATEGORY_PROMOTIONS".into()], 1).unwrap();
        let facts = GmailFacts { automated: false, owner_addresses: &["me@x.example".to_string()] };
        let v = record(&s, "gmail", "g1", &gmail_signals(&s, &email("g1", "Deals <deals@shop.example>", "gmail"), &facts).unwrap()).unwrap();
        assert_eq!(v.level, Level::Bulk);
        s.record_owner_sent("gmail", "pal@x.example", 5).unwrap();
        let v = record(&s, "gmail", "g2", &gmail_signals(&s, &email("g2", "Pal <Pal@X.example>", "gmail"), &facts).unwrap()).unwrap();
        assert_eq!(v.level, Level::Known);
        let owner = gmail_signals(&s, &email("g3", "Me <me@x.example>", "gmail"), &facts).unwrap();
        assert!(owner.is_owner);
        assert_eq!(s.message_trust("gmail", "g2").unwrap().unwrap().sender.as_deref(), Some("email:pal@x.example"));
    }

    #[test]
    fn imessage_signals_use_exported_contacts_and_filter() {
        let (_d, s) = store();
        let conv = ConversationFacts { contacts: vec!["+14155550123".into()], is_filtered: Some(0) }; // pii-ok synthetic
        let v = record(&s, "imessage", "i1", &imessage_signals(&s, &email("i1", "+14155550123", "imessage"), &conv).unwrap()).unwrap(); // pii-ok synthetic
        assert_eq!(v.level, Level::Known);
        let junk = ConversationFacts { contacts: vec![], is_filtered: Some(2) };
        let v = record(&s, "imessage", "i2", &imessage_signals(&s, &email("i2", "+14155550199", "imessage"), &junk).unwrap()).unwrap(); // pii-ok synthetic
        assert_eq!(v.level, Level::Junk);
        let me = imessage_signals(&s, &email("i3", "me", "imessage"), &ConversationFacts::default()).unwrap();
        assert!(me.is_owner);
    }

    #[test]
    fn owner_replies_and_new_trusted_contacts_upgrade_stored_verdicts() {
        let (_d, s) = store();
        let unknown = imessage_signals(&s, &email("i1", "+14155550123", "imessage"), &ConversationFacts::default()).unwrap(); // pii-ok synthetic
        assert_eq!(record(&s, "imessage", "i1", &unknown).unwrap().level, Level::Unknown);
        assert_eq!(on_owner_replied(&s, "imessage", "+14155550123").unwrap(), 1); // pii-ok synthetic
        assert_eq!(s.message_trust("imessage", "i1").unwrap().unwrap().level, "known");
        let rows = vec![("phone:+14155550123".to_string(), "jane".to_string(), "Jane".to_string())]; // pii-ok synthetic
        assert_eq!(on_trusted_set_changed(&s, &rows).unwrap(), 1);
        assert_eq!(s.message_trust("imessage", "i1").unwrap().unwrap().level, "trusted");
        assert_eq!(on_trusted_set_changed(&s, &rows).unwrap(), 0, "unchanged set does nothing");
    }

    #[test]
    fn a_sender_release_is_read_as_an_override() {
        let (_d, s) = store();
        s.record_email_labels("g1", &["SPAM".into()], 1).unwrap();
        s.set_trust_override("gmail", "sender", "email:list@x.example", Some("known"), "owner", 1).unwrap();
        let facts = GmailFacts { automated: false, owner_addresses: &[] };
        let v = record(&s, "gmail", "g1", &gmail_signals(&s, &email("g1", "list@x.example", "gmail"), &facts).unwrap()).unwrap();
        assert_eq!(v.level, Level::Known);
        assert!(v.reasons.contains(&"owner_override".to_string()));
    }
}
