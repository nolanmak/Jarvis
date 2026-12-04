//! Identity index over `people/*.md` pages.
//!
//! Each page may declare an `identities:` block in its YAML front-matter linking
//! the same person across platforms (email, linkedin urn, discord snowflake, …).
//! The index walks `people/` once, parses front-matter, and answers
//! `(platform, id) → PersonPage` queries.
//!
//! Scale: hundreds of people pages. Linear scan on lookup is fine; no caching.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_yaml_ng::Value;
use tracing::warn;

use crate::layout::WikiLayout;
use crate::normalize::{normalize_identity, IdentityKey};

/// Multi-platform identity block lifted from a `people/<slug>.md` front-matter.
///
/// List-valued identity fields preserve legacy scalar YAML while allowing
/// multiple handles. The remaining account fields are `Option<String>`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct Identities {
    #[serde(default, deserialize_with = "one_or_many")]
    pub email: Vec<String>,
    #[serde(default)]
    pub linkedin: Option<String>,
    #[serde(default)]
    pub discord: Option<String>,
    #[serde(default)]
    pub twitter: Option<String>,
    #[serde(default)]
    pub slack: Option<String>,
    /// Telegram user ids (#1643). Numeric and multi-valued — the same person
    /// can message the bot from a second account.
    #[serde(default, deserialize_with = "one_or_many")]
    pub telegram: Vec<String>,
    /// WhatsApp JIDs (#1009). Multi-valued — a person's number JID
    /// (`<number>@s.whatsapp.net`) and their `@lid` alias commonly coexist.
    /// Lenient like the other list fields: a legacy bare scalar still parses.
    #[serde(default, deserialize_with = "one_or_many")]
    pub whatsapp: Vec<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    pub instagram: Vec<String>,
    /// E.164-normalized phone (#62). Multi-valued — a person commonly has a
    /// mobile + a work line; CRM ingestion union-merges them.
    #[serde(default, deserialize_with = "one_or_many")]
    pub phone: Vec<String>,
    /// Free-form mailing address (#62). Single-valued in practice; CRM
    /// ingestion only fills it when blank.
    #[serde(default)]
    pub address: Option<String>,
    /// iMessage handles (#883): E.164 phone numbers or Apple-ID email
    /// addresses. Multi-valued — a person can text from both. Lookup also
    /// falls back to `phone`, so Contacts-imported people resolve without
    /// duplicating numbers here.
    #[serde(default, deserialize_with = "one_or_many")]
    pub imessage: Vec<String>,
}

/// List-valued identity fields also accept a bare scalar. Pages written by
/// the CRM merge before it rendered lists (`phone: "+1…"`), hand edits on
/// GitHub and an unquoted numeric short code (`imessage: 29694`) all occur
/// on disk, and one such page must not silently vanish from the index —
/// `IdentityIndex::build` skips anything that fails to parse.
fn one_or_many<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    fn scalar(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }
    match Value::deserialize(d)? {
        Value::Null => Ok(Vec::new()),
        Value::Sequence(items) => Ok(items.iter().filter_map(scalar).collect()),
        other => scalar(&other)
            .map(|s| vec![s])
            .ok_or_else(|| D::Error::custom("expected a string or a list of strings")),
    }
}

