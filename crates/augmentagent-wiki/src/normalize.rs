//! Identity normalization (#3183): one canonical key per identity.
//!
//! The same phone arrived as `14155550123`, `4155550123` and
//! `+1 415-555-0123`, and each spelling became its own person page. Every
//! comparison between identities goes through [`normalize_identity`], so
//! all spellings of one number, address or handle compare equal.
//!
//! Pure: no IO, no environment, no lookups.

/// Canonical kinds a normalized identity can have. A WhatsApp number JID and
/// a phone-shaped iMessage handle both become [`PHONE`], so they meet the
/// person's `phone:` entries. An `@lid` id hides the number and stays its
/// own kind.
pub const PHONE: &str = "phone";
pub const EMAIL: &str = "email";
pub const WHATSAPP_LID: &str = "whatsapp_lid";

/// A normalized identity: compare these, never raw strings.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IdentityKey {
    pub kind: &'static str,
    pub value: String,
}

impl std::fmt::Display for IdentityKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.kind, self.value)
    }
}

/// Normalize one `identities:` entry of platform `kind`.
///
/// - `phone`: E.164. Ten digits, or eleven starting with `1`, get the US
///   `+1`. A number written with `+` keeps its country code. Short codes and
///   anything that is not a phone number give `None`.
/// - `email`: trimmed and lowercased; `Name <addr>` gives `addr`.
/// - `imessage`: an email-shaped handle is an email, anything else a phone.
/// - `whatsapp`: `<digits>@s.whatsapp.net` is a phone; `<id>@lid` stays a
///   `whatsapp_lid`; a group (`@g.us`) is not a person.
/// - `twitter`, `instagram`, `telegram`: a leading `@` is dropped and the
///   handle lowercased.
/// - `linkedin`, `discord`, `slack`: opaque account ids, trimmed only (their
///   APIs treat them as case-sensitive).
///
/// Any other kind (`address`, unknown platforms) gives `None`: it is not an
/// identity two pages can be matched on.
pub fn normalize_identity(kind: &str, raw: &str) -> Option<IdentityKey> {
    let raw = raw.trim();
    let key = |kind: &'static str, value: String| Some(IdentityKey { kind, value });
    match kind.trim().to_ascii_lowercase().as_str() {
        "phone" => key(PHONE, normalize_phone(raw)?),
        "email" => key(EMAIL, normalize_email(raw)?),
        "imessage" if raw.contains('@') => key(EMAIL, normalize_email(raw)?),
        "imessage" => key(PHONE, normalize_phone(raw)?),
        "whatsapp" => normalize_whatsapp(raw),
        "twitter" => key("twitter", normalize_handle(raw)?),
        "instagram" => key("instagram", normalize_handle(raw)?),
        "telegram" => key("telegram", normalize_handle(raw)?),
        "linkedin" => key("linkedin", opaque_id(raw)?),
        "discord" => key("discord", opaque_id(raw)?),
        "slack" => key("slack", opaque_id(raw)?),
        _ => None,
    }
}

/// E.164 with a US default. Formatting characters (spaces, dashes, dots,
/// parentheses) and a `tel:` prefix are tolerated; letters are not.
fn normalize_phone(raw: &str) -> Option<String> {
    let s = raw.strip_prefix("tel:").unwrap_or(raw).trim();
    let plus = s.starts_with('+');
    let body = if plus { &s[1..] } else { s };
    if !body.chars().all(|c| c.is_ascii_digit() || " -.()".contains(c)) {
        return None;
    }
    let digits: String = body.chars().filter(char::is_ascii_digit).collect();
    match (plus, digits.len()) {
        (true, 8..=15) => Some(format!("+{digits}")),
        (false, 10) => Some(format!("+1{digits}")),
        (false, 11) if digits.starts_with('1') => Some(format!("+{digits}")),
        _ => None,
    }
}

fn normalize_email(raw: &str) -> Option<String> {
    // A header form (`Matt Elder <matt@example.com>`) names its address.
    let raw = match (raw.rfind('<'), raw.strip_suffix('>')) {
        (Some(open), Some(inner)) => &inner[open + 1..],
        _ => raw,
    };
    let s = raw.strip_prefix("mailto:").unwrap_or(raw).trim().to_lowercase();
    let (local, domain) = s.split_once('@')?;
    let valid = !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !s.chars().any(char::is_whitespace);
    valid.then_some(s)
}

fn normalize_whatsapp(raw: &str) -> Option<IdentityKey> {
    let s = raw.to_ascii_lowercase();
    if let Some(id) = s.strip_suffix("@lid") {
        let valid = !id.is_empty() && id.chars().all(|c| c.is_ascii_digit());
        return valid.then(|| IdentityKey { kind: WHATSAPP_LID, value: s.clone() });
    }
    let number = s
        .strip_suffix("@s.whatsapp.net")
        .or_else(|| s.strip_suffix("@c.us"))
        .unwrap_or(&s);
    if number.contains('@') {
        return None; // a group (`@g.us`) or another server: not a person
    }
    // A JID's user part is the number with its country code but no `+`.
    let digits = number.trim_start_matches('+');
    let value = if digits.len() >= 8 && digits.chars().all(|c| c.is_ascii_digit()) {
        normalize_phone(&format!("+{digits}"))
    } else {
        normalize_phone(number)
    }?;
    Some(IdentityKey { kind: PHONE, value })
}

fn normalize_handle(raw: &str) -> Option<String> {
    let s = raw.trim_start_matches('@').to_lowercase();
    (!s.is_empty() && !s.chars().any(char::is_whitespace)).then_some(s)
}

