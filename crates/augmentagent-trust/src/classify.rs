//! D3 classification: a pure function from a message's signals to a trust
//! level and the reason codes of spec Appendix A. Callers gather signals
//! (they own the channel-specific lookups); nothing here touches I/O.

use serde::{Deserialize, Serialize};

/// Bump whenever D3 or Appendix A changes; rows with an older version are
/// re-classified by the startup sweep. `appendix_hash_pins_the_version`
/// fails when the appendix changed without a bump.
pub const CLASSIFIER_VERSION: i64 = 1;

/// Trust levels, highest rank first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Scam,
    Junk,
    Unknown,
    Bulk,
    Known,
    Trusted,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Trusted => "trusted",
            Level::Known => "known",
            Level::Bulk => "bulk",
            Level::Unknown => "unknown",
            Level::Junk => "junk",
            Level::Scam => "scam",
        }
    }

    pub fn parse(s: &str) -> Option<Level> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "trusted" => Level::Trusted,
            "known" => Level::Known,
            "bulk" => Level::Bulk,
            "unknown" => Level::Unknown,
            "junk" => Level::Junk,
            "scam" => Level::Scam,
            _ => return None,
        })
    }

    /// `known` or `trusted` (Glossary "≥ known").
    pub fn at_least_known(self) -> bool {
        self >= Level::Known
    }

    /// `junk` or `scam`.
    pub fn quarantined(self) -> bool {
        self <= Level::Junk
    }
}

/// A trusted contact for the display-name spoof rule: their wiki name and
/// every handle they own (trust handle form).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedName {
    pub name: String,
    pub handles: Vec<String>,
}

/// Everything D3 reads about one message. Callers fill what their platform
/// has; the rest stays default.
#[derive(Debug, Clone, Default)]
pub struct Signals {
    /// `imessage` or `gmail`.
    pub platform: String,
    /// Trust handle of the sender (`handle::sender_handle`).
    pub sender: String,
    /// Email display name, when there is one.
    pub display_name: Option<String>,
    pub is_owner: bool,
    /// The sender is an active trusted contact (autonomy registry).
    pub trusted_contact: bool,
    /// iMessage: the sender's handle is in the conversation's `contacts`.
    pub in_contacts: bool,
    /// The owner has written to this handle (qualifying messages only).
    pub owner_replied: bool,
    pub gmail_labels: Vec<String>,
    /// Email: `is_human_sender` said no.
    pub automated_sender: bool,
    /// Email: a `List-Id` was recorded.
    pub list_id: bool,
    /// iMessage: the conversation's Apple `is_filtered` (0/1/2).
    pub apple_filtered: Option<u8>,
    pub dmarc_result: Option<String>,
    pub arc_result: Option<String>,
    /// Active trusted contacts, for `display_name_spoof`.
    pub trusted_names: Vec<TrustedName>,
    /// `trust_override` rows that apply (D15).
    pub message_override: Option<Level>,
    pub sender_override: Option<Level>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub level: Level,
    pub reasons: Vec<String>,
}

const BULK_CATEGORIES: &[(&str, &str)] = &[
    ("CATEGORY_PROMOTIONS", "promotions"),
    ("CATEGORY_SOCIAL", "social"),
    ("CATEGORY_UPDATES", "updates"),
    ("CATEGORY_FORUMS", "forums"),
];