impl Identities {
    /// Every identity on the page as a normalized [`IdentityKey`] (#3183),
    /// deduplicated. Entries that do not normalize (a short code, an
    /// address) are left out: they cannot link two pages.
    pub fn keys(&self) -> Vec<IdentityKey> {
        let lists: [(&str, &[String]); 6] = [
            ("email", &self.email),
            ("phone", &self.phone),
            ("imessage", &self.imessage),
            ("whatsapp", &self.whatsapp),
            ("telegram", &self.telegram),
            ("instagram", &self.instagram),
        ];
        let scalars = [
            ("linkedin", &self.linkedin),
            ("discord", &self.discord),
            ("twitter", &self.twitter),
            ("slack", &self.slack),
        ];
        let pairs = lists
            .into_iter()
            .flat_map(|(kind, ids)| ids.iter().map(move |id| (kind, id.as_str())))
            .chain(scalars.into_iter().filter_map(|(kind, id)| Some((kind, id.as_deref()?))));
        let mut keys: Vec<IdentityKey> = Vec::new();
        for key in pairs.filter_map(|(kind, id)| normalize_identity(kind, id)) {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }

    /// `true` if this identity block has an entry for `platform` matching `id`.
    /// Case-sensitive for IDs (emails are lowercased before comparison since
    /// address case is non-significant per RFC 5321, but we don't normalize
    /// LinkedIn URNs / Discord snowflakes / etc.).
    pub fn matches(&self, platform: &str, id: &str) -> bool {
        match platform {
            "email" => {
                let target = id.to_ascii_lowercase();
                self.email.iter().any(|e| e.to_ascii_lowercase() == target)
            }
            "linkedin" => self.linkedin.as_deref() == Some(id),
            "discord" => self.discord.as_deref() == Some(id),
            "twitter" => self.twitter.as_deref() == Some(id),
            "slack" => self.slack.as_deref() == Some(id),
            "telegram" => self.telegram.iter().any(|h| h == id),
            "whatsapp" => self.whatsapp.iter().any(|h| h == id),
            "instagram" => self.instagram.iter().any(|h| h == id),
            "phone" => {
                // E.164 ids compared verbatim (already normalized upstream).
                self.phone.iter().any(|p| p == id)
            }
            "imessage" => {
                // Handles are E.164 phones (verbatim) or Apple-ID emails
                // (case-insensitive). Phone-shaped handles also match the
                // `phone` array — most texters arrive via Contacts import.
                let email_like = id.contains('@');
                self.imessage.iter().any(|h| {
                    if email_like && h.contains('@') {
                        h.eq_ignore_ascii_case(id)
                    } else {
                        h == id
                    }
                }) || (!email_like && self.phone.iter().any(|p| p == id))
            }
            "address" => self.address.as_deref() == Some(id),
            _ => false,
        }
    }
}

/// Minimal front-matter subset we care about. `#[serde(default)]` makes every
/// field optional so legacy pages (no `identities:` block) deserialize cleanly.
#[derive(Debug, Clone, Default, Deserialize)]
struct FrontMatter {
    kind: Option<String>,
    /// Display name (#3180). Read leniently: a malformed value must not drop
    /// the page from the index.
    #[serde(default)]
    name: Option<Value>,
    status: Option<String>,
    redirect: Option<String>,
    #[serde(default)]
    identities: Identities,
    /// User-set engagement opt-in (#13). When `true` *and* the page carries
    /// a `linkedin:` identity, the LinkedIn feed trigger watches this
    /// person's posts for supportive-comment engagement. USER-SET ONLY —
    /// ingest never writes this.
    #[serde(default)]
    close: bool,
    /// Extra names this person answers to (#1539) — a nickname, a mononym,
    /// a maiden name. Fed to the message-search person resolver as exact
    /// names, so a name claimed by two pages still stays ambiguous.
    #[serde(default, deserialize_with = "one_or_many")]
    aliases: Vec<String>,
    /// Slugs of the people this person shares a household with (#1539):
    /// roommates, a partner. Naming two housemates in one message query
    /// narrows otherwise-ambiguous first names to that documented pair.
    #[serde(default, deserialize_with = "one_or_many")]
    household: Vec<String>,
}

/// One `people/<slug>.md` page + its parsed identities.
#[derive(Debug, Clone)]
pub struct PersonPage {
    pub slug: String,
    pub path: PathBuf,
    pub identities: Identities,
    /// `close: true` front-matter marker (#13). Drives LinkedIn feed-
    /// engagement opt-in.
    pub close: bool,
    /// `aliases:` front-matter (#1539), verbatim.
    pub aliases: Vec<String>,
    /// `household:` front-matter (#1539), as bare slugs: `[[sam-doe]]` and
    /// `sam-doe.md` are both written by hand and both name `sam-doe`.
    pub household: Vec<String>,
    /// Display name: front-matter `name:`, else the page's first `# ` heading.
    pub name: Option<String>,
    /// Normalized identity keys (#3183): the page's own identities plus any
    /// attached during this run by [`crate::resolve::get_or_create_person`].
    pub keys: Vec<IdentityKey>,
}

/// In-memory index of every `people/*.md` page's identity block. Rebuild on
/// demand — the walk is cheap and there's no invalidation logic to get wrong.
#[derive(Debug, Clone, Default)]
pub struct IdentityIndex {
    people: Vec<PersonPage>,
}

impl IdentityIndex {
    /// Walk `layout.people_dir()`, parse each `.md` file's front-matter, and
    /// collect every page with its parsed (possibly empty) identity block.
    ///
    /// Files that fail to parse (malformed YAML, missing delimiters, etc.)
    /// are logged and skipped — one bad page must not break the whole index.
    pub fn build(layout: &WikiLayout) -> io::Result<Self> {
        let dir = layout.people_dir();
        if !dir.exists() {
            return Ok(Self::default());
        }

        let mut people = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file()
                || path.extension().and_then(|s| s.to_str()) != Some("md")
                || matches!(path.file_name().and_then(|s| s.to_str()), Some("index.md" | "log.md"))
            {
                continue;
            }
            let slug = match path.file_stem().and_then(|s| s.to_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };

            match parse_front_matter(&path) {
                Ok((fm, name)) if fm.redirect.is_none()
                    && !matches!(fm.status.as_deref(), Some("draft" | "deprecated"))
                    && matches!(fm.kind.as_deref(), None | Some("person")) => {
                    let household = fm.household.iter().map(|s| page_slug(s)).collect();
                    let keys = fm.identities.keys();
                    people.push(PersonPage {
                        slug, path, identities: fm.identities, close: fm.close,
                        aliases: fm.aliases, household, name, keys,
                    })
                }
                Ok(_) => {}
                Err(e) => warn!(path = %path.display(), error = %e, "skipping page with bad front-matter"),
            }
        }
        Ok(Self { people })
    }

