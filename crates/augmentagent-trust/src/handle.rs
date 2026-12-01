//! Sender handles and registrable domains (spec Glossary).

use augmentagent_messages::handles;

/// The trust key for a sender: `handles::canonical` (`phone:+E164`,
/// `email:addr`, `me`), except digit-only 3–6 character iMessage senders,
/// which `canonical` cannot parse, become `sc:<digits>` (short codes).
pub fn sender_handle(platform: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    let bare = trimmed.strip_prefix("imessage:").unwrap_or(trimmed);
    if platform == "imessage" && (3..=6).contains(&bare.len()) && bare.bytes().all(|b| b.is_ascii_digit()) {
        return format!("sc:{bare}");
    }
    handles::canonical(trimmed)
}

/// The handle without its namespace (`phone:+1555…` → `+1555…`), the form
/// `owner_sent_recipients` and the exporters store.
pub fn bare(handle: &str) -> &str {
    for prefix in ["phone:", "email:", "sc:"] {
        if let Some(rest) = handle.strip_prefix(prefix) {
            return rest;
        }
    }
    handle
}

pub fn is_short_code(handle: &str) -> bool {
    handle.starts_with("sc:")
}

/// Second-level labels under which the registrable domain takes three
/// labels (`bbc.co.uk`). A small fixed list instead of the full public
/// suffix list: enough to keep `evil.co.uk` and `bank.co.uk` apart, and
/// over-grouping only ever blocks more.
const MULTI_LABEL_SUFFIXES: &[&str] = &[
    "co.uk", "org.uk", "ac.uk", "gov.uk", "ltd.uk", "plc.uk", "me.uk", "com.au", "net.au", "org.au",
    "edu.au", "gov.au", "co.nz", "org.nz", "co.jp", "ne.jp", "or.jp", "co.in", "co.za", "com.br",
    "com.mx", "com.ar", "com.cn", "com.hk", "com.sg", "com.tr", "co.kr", "co.il", "com.tw", "github.io",
    "herokuapp.com", "vercel.app", "netlify.app", "pages.dev", "web.app", "firebaseapp.com",
];

/// `www.login.example.co.uk` → `example.co.uk`; IP literals stay as they are.
pub fn registrable_domain(host: &str) -> String {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.parse::<std::net::IpAddr>().is_ok() || !host.contains('.') {
        return host;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let take = if labels.len() >= 3 && MULTI_LABEL_SUFFIXES.contains(&labels[labels.len() - 2..].join(".").as_str()) {
        3
    } else {
        2
    };
    labels[labels.len().saturating_sub(take)..].join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_follow_the_archive_canonical_form_with_short_codes() {
        assert_eq!(sender_handle("imessage", "+14155550123"), "phone:+14155550123"); // pii-ok synthetic
        assert_eq!(sender_handle("gmail", "Jane <Jane@Example.com>"), "email:jane@example.com");
        assert_eq!(sender_handle("imessage", "26473"), "sc:26473");
        assert_eq!(sender_handle("imessage", "imessage:73981"), "sc:73981");
        assert_eq!(sender_handle("imessage", "me"), "me");
        assert_eq!(bare("phone:+14155550123"), "+14155550123"); // pii-ok synthetic
        assert_eq!(bare("email:a@b.example"), "a@b.example");
        assert!(is_short_code("sc:26473"));
    }

    #[test]
    fn registrable_domains_group_subdomains_and_keep_suffix_owners_apart() {
        assert_eq!(registrable_domain("www.login.Example.com."), "example.com");
        assert_eq!(registrable_domain("secure.bank.co.uk"), "bank.co.uk");
        assert_ne!(registrable_domain("evil.co.uk"), registrable_domain("bank.co.uk"));
        assert_eq!(registrable_domain("user.github.io"), "user.github.io");
        assert_eq!(registrable_domain("192.0.2.4"), "192.0.2.4");
        assert_eq!(registrable_domain("localhost"), "localhost");
    }
}