fn normalize_name(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// D3, phases 1–3.
pub fn classify(s: &Signals) -> Verdict {
    let email = s.platform == "gmail";
    let mut reasons: Vec<String> = Vec::new();

    // Phase 1 — base level, first match.
    let base = if s.is_owner {
        reasons.push("owner".into());
        Level::Trusted
    } else if s.trusted_contact {
        reasons.push("active_trusted_contact".into());
        Level::Trusted
    } else if s.in_contacts || s.owner_replied {
        if s.in_contacts {
            reasons.push("contact".into());
        }
        if s.owner_replied {
            reasons.push("owner_replied".into());
        }
        Level::Known
    } else {
        let mut bulk = Vec::new();
        for (label, name) in BULK_CATEGORIES {
            if s.gmail_labels.iter().any(|l| l == label) {
                bulk.push(format!("gmail_category:{name}"));
            }
        }
        if email && s.automated_sender {
            bulk.push("automated_sender".into());
        }
        if email && s.list_id {
            bulk.push("list_id".into());
        }
        if crate::handle::is_short_code(&s.sender) {
            bulk.push("short_code".into());
        }
        if bulk.is_empty() {
            reasons.push("first_contact".into());
            Level::Unknown
        } else {
            reasons.extend(bulk);
            Level::Bulk
        }
    };
    if s.apple_filtered == Some(1) {
        reasons.push("apple_filtered".into());
    }

    // Phase 2 — downgrades; scam beats junk.
    let mut level = base;
    let mut spoofed = false;
    if base != Level::Trusted {
        if s.apple_filtered == Some(2) {
            reasons.push("apple_junk".into());
            level = Level::Junk;
        }
        if s.gmail_labels.iter().any(|l| l == "SPAM") {
            reasons.push("gmail_spam".into());
            level = Level::Junk;
        }
    }
    let forwarded = s.list_id || s.arc_result.as_deref() == Some("pass");
    if email && s.dmarc_result.as_deref() == Some("fail") && !forwarded {
        reasons.push("dmarc_fail".into());
        level = Level::Scam;
        spoofed = true;
    }
    if email && !s.is_owner {
        if let Some(display) = s.display_name.as_deref().map(normalize_name).filter(|n| !n.is_empty()) {
            if s.trusted_names
                .iter()
                .any(|t| normalize_name(&t.name) == display && !t.handles.iter().any(|h| h == &s.sender))
            {
                reasons.push("display_name_spoof".into());
                level = Level::Scam;
                spoofed = true;
            }
        }
    }

    // Phase 3 — overrides. A message override wins outright; a sender
    // override cannot launder mail that failed authentication or spoofed a
    // trusted contact's name.
    if let Some(over) = s.message_override {
        reasons.push("owner_override".into());
        level = over;
    } else if let Some(over) = s.sender_override {
        if !spoofed {
            reasons.push("owner_override".into());
            level = over;
        }
    }
    Verdict { level, reasons }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gmail(sender: &str) -> Signals {
        Signals { platform: "gmail".into(), sender: format!("email:{sender}"), ..Default::default() }
    }
    fn imsg(sender: &str) -> Signals {
        Signals { platform: "imessage".into(), sender: sender.into(), ..Default::default() }
    }
    fn level(s: &Signals) -> Level {
        classify(s).level
    }

    #[test]
    fn base_levels_follow_first_match() {
        assert_eq!(level(&Signals { is_owner: true, ..gmail("me@x.example") }), Level::Trusted);
        assert_eq!(level(&Signals { trusted_contact: true, ..imsg("phone:+14155550123") }), Level::Trusted);
        assert_eq!(level(&Signals { in_contacts: true, ..imsg("phone:+14155550123") }), Level::Known);
        assert_eq!(level(&Signals { owner_replied: true, ..gmail("a@x.example") }), Level::Known);
        let promo = Signals { gmail_labels: vec!["INBOX".into(), "CATEGORY_PROMOTIONS".into()], ..gmail("deals@x.example") };
        assert_eq!(classify(&promo), Verdict { level: Level::Bulk, reasons: vec!["gmail_category:promotions".into()] });
        assert_eq!(level(&Signals { automated_sender: true, ..gmail("noreply@x.example") }), Level::Bulk);
        assert_eq!(level(&imsg("sc:26473")), Level::Bulk);
        let first = classify(&imsg("phone:+14155550123"));
        assert_eq!((first.level, first.reasons), (Level::Unknown, vec!["first_contact".to_string()]));
        // A contact beats bulk signals: first match wins.
        assert_eq!(level(&Signals { owner_replied: true, automated_sender: true, ..gmail("a@x.example") }), Level::Known);
    }

    #[test]
    fn apple_flags_and_spam_downgrade_except_trusted() {
        let filtered = classify(&Signals { apple_filtered: Some(1), ..imsg("phone:+14155550123") });
        assert_eq!(filtered.level, Level::Unknown, "filtered is informational");
        assert!(filtered.reasons.contains(&"apple_filtered".to_string()));
        assert_eq!(level(&Signals { apple_filtered: Some(2), ..imsg("phone:+14155550123") }), Level::Junk);
        assert_eq!(level(&Signals { apple_filtered: Some(2), in_contacts: true, ..imsg("phone:+14155550123") }), Level::Junk);
        assert_eq!(level(&Signals { apple_filtered: Some(2), trusted_contact: true, ..imsg("phone:+14155550123") }), Level::Trusted);
        assert_eq!(level(&Signals { gmail_labels: vec!["SPAM".into()], ..gmail("x@y.example") }), Level::Junk);
    }

    #[test]
    fn dmarc_fail_is_scam_unless_forwarded_or_a_list() {
        let fail = Signals { dmarc_result: Some("fail".into()), ..gmail("ceo@bank.example") };
        assert_eq!(level(&fail), Level::Scam);
        assert_eq!(level(&Signals { owner_replied: true, ..fail.clone() }), Level::Scam, "scam at any base");
        assert_eq!(level(&Signals { arc_result: Some("pass".into()), ..fail.clone() }), Level::Unknown);
        assert_eq!(level(&Signals { list_id: true, ..fail.clone() }), Level::Bulk);
        assert_eq!(level(&Signals { dmarc_result: Some("none".into()), ..gmail("a@b.example") }), Level::Unknown);
        assert_eq!(level(&Signals { dmarc_result: Some("fail".into()), ..imsg("phone:+14155550123") }), Level::Unknown);
    }

    #[test]
    fn display_name_spoof_of_a_trusted_contact_is_scam() {
        let jane = TrustedName { name: "Jane  Doe".into(), handles: vec!["email:jane@work.example".into()] };
        let spoof = Signals { display_name: Some("jane doe".into()), trusted_names: vec![jane.clone()], ..gmail("jane.doe@freemail.example") };
        let v = classify(&spoof);
        assert_eq!(v.level, Level::Scam);
        assert!(v.reasons.contains(&"display_name_spoof".to_string()));
        let real = Signals { display_name: Some("Jane Doe".into()), trusted_names: vec![jane.clone()], trusted_contact: true, ..gmail("jane@work.example") };
        assert_eq!(level(&real), Level::Trusted);
        let other = Signals { display_name: Some("Jane".into()), trusted_names: vec![jane], ..gmail("jane@else.example") };
        assert_eq!(level(&other), Level::Unknown, "exact name only");
    }

    #[test]
    fn overrides_replace_the_result_but_a_sender_release_cannot_launder_spoofed_mail() {
        let base = Signals { gmail_labels: vec!["SPAM".into()], ..gmail("x@y.example") };
        assert_eq!(level(&Signals { sender_override: Some(Level::Known), ..base.clone() }), Level::Known);
        let fail = Signals { dmarc_result: Some("fail".into()), sender_override: Some(Level::Known), ..gmail("x@y.example") };
        assert_eq!(level(&fail), Level::Scam);
        assert_eq!(level(&Signals { message_override: Some(Level::Known), ..fail }), Level::Known);
        assert_eq!(level(&Signals { message_override: Some(Level::Junk), ..gmail("friend@x.example") }), Level::Junk);
    }

    #[test]
    fn ranks_order_highest_first() {
        assert!(Level::Trusted > Level::Known && Level::Known > Level::Bulk && Level::Bulk > Level::Unknown);
        assert!(Level::Unknown > Level::Junk && Level::Junk > Level::Scam);
        assert!(Level::Known.at_least_known() && !Level::Bulk.at_least_known());
        assert!(Level::Junk.quarantined() && !Level::Unknown.quarantined());
        for l in [Level::Trusted, Level::Known, Level::Bulk, Level::Unknown, Level::Junk, Level::Scam] {
            assert_eq!(Level::parse(l.as_str()), Some(l));
        }
    }

    /// Changing Appendix A without bumping CLASSIFIER_VERSION fails here, so
    /// stored verdicts are always re-swept after a rule change (D4).
    #[test]
    fn appendix_hash_pins_the_version() {
        use sha2::{Digest, Sha256};
        let spec = include_str!("../../../docs/INBOUND-TRUST.md");
        let appendix = &spec[spec.find("## Appendix A").expect("appendix")..];
        let hash = format!("{:x}", Sha256::digest(appendix.as_bytes()));
        let pinned = (CLASSIFIER_VERSION, APPENDIX_SHA256);
        assert_eq!(
            pinned,
            (CLASSIFIER_VERSION, hash.as_str()),
            "Appendix A changed: bump CLASSIFIER_VERSION and update APPENDIX_SHA256"
        );
    }

    const APPENDIX_SHA256: &str = "a42c0e7f6326d5f7fb48cee05ea055311ceec03ebf30cf620d48bcf6136598e3";
}