    /// O(n) scan — hundreds of pages, irrelevant at our scale. Matches on
    /// the normalized identity (#3183), so `4155550123`, `+1 415-555-0123`
    /// and `14155550123@s.whatsapp.net` all find the page holding
    /// `+14155550123`; a raw value that does not normalize still matches
    /// verbatim.
    pub fn lookup(&self, platform: &str, id: &str) -> Option<&PersonPage> {
        let key = normalize_identity(platform, id);
        self.people.iter().find(|p| {
            key.as_ref().is_some_and(|k| p.keys.contains(k)) || p.identities.matches(platform, id)
        })
    }

    /// Record that `slug` (at `path`) holds `identities`, so later lookups in
    /// the same run find it before the page is written or re-read. Used by
    /// [`crate::resolve::get_or_create_person`].
    pub(crate) fn attach(
        &mut self,
        slug: &str,
        path: &Path,
        identities: &[(String, String)],
        name: Option<&str>,
    ) {
        let i = match self.people.iter().position(|p| p.slug == slug) {
            Some(i) => i,
            None => {
                self.people.push(PersonPage {
                    slug: slug.to_string(),
                    path: path.to_path_buf(),
                    identities: Identities::default(),
                    close: false,
                    aliases: Vec::new(),
                    household: Vec::new(),
                    name: name.map(str::to_string),
                    keys: Vec::new(),
                });
                self.people.len() - 1
            }
        };
        let page = &mut self.people[i];
        for key in identities.iter().filter_map(|(k, v)| normalize_identity(k, v)) {
            if !page.keys.contains(&key) {
                page.keys.push(key);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.people.len()
    }

    pub fn is_empty(&self) -> bool {
        self.people.is_empty()
    }

    pub fn pages(&self) -> &[PersonPage] {
        &self.people
    }

    /// Pages flagged `close: true` that also carry a `linkedin:` identity —
    /// the watch-list for #13 feed engagement. Returns `(slug, linkedin_urn)`
    /// pairs.
    pub fn close_linkedin_people(&self) -> Vec<(String, String)> {
        self.people
            .iter()
            .filter(|p| p.close)
            .filter_map(|p| {
                p.identities
                    .linkedin
                    .clone()
                    .map(|urn| (p.slug.clone(), urn))
            })
            .collect()
    }
}

/// A `household:` entry as written by hand: `sam-doe`, `[[sam-doe]]` and
/// `people/sam-doe.md` all name the same page.
fn page_slug(raw: &str) -> String {
    let s = raw.trim().trim_start_matches("[[").trim_end_matches("]]").trim();
    s.trim_end_matches(".md").rsplit('/').next().unwrap_or_default().to_string()
}

/// Extract the YAML front-matter from a markdown file and deserialize it.
/// Accepts files without front-matter (returns the default front matter).
///
/// A malformed `identities.instagram` value is recovered by dropping that one
/// field (#1797): LLM ingest occasionally writes a mapping there, and losing
/// the page's email/phone identities over it is worse than losing the handle.
/// Anything else still fails, so `IdentityIndex::build` keeps skipping pages
/// whose front-matter is genuinely unusable.
fn parse_front_matter(path: &Path) -> anyhow::Result<(FrontMatter, Option<String>)> {
    let raw = fs::read_to_string(path)?;
    let fm = front_matter(path, &raw)?;
    let name = match &fm.name {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => first_heading(&raw),
    };
    Ok((fm, name))
}

/// The first `# ` heading of a page, trimmed.
fn first_heading(raw: &str) -> Option<String> {
    raw.lines()
        .find_map(|l| l.strip_prefix("# "))
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
}

fn front_matter(path: &Path, raw: &str) -> anyhow::Result<FrontMatter> {
    let yaml = match extract_yaml_block(raw) {
        Some(y) => y,
        None => return Ok(FrontMatter::default()),
    };
    match serde_yaml_ng::from_str(yaml) {
        Ok(fm) => Ok(fm),
        Err(e) => match front_matter_without_instagram(yaml) {
            Some(fm) => {
                warn!(
                    path = %path.display(),
                    field = "identities.instagram",
                    error = %e,
                    "dropping malformed identity field"
                );
                Ok(fm)
            }
            None => Err(e.into()),
        },
    }
}

/// Re-parse `yaml` with `identities.instagram` removed. `None` when the field
/// is absent (so dropping it cannot be what fixes the page), when the document
/// is not valid YAML at all, or when the rest of the front matter still fails.
fn front_matter_without_instagram(yaml: &str) -> Option<FrontMatter> {
    let mut doc: Value = serde_yaml_ng::from_str(yaml).ok()?;
    let identities = doc.get_mut("identities")?.as_mapping_mut()?;
    identities.remove("instagram")?;
    serde_yaml_ng::from_value(doc).ok()
}

/// Pull the YAML between the opening `---\n` and the next `\n---` line.
/// Returns `None` if there is no front-matter block.
fn extract_yaml_block(src: &str) -> Option<&str> {
    let after_open = src.strip_prefix("---\n").or_else(|| src.strip_prefix("---\r\n"))?;
    // Scan line-by-line for a closing `---` on its own line.
    let mut offset = 0usize;
    for line in after_open.lines() {
        if line.trim_end() == "---" {
            return Some(&after_open[..offset]);
        }
        // +1 for the newline that `lines()` strips. On the last line without a
        // trailing newline this would overshoot, but we'd only get here if the
        // closing `---` never appeared — in which case we return None below.
        offset += line.len() + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use tracing::field::{Field, Visit};
    use tracing::metadata::LevelFilter;
    use tracing::span;
    use tracing::subscriber::Interest;
    use tracing::{Event, Metadata, Subscriber};

    /// Must match the `IdentityIndex::build` page-skip event verbatim.
    const SKIP_MESSAGE: &str = "skipping page with bad front-matter";

    /// Records every event emitted while it is the thread's default
    /// subscriber, one flattened `message field=value …` line per event.
    /// Hand-rolled because the crate has no `tracing-subscriber` dependency.
    #[derive(Clone, Default)]
    struct CapturedEvents(Arc<Mutex<Vec<String>>>);

    impl CapturedEvents {
        fn lines(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Subscriber for CapturedEvents {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }

        fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
            Interest::always()
        }

        fn max_level_hint(&self) -> Option<LevelFilter> {
            Some(LevelFilter::TRACE)
        }

        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }

        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

        fn event(&self, event: &Event<'_>) {
            struct Flatten(String);
            impl Visit for Flatten {
                fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
                    if field.name() == "message" {
                        self.0.insert_str(0, &format!("{value:?}"));
                    } else {
                        self.0.push_str(&format!(" {}={value:?}", field.name()));
                    }
                }
            }
            let mut flat = Flatten(String::new());
            event.record(&mut flat);
            self.0.lock().unwrap().push(flat.0);
        }

        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }

    fn build_capturing_events(layout: &WikiLayout) -> (IdentityIndex, Vec<String>) {
        let captured = CapturedEvents::default();
        let index = tracing::subscriber::with_default(captured.clone(), || {
            IdentityIndex::build(layout).unwrap()
        });
        (index, captured.lines())
    }

    fn write_page(dir: &Path, slug: &str, front_matter: &str) {
        let path = dir.join(format!("{slug}.md"));
        let body = format!("---\n{front_matter}\n---\n\n# {slug}\n");
        fs::write(path, body).unwrap();
    }

    fn layout_with_pages(pages: &[(&str, &str)]) -> (TempDir, WikiLayout) {
        let dir = TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        fs::create_dir_all(layout.people_dir()).unwrap();
        for (slug, fm) in pages {
            write_page(&layout.people_dir(), slug, fm);
        }
        (dir, layout)
    }

    #[test]
    fn parses_identities_block() {
        let (_d, layout) = layout_with_pages(&[(
            "jane",
            "kind: person\nkey: jane\nidentities:\n  email: [jane@corp.example.com, jane@personal.example.com]\n  linkedin: urn:li:fsd_profile:XYZ\n  discord: \"999\"",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        let page = index.lookup("linkedin", "urn:li:fsd_profile:XYZ").unwrap();
        assert_eq!(page.slug, "jane");
        assert_eq!(page.identities.linkedin.as_deref(), Some("urn:li:fsd_profile:XYZ"));
        assert_eq!(page.identities.email.len(), 2);
    }

    #[test]
    fn close_flag_parsed_and_filters_to_linkedin_people() {
        let (_d, layout) = layout_with_pages(&[
            (
                "jane",
                "kind: person\nkey: jane\nclose: true\nidentities:\n  linkedin: urn:li:fsd_profile:JANE",
            ),
            (
                "bob",
                // close but no linkedin identity → excluded from watch-list
                "kind: person\nkey: bob\nclose: true\nidentities:\n  email: [bob@x.example.com]",
            ),
            (
                "carol",
                // linkedin but not close → excluded
                "kind: person\nkey: carol\nidentities:\n  linkedin: urn:li:fsd_profile:CAROL",
            ),
        ]);
        let index = IdentityIndex::build(&layout).unwrap();
        let jane = index.lookup("linkedin", "urn:li:fsd_profile:JANE").unwrap();
        assert!(jane.close);
        let watch = index.close_linkedin_people();
        assert_eq!(watch.len(), 1);
        assert_eq!(watch[0].0, "jane");
        assert_eq!(watch[0].1, "urn:li:fsd_profile:JANE");
    }

    #[test]
    fn close_defaults_false_when_absent() {
        let (_d, layout) = layout_with_pages(&[(
            "jane",
            "kind: person\nkey: jane\nidentities:\n  linkedin: urn:li:fsd_profile:JANE",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        assert!(!index.pages()[0].close);
        assert!(index.close_linkedin_people().is_empty());
    }

    #[test]
    fn legacy_page_without_identities_block_deserializes_to_default() {
        let (_d, layout) = layout_with_pages(&[(
            "aadit",
            "kind: person\nkey: aadit\ncreated: 2026-04-18",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.pages()[0].identities, Identities::default());
    }

    #[test]
    fn lookup_by_email_is_case_insensitive() {
        let (_d, layout) = layout_with_pages(&[(
            "jane",
            "kind: person\nkey: jane\nidentities:\n  email: [Jane@Corp.Example.COM]",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        assert!(index.lookup("email", "jane@corp.example.com").is_some());
        assert!(index.lookup("email", "JANE@CORP.EXAMPLE.COM").is_some());
    }

    #[test]
    fn lookup_by_discord_matches_exact() {
        let (_d, layout) = layout_with_pages(&[(
            "bob",
            "kind: person\nkey: bob\nidentities:\n  discord: \"999\"",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        assert!(index.lookup("discord", "999").is_some());
        assert!(index.lookup("discord", "000").is_none());
    }

    #[test]
    fn lookup_by_telegram_matches_any_declared_user_id() {
        let (_d, layout) = layout_with_pages(&[(
            "bob",
            "kind: person\nkey: bob\nidentities:\n  telegram: [\"55501\", \"55502\"]",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        assert!(index.lookup("telegram", "55502").is_some());
        assert!(index.lookup("telegram", "55503").is_none());
    }

    #[test]
    fn lookup_miss_returns_none() {
        let (_d, layout) = layout_with_pages(&[(
            "jane",
            "kind: person\nkey: jane\nidentities:\n  discord: \"999\"",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        assert!(index.lookup("twitter", "999").is_none());
    }

    #[test]
    fn unknown_platform_returns_none() {
        let (_d, layout) = layout_with_pages(&[(
            "jane",
            "kind: person\nkey: jane\nidentities:\n  discord: \"999\"",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        assert!(index.lookup("signal", "999").is_none());
    }

    #[test]
    fn lookup_by_imessage_handle_matches_declared_handles() {
        let (_d, layout) = layout_with_pages(&[(
            "jane",
            "kind: person\nkey: jane\nidentities:\n  imessage: [\"+14155550123\", \"Jane@iCloud.example.com\"]",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        // E.164 handles compare verbatim (normalized upstream)
        assert!(index.lookup("imessage", "+14155550123").is_some());
        // Apple-ID email handles are case-insensitive like email
        assert!(index.lookup("imessage", "jane@icloud.example.com").is_some());
        assert!(index.lookup("imessage", "+10000000000").is_none());
    }

    #[test]
    fn imessage_lookup_falls_back_to_phone_identities() {
        // most iMessage handles are plain phone numbers; a person imported
        // from Contacts with only `phone:` must resolve without duplicate
        // bookkeeping in `imessage:`
        let (_d, layout) = layout_with_pages(&[(
            "bob",
            "kind: person\nkey: bob\nidentities:\n  phone: [\"+14155550999\"]",
        )]);
        let index = IdentityIndex::build(&layout).unwrap();
        assert!(index.lookup("imessage", "+14155550999").is_some());
        // but not the reverse: an imessage email handle is not a phone
        assert!(index.lookup("phone", "bob@icloud.example.com").is_none());
    }

    #[test]
    fn list_identity_fields_accept_legacy_scalars() {
        let dir = tempfile::TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.people_dir()).unwrap();
        std::fs::write(
            layout.people_dir().join("legacy.md"),
            "---\nkind: person\nidentities:\n  email: a@example.com\n  phone: \"+15550001\"\n  imessage: 29694\n---\n",
        )
        .unwrap();
        let index = IdentityIndex::build(&layout).unwrap();
        assert_eq!(index.len(), 1, "scalar-shaped page must still index");
        let p = index.lookup("phone", "+15550001").expect("scalar phone");
        assert_eq!(p.identities.email, vec!["a@example.com"]);
        assert_eq!(p.identities.imessage, vec!["29694"], "number stringified");
        assert!(index.lookup("imessage", "29694").is_some());
    }

    #[test]
    fn instagram_accepts_scalar_and_list_shapes() {
        let (_d, layout) = layout_with_pages(&[
            (
                "scalar-person",
                "kind: person\nidentities:\n  instagram: scalar_handle",
            ),
            (
                "sequence-person",
                "kind: person\nidentities:\n  instagram: [first_handle, second_handle]",
            ),
        ]);

        let index = IdentityIndex::build(&layout).unwrap();

        assert_eq!(index.len(), 2, "both shapes must index");
        assert_eq!(
            index.lookup("instagram", "scalar_handle").map(|p| p.slug.as_str()),
            Some("scalar-person")
        );
        assert_eq!(
            index.lookup("instagram", "first_handle").map(|p| p.slug.as_str()),
            Some("sequence-person")
        );
        assert_eq!(
            index.lookup("instagram", "second_handle").map(|p| p.slug.as_str()),
            Some("sequence-person")
        );
    }

    #[test]
    fn malformed_instagram_keeps_page_indexed_with_its_other_identities() {
        let (_d, layout) = layout_with_pages(&[(
            "jane",
            "kind: person\nclose: true\naliases: Janey\nhousehold: \"[[sam-doe]]\"\nidentities:\n  email: jane@example.com\n  phone: \"+15555550123\"\n  instagram:\n    handle: jane_handle",
        )]);

        let (index, events) = build_capturing_events(&layout);

        let page = index
            .pages()
            .iter()
            .find(|p| p.slug == "jane")
            .expect("page stays indexed");
        assert!(page.identities.instagram.is_empty(), "malformed handle dropped");
        assert!(page.close);
        assert_eq!(page.aliases, ["Janey"]);
        assert_eq!(page.household, ["sam-doe"]);
        assert_eq!(
            index.lookup("email", "jane@example.com").map(|p| p.slug.as_str()),
            Some("jane")
        );
        assert_eq!(
            index.lookup("phone", "+15555550123").map(|p| p.slug.as_str()),
            Some("jane")
        );
        assert!(index.lookup("instagram", "jane_handle").is_none());

        assert!(
            events
                .iter()
                .any(|e| e.contains("identities.instagram") && !e.contains(SKIP_MESSAGE)),
            "expected a field-specific warning, got {events:?}"
        );
        assert!(
            !events.iter().any(|e| e.contains(SKIP_MESSAGE)),
            "recovered page must not be reported as skipped, got {events:?}"
        );
    }

    #[test]
    fn malformed_non_instagram_identity_still_skips_the_page() {
        let (_d, layout) = layout_with_pages(&[
            ("ok", "kind: person\nidentities:\n  discord: \"111\""),
            (
                "bad-email",
                "kind: person\nidentities:\n  email:\n    addr: nope\n  instagram: jane_handle",
            ),
        ]);

        let (index, events) = build_capturing_events(&layout);

        assert_eq!(index.len(), 1, "dropping instagram must not rescue the page");
        assert!(index.lookup("discord", "111").is_some());
        assert!(index.lookup("instagram", "jane_handle").is_none());
        assert!(
            events
                .iter()
                .any(|e| e.contains(SKIP_MESSAGE) && e.contains("bad-email.md")),
            "expected the page-skip warning, got {events:?}"
        );
        assert!(
            !events.iter().any(|e| e.contains("identities.instagram")),
            "no field recovery happened, got {events:?}"
        );
    }

    #[test]
    fn whatsapp_accepts_list_and_scalar_shapes() {
        // A person legitimately has a number JID and a @lid alias, so LLM
        // ingest writes lists; legacy pages carry a bare scalar. Both must
        // parse — a shape mismatch silently drops the page from the index.
        let dir = tempfile::TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.people_dir()).unwrap();
        std::fs::write(
            layout.people_dir().join("w1.md"),
            "---\nkind: person\nidentities:\n  whatsapp:\n    - \"1234567890@s.whatsapp.net\"\n    - \"111222333444555@lid\"\n---\n",
        )
        .unwrap();
        std::fs::write(
            layout.people_dir().join("w2.md"),
            "---\nkind: person\nidentities:\n  whatsapp: \"15550001111\"\n---\n",
        )
        .unwrap();
        let index = IdentityIndex::build(&layout).unwrap();
        assert_eq!(index.len(), 2, "both shapes must index");
        assert_eq!(
            index.lookup("whatsapp", "111222333444555@lid").map(|p| p.slug.as_str()),
            Some("w1")
        );
        assert_eq!(
            index.lookup("whatsapp", "1234567890@s.whatsapp.net").map(|p| p.slug.as_str()),
            Some("w1")
        );
        assert_eq!(
            index.lookup("whatsapp", "15550001111").map(|p| p.slug.as_str()),
            Some("w2")
        );
    }

    #[test]
    fn aliases_and_household_accept_list_and_scalar_and_default_empty() {
        let (_d, layout) = layout_with_pages(&[
            ("alex-rivera", "kind: person\naliases: [Alex, \"Lex\"]\nhousehold:\n  - \"[[sam-doe]]\"\n  - people/kai-doe.md"),
            ("sam-doe", "kind: person\naliases: Sam\nhousehold: alex-rivera"),
            ("pat-lee", "kind: person\nkey: pat-lee"),
        ]);
        let index = IdentityIndex::build(&layout).unwrap();
        let page = |s: &str| index.pages().iter().find(|p| p.slug == s).expect("indexed");
        // Wiki-link and `.md` forms both name a bare slug; scalars parse too.
        assert_eq!(page("alex-rivera").aliases, ["Alex", "Lex"]);
        assert_eq!(page("alex-rivera").household, ["sam-doe", "kai-doe"]);
        assert_eq!(page("sam-doe").aliases, ["Sam"]);
        assert_eq!(page("sam-doe").household, ["alex-rivera"]);
        assert!(page("pat-lee").aliases.is_empty() && page("pat-lee").household.is_empty());
    }

    #[test]
    fn malformed_yaml_is_skipped_not_fatal() {
        let dir = TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        fs::create_dir_all(layout.people_dir()).unwrap();
        // Valid page first.
        write_page(
            &layout.people_dir(),
            "ok",
            "kind: person\nkey: ok\nidentities:\n  discord: \"111\"",
        );
        // Intentionally broken YAML (unclosed array).
        let broken = layout.people_dir().join("broken.md");
        fs::write(broken, "---\nidentities:\n  email: [one,\n---\n\n# broken\n").unwrap();

        let (index, events) = build_capturing_events(&layout);
        // Broken skipped, good one present.
        assert_eq!(index.len(), 1);
        assert!(index.lookup("discord", "111").is_some());
        assert!(
            events
                .iter()
                .any(|e| e.contains(SKIP_MESSAGE) && e.contains("broken.md")),
            "expected the page-skip warning, got {events:?}"
        );
    }

    #[test]
    fn empty_people_dir_yields_empty_index() {
        let dir = TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        let index = IdentityIndex::build(&layout).unwrap();
        assert!(index.is_empty());
    }

    #[test]
    fn missing_people_dir_yields_empty_index_not_error() {
        let dir = TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        // Note: never created layout.people_dir()
        let index = IdentityIndex::build(&layout).unwrap();
        assert!(index.is_empty());
    }
}
