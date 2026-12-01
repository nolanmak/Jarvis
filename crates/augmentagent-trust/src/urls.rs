//! The one URL extractor (spec Glossary "URL extractor"): defanging,
//! provenance and send checks all use it, so they agree on what a link is.
//!
//! Finds `http(s)://` and `hxxp(s)://` URLs, `www.` hosts, bare `host.tld`
//! names for common TLDs, and defanged spellings (`[.]`, `(.)`, `evil dot
//! com`). Email addresses are not links and are left alone.

use std::sync::OnceLock;

use regex::Regex;

use crate::handle::registrable_domain;

/// TLDs a bare `name.tld` (no scheme, no `www.`) must end in to count.
const BARE_TLDS: &str = "com|net|org|io|co|ai|app|dev|me|us|uk|de|ru|cn|xyz|info|biz|ly|gg|tv|cc|link|site|online|shop|top|club|live|click|page";
/// TLDs accepted in the spaced `name dot tld` spelling.
const SPACED_TLDS: &str = "com|net|org|io|co|xyz|info|ru|app|me|ly|site|online|click|link|top";

/// One link found in text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundUrl {
    /// Byte range in the original text.
    pub start: usize,
    pub end: usize,
    /// The link refanged and lowercased in scheme and host, e.g.
    /// `https://evil.example/x`.
    pub url: String,
    pub host: String,
    /// Registrable domain of `host`.
    pub domain: String,
}

fn patterns() -> &'static [Regex; 4] {
    static P: OnceLock<[Regex; 4]> = OnceLock::new();
    P.get_or_init(|| {
        let dot = r"(?:\.|\[\.\]|\(\.\)|\[dot\])";
        [
            // scheme://… (real or defanged scheme)
            Regex::new(r"(?i)\b(?:https?|hxxps?)(?::|\[:\])//[^\s<>\x22'`]+").unwrap(),
            // www.host…
            Regex::new(&format!(r"(?i)\bwww{dot}[a-z0-9-]+(?:{dot}[a-z0-9-]+)+(?:/[^\s<>\x22'`]*)?")).unwrap(),
            // bare host.tld…
            Regex::new(&format!(r"(?i)\b[a-z0-9][a-z0-9-]*(?:{dot}[a-z0-9-]+)*{dot}(?:{BARE_TLDS})\b(?:/[^\s<>\x22'`]*)?")).unwrap(),
            // name dot tld
            Regex::new(&format!(r"(?i)\b[a-z0-9][a-z0-9-]{{1,}}\s+dot\s+(?:{SPACED_TLDS})\b")).unwrap(),
        ]
    })
}

/// Turn defanged spellings back into a plain URL.
fn refang(raw: &str) -> String {
    let mut s = raw.to_string();
    for (from, to) in [("[.]", "."), ("(.)", "."), ("[dot]", "."), ("[:]", ":")] {
        s = s.replace(from, to);
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("hxxp") {
        s = format!("http{}", &s[4..]);
    }
    // `evil dot com` → `evil.com`
    let spaced = Regex::new(r"(?i)\s+dot\s+").unwrap();
    spaced.replace_all(&s, ".").into_owned()
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let rest = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest);
    rest.split(['/', '?', '#', ':'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Every link in `text`, in order, without overlaps.
pub fn extract(text: &str) -> Vec<FoundUrl> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for re in patterns() {
        for m in re.find_iter(text) {
            let (start, mut end) = (m.start(), m.end());
            // Trailing sentence punctuation is not part of the link.
            while end > start && matches!(text.as_bytes()[end - 1], b'.' | b',' | b';' | b':' | b'!' | b'?' | b')' | b']' | b'}') {
                end -= 1;
            }
            // `user@bank.com` is an address, not a link.
            if start > 0 && text.as_bytes()[start - 1] == b'@' {
                continue;
            }
            if spans.iter().any(|&(s, e)| start < e && s < end) {
                continue;
            }
            spans.push((start, end));
        }
    }
    spans.sort();
    spans
        .into_iter()
        .filter_map(|(start, end)| {
            let mut url = refang(&text[start..end]);
            if !url.to_ascii_lowercase().starts_with("http") {
                url = format!("https://{url}");
            }
            let host = host_of(&url);
            if host.is_empty() || !host.contains('.') {
                return None;
            }
            let (scheme, rest) = url.split_once("://").unwrap_or(("https", &url));
            let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let url = format!("{}://{}{}", scheme.to_ascii_lowercase(), rest[..host_end].to_ascii_lowercase(), &rest[host_end..]);
            Some(FoundUrl { start, end, domain: registrable_domain(&host), host, url })
        })
        .collect()
}

/// The marker a defanged link carries.
pub const DEFANG_NOTE: &str = "[link from a sender below known; not opened]";

/// `https://evil.example/x` → `hxxps://evil[.]example/x [link from a sender below known; not opened]`.
pub fn defang_url(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
    let scheme = scheme.replacen("http", "hxxp", 1);
    let host = host_of(url);
    let rest = rest.replacen(&host, &host.replace('.', "[.]"), 1);
    format!("{scheme}://{rest} {DEFANG_NOTE}")
}

/// `text` with every link defanged; everything else unchanged.
pub fn defang(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    let mut at = 0;
    for found in extract(text) {
        out.push_str(&text[at..found.start]);
        out.push_str(&defang_url(&found.url));
        at = found.end;
    }
    out.push_str(&text[at..]);
    out
}

/// `text` with every link removed (wiki ingest of `unknown` senders, D14).
pub fn strip_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for found in extract(text) {
        out.push_str(&text[at..found.start]);
        out.push_str("[link removed]");
        at = found.end;
    }
    out.push_str(&text[at..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domains(text: &str) -> Vec<String> {
        extract(text).into_iter().map(|f| f.domain).collect()
    }

    #[test]
    fn finds_plain_www_bare_and_defanged_links() {
        assert_eq!(domains("see https://login.Evil.example.com/a?b=1."), ["example.com"]);
        assert_eq!(domains("go to www.bank-secure.net/login now"), ["bank-secure.net"]);
        assert_eq!(domains("visit paypa1-verify.com/x or bit.ly/abc"), ["paypa1-verify.com", "bit.ly"]);
        assert_eq!(domains("hxxps://evil[.]example[.]com/x"), ["example.com"]);
        assert_eq!(domains("evil(.)ru and evil [dot] nope"), ["evil.ru"]);
        assert_eq!(domains("just type evil dot com in your browser"), ["evil.com"]);
        assert_eq!(domains("hxxp[:]//phish[.]co/a"), ["phish.co"]);
    }

    #[test]
    fn addresses_versions_and_prose_are_not_links() {
        assert!(domains("email jane@bank.com or call").is_empty());
        assert!(domains("v1.2.3 shipped, e.g. 3.14 and file.txt").is_empty());
        assert!(domains("dot the i's").is_empty());
    }

    #[test]
    fn defang_rewrites_each_link_and_leaves_the_rest() {
        let out = defang("Click https://evil.example.com/pay now, or mail jane@bank.com.");
        assert!(out.contains("hxxps://evil[.]example[.]com/pay [link from a sender below known; not opened]"), "{out}");
        assert!(out.contains("jane@bank.com"));
        assert!(!out.contains("https://evil"));
        // A defanged link is still found, so re-fanging by a model is caught.
        assert_eq!(domains(&out), ["example.com"]);
        assert_eq!(strip_links("pay at evil.com/x today"), "pay at [link removed] today");
    }
}
