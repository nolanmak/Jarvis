//! Weekly drifting digest (#2798, PingCRM-style).
//!
//! Once a week (same Sunday-evening window as the weekly review) this rule
//! picks the strongest contacts who have gone quiet and drafts a short opener
//! for each. The runner posts the signal as a card in the approvals channel.
//! The card is the approval step: nothing reaches any of these people unless
//! the owner asks Jarvis to send an opener, which goes through the normal
//! compose flow and its own Approve card.
//!
//! The card is a Discord card, so it is built from the shared audience view
//! (epic D4): an owner-only tag never appears in the card or in an opener.

use async_trait::async_trait;
use chrono::{Datelike, NaiveDate, Utc};

use augmentagent_wiki::crm_contacts::{
    drifting, load_contacts, Audience, Contact, STRONG_STRENGTH,
};

use crate::rules::weekly_review::in_review_window;
use crate::scan::{
    Cadence, ProactiveSignal, ScanCtx, ScheduledScan, SignalKind, SuggestedAction, Urgency,
};

/// Contacts per digest.
pub const DIGEST_SIZE: usize = 5;

pub struct DriftingDigestScan;

/// One digest line.
#[derive(Debug, Clone, PartialEq)]
pub struct DigestEntry {
    pub slug: String,
    pub name: String,
    pub strength: f64,
    pub days: i64,
    pub tags: Vec<String>,
    pub opener: String,
}

/// The strongest drifting contacts, strongest first, at most `n`.
pub fn select_digest(contacts: &[Contact], today: NaiveDate, n: usize) -> Vec<DigestEntry> {
    drifting(contacts, today, None, STRONG_STRENGTH)
        .into_iter()
        .take(n)
        .map(|d| DigestEntry {
            slug: d.contact.slug.clone(),
            name: d.contact.name.clone(),
            strength: d.contact.score(),
            days: d.days,
            tags: d.contact.visible_tags(Audience::Shared),
            opener: draft_opener(d.contact, d.days),
        })
        .collect()
}

/// A short, low-pressure opener grounded only in owner-set `topics`.
pub fn draft_opener(contact: &Contact, days: i64) -> String {
    let first = contact.first_name();
    let gap = if days >= 60 {
        "it's been a minute"
    } else {
        "it's been a few weeks"
    };
    match contact.topics.first() {
        Some(topic) => format!(
            "Hey {first}, {gap}! How's {} going? Would love to catch up soon.",
            topic.replace('-', " ")
        ),
        None => format!("Hey {first}, {gap}! How have you been? Would love to catch up soon."),
    }
}

/// Card body for a digest.
pub fn render_digest(entries: &[DigestEntry]) -> String {
    let mut s = String::from(
        "Strong relationships that have gone quiet, with a drafted opener for each.\n",
    );
    for e in entries {
        let tags = if e.tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", e.tags.join(", "))
        };
        s.push_str(&format!(
            "\n**{}**{} - strength {:.0}, {}d since last contact (`people/{}.md`)\n> {}\n",
            e.name, tags, e.strength, e.days, e.slug, e.opener
        ));
    }
    s.push_str(
        "\nNothing has been sent. To send one, ask Jarvis to compose it; \
         an Approve card comes first.",
    );
    s
}

#[async_trait]
impl ScheduledScan for DriftingDigestScan {
    fn id(&self) -> &'static str {
        "drifting_digest"
    }

    fn cadence(&self) -> Cadence {
        Cadence::Weekly
    }

    async fn scan(&self, ctx: &ScanCtx) -> anyhow::Result<Vec<ProactiveSignal>> {
        let now = Utc::now();
        if !in_review_window(now) {
            return Ok(Vec::new());
        }
        Ok(
            digest_signal(&load_contacts(&ctx.wiki.people_dir()), now.date_naive())
                .into_iter()
                .collect(),
        )
    }
}

/// The digest signal for `today`, or `None` when nobody is drifting.
pub fn digest_signal(contacts: &[Contact], today: NaiveDate) -> Option<ProactiveSignal> {
    let entries = select_digest(contacts, today, DIGEST_SIZE);
    if entries.is_empty() {
        return None;
    }
    let iso = today.iso_week();
    Some(
        ProactiveSignal::new(
            SignalKind::DriftingDigest,
            // Normal so the runner posts the card (Low is digest-only).
            Urgency::Normal,
            format!("Drifting contacts: {} to reconnect with", entries.len()),
            render_digest(&entries),
            format!("drifting_digest:{}:{}", iso.year(), iso.week()),
        )
        .with_action(SuggestedAction {
            label: "Ask Jarvis to compose one of these openers".into(),
            draft_prompt: None,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 29).unwrap()
    }

    fn page(slug: &str, extra: &str, score: f64, days: i64) -> Contact {
        let src = format!(
            "---\nkind: person\n{extra}strength:\n  score: {score}\n  computed: 2026-11-29\n  days_since_last: {days}\n---\n\n# {slug}\n"
        );
        augmentagent_wiki::crm_contacts::parse_contact(Path::new(&format!("{slug}.md")), &src)
            .unwrap()
    }

    #[test]
    fn selects_strong_drifting_contacts_strongest_first() {
        let contacts = vec![
            page("Quiet Strong", "", 90.0, 45),
            page("Recent Strong", "", 95.0, 3),
            page("Quiet Weak", "", 10.0, 300),
            page("Quiet Medium", "", 50.0, 120),
            page("Weekly Cadence", "cadence: weekly\n", 60.0, 10),
        ];
        let picked: Vec<_> = select_digest(&contacts, today(), 5)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(
            picked,
            vec!["Quiet Strong", "Weekly Cadence", "Quiet Medium"]
        );
        assert_eq!(select_digest(&contacts, today(), 1).len(), 1);
    }

    #[test]
    fn digest_never_carries_owner_only_tags() {
        let c = page(
            "Pat Example",
            "tags_user: [friend, romantic]\ntopics: [trail-running]\n",
            80.0,
            50,
        );
        let sig = digest_signal(&[c], today()).unwrap();
        assert_eq!(sig.kind, SignalKind::DriftingDigest);
        assert_eq!(sig.urgency, Urgency::Normal);
        assert!(sig.detail.contains("[friend]"));
        assert!(!sig.detail.contains("romantic"), "{}", sig.detail);
        assert!(sig.detail.contains("How's trail running going?"));
        assert!(sig.detail.contains("Nothing has been sent"));
    }

    #[test]
    fn no_signal_when_nobody_drifts() {
        assert!(digest_signal(&[page("Fresh", "", 90.0, 1)], today()).is_none());
    }

    #[test]
    fn dedup_key_is_per_iso_week() {
        let c = [page("Quiet Strong", "", 90.0, 45)];
        let a = digest_signal(&c, today()).unwrap();
        let b = digest_signal(&c, today() - chrono::Duration::days(7)).unwrap();
        assert_ne!(a.dedup_key, b.dedup_key);
    }

    #[test]
    fn opener_uses_first_name_only() {
        let c = page("Sam Q Placeholder", "", 70.0, 90);
        assert_eq!(
            draft_opener(&c, 90),
            "Hey Sam, it's been a minute! How have you been? Would love to catch up soon."
        );
    }
}