fn opaque_id(raw: &str) -> Option<String> {
    (!raw.is_empty()).then(|| raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(kind: &str, raw: &str) -> Option<(String, String)> {
        normalize_identity(kind, raw).map(|k| (k.kind.to_string(), k.value))
    }

    fn some(kind: &str, value: &str) -> Option<(String, String)> {
        Some((kind.to_string(), value.to_string()))
    }

    #[test]
    fn phones_in_every_format_become_one_e164() {
        let us = "+14155550123";
        for raw in [
            "14155550123",
            "4155550123",
            "+14155550123",
            "+1 415-555-0123",
            "(415) 555-0123",
            "415.555.0123",
            "1 (415) 555 0123",
            "tel:+14155550123",
            "  4155550123  ",
        ] {
            assert_eq!(norm("phone", raw), some(PHONE, us), "{raw:?}");
        }
    }

    #[test]
    fn foreign_numbers_with_plus_keep_their_country_code() {
        let table = [
            ("+44 20 7946 0958", "+442079460958"),
            ("+33 1 23 45 67 89", "+33123456789"),
            ("+91 98765 43210", "+919876543210"),
        ];
        for (raw, want) in table {
            assert_eq!(norm("phone", raw), some(PHONE, want), "{raw:?}");
        }
    }

    #[test]
    fn short_codes_and_garbage_are_not_phones() {
        for raw in [
            "",
            "   ",
            "29694",
            "555-0123",
            "911",
            "24155550123",       // 11 digits not starting with 1
            "123456789012",      // 12 digits, no +
            "+1234567",          // too short even with +
            "+1234567890123456", // longer than E.164 allows
            "call me",
            "415-555-0123 ext 4",
            "phone-14155550123",
            "+",
        ] {
            assert_eq!(norm("phone", raw), None, "{raw:?}");
        }
    }

    #[test]
    fn emails_are_trimmed_and_lowercased() {
        let table = [
            ("Matt.Elder@Example.com", Some("matt.elder@example.com")),
            ("  a@b.example  ", Some("a@b.example")),
            ("mailto:A@Example.org", Some("a@example.org")),
            ("Matt Elder <Matt@Example.com>", Some("matt@example.com")),
            ("not-an-email", None),
            ("@example.com", None),
            ("a@", None),
            ("a b@example.com", None),
            ("a@b@example.com", None),
        ];
        for (raw, want) in table {
            assert_eq!(norm("email", raw), want.and_then(|v| some(EMAIL, v)), "{raw:?}");
        }
    }

    #[test]
    fn imessage_handles_are_phones_or_emails() {
        assert_eq!(norm("imessage", "+1 (415) 555-0123"), some(PHONE, "+14155550123"));
        assert_eq!(norm("imessage", "Matt@Example.com"), some(EMAIL, "matt@example.com"));
        assert_eq!(norm("imessage", "29694"), None, "short codes are not people");
    }

    #[test]
    fn whatsapp_number_jids_are_phones_and_lids_stay_lids() {
        let table = [
            ("14155550123@s.whatsapp.net", some(PHONE, "+14155550123")),
            ("442079460958@s.whatsapp.net", some(PHONE, "+442079460958")),
            ("14155550123@c.us", some(PHONE, "+14155550123")), // pii-ok synthetic
            ("+1 415 555 0123", some(PHONE, "+14155550123")),
            ("14155550123", some(PHONE, "+14155550123")),
            ("123456789012345@lid", some(WHATSAPP_LID, "123456789012345@lid")),
            ("123456789012345@LID", some(WHATSAPP_LID, "123456789012345@lid")),
            ("120363001234567890@g.us", None),
            ("abc@lid", None),
            ("@lid", None),
            ("", None),
        ];
        for (raw, want) in table {
            assert_eq!(norm("whatsapp", raw), want, "{raw:?}");
        }
    }

    #[test]
    fn handles_drop_the_at_sign_and_are_lowercased() {
        let table = [
            ("twitter", "@MattElder", some("twitter", "mattelder")),
            ("instagram", "Matt.Elder", some("instagram", "matt.elder")),
            ("telegram", "@Matt_E", some("telegram", "matt_e")),
            ("telegram", "123456789", some("telegram", "123456789")),
            ("twitter", "@", None),
            ("instagram", "two words", None),
        ];
        for (kind, raw, want) in table {
            assert_eq!(norm(kind, raw), want, "{kind}:{raw:?}");
        }
    }

    #[test]
    fn opaque_account_ids_keep_their_case() {
        assert_eq!(
            norm("linkedin", " urn:li:fsd_profile:ACoAAB "),
            some("linkedin", "urn:li:fsd_profile:ACoAAB")
        );
        assert_eq!(norm("slack", "U01ABC"), some("slack", "U01ABC"));
        assert_eq!(norm("discord", "123456789012345678"), some("discord", "123456789012345678"));
        assert_eq!(norm("discord", "  "), None);
    }

    #[test]
    fn kinds_are_case_insensitive_and_unknown_kinds_are_none() {
        assert_eq!(norm("Email", "a@example.com"), some(EMAIL, "a@example.com"));
        assert_eq!(norm("address", "1 Main St"), None);
        assert_eq!(norm("fax", "4155550123"), None);
    }

    #[test]
    fn display_is_kind_colon_value() {
        let k = normalize_identity("phone", "4155550123").unwrap();
        assert_eq!(k.to_string(), "phone:+14155550123");
    }
}
