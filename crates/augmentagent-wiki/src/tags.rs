//! Person-page category tags (#2793, epic #2790).
//!
//! Field contract on `people/<slug>.md` front matter (all optional, v2):
//!
//! ```yaml
//! tags: [friend, coworker]                    # classifier-written, VOCABULARY only
//! tags_user: [friend]                         # owner-set, wins; automation never writes
//! tag_evidence:                               # one entry per classifier tag
//!   friend: ["imessage:+1...:batch:123"]      # source/message ids only, never text
//! tags_computed: 2026-11-28
//! ```
//!
//! Effective tags are `tags_user` when that key is present (even empty), else
//! `tags`. `romantic` is owner-only: every surface that is not the owner's
//! dashboard or private channel must pass tags through [`public_tags`] (or
//! read [`PageTags::effective_public`]), and any code that puts raw page text
//! into a prompt must pass it through [`redact_owner_only`] first.
//!
//! Pure string transforms: no IO, no LLM.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

/// The fixed tag vocabulary. Anything else is dropped on read and on write.
pub const VOCABULARY: [&str; 10] = [
    "friend",
    "family",
    "tech-friend",
    "coworker",
    "community-builder",
    "investor",
    "entrepreneur",
    "industry",
    "ship-lead",
    "romantic",
];

/// Tags that only owner-only surfaces may show (dashboard, owner's private
/// Discord channel/DM). Never logs, cards for other people, drafts or prompts.
pub const OWNER_ONLY_TAGS: [&str; 1] = ["romantic"];

/// Most evidence ids kept per tag; the rest add nothing a reviewer needs.
pub const MAX_EVIDENCE_PER_TAG: usize = 5;

/// Front-matter keys the classifier owns and rewrites.
const CLASSIFIER_KEYS: [&str; 3] = ["tags", "tag_evidence", "tags_computed"];
/// Every tag key, for redaction (includes the owner's `tags_user`).
const ALL_TAG_KEYS: [&str; 4] = ["tags", "tags_user", "tag_evidence", "tags_computed"];

pub fn is_known_tag(tag: &str) -> bool {
    VOCABULARY.contains(&tag)
}

pub fn is_owner_only(tag: &str) -> bool {
    OWNER_ONLY_TAGS.contains(&tag)
}

/// The one filter every non-owner surface uses: known, non-owner-only tags,
/// deduplicated, in input order.
pub fn public_tags<I, S>(tags: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = BTreeSet::new();
    tags.into_iter()
        .map(|t| t.as_ref().trim().to_string())
        .filter(|t| is_known_tag(t) && !is_owner_only(t))
        .filter(|t| seen.insert(t.clone()))
        .collect()
}

/// The tag fields of one page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageTags {
    /// Classifier tags (known vocabulary only).
    pub tags: Vec<String>,
    /// Owner tags. `Some(vec![])` means the owner cleared them all.
    pub tags_user: Option<Vec<String>>,
    pub tag_evidence: BTreeMap<String, Vec<String>>,
    pub tags_computed: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawTags {
    #[serde(default)]
    tags: Option<serde_yaml_ng::Value>,
    #[serde(default)]
    tags_user: Option<serde_yaml_ng::Value>,
    #[serde(default)]
    tag_evidence: Option<serde_yaml_ng::Value>,
    #[serde(default)]
    tags_computed: Option<serde_yaml_ng::Value>,
}

fn string_list(v: &serde_yaml_ng::Value) -> Vec<String> {
    match v {
        serde_yaml_ng::Value::Sequence(items) => items.iter().filter_map(scalar).collect(),
        other => scalar(other).into_iter().collect(),
    }
}

fn scalar(v: &serde_yaml_ng::Value) -> Option<String> {
    match v {
        serde_yaml_ng::Value::String(s) => Some(s.clone()),
        serde_yaml_ng::Value::Number(n) => Some(n.to_string()),
        serde_yaml_ng::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn known_only(list: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    list.into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| is_known_tag(t) && seen.insert(t.clone()))
        .collect()
}

impl PageTags {
    /// Parse the tag fields from a full page. A page without front matter, or
    /// with front matter that does not parse, has no tags.
    pub fn from_page(page: &str) -> Self {
        Self::try_from_page(page).unwrap_or_default()
    }

    fn try_from_page(page: &str) -> Option<Self> {
        let (front, _) = split_front_matter(page)?;
        let raw: RawTags = serde_yaml_ng::from_str(front).ok()?;
        let tags = raw
            .tags
            .as_ref()
            .map(string_list)
            .map(known_only)
            .unwrap_or_default();
        let tags_user = raw.tags_user.as_ref().map(|v| match v {
            serde_yaml_ng::Value::Null => Vec::new(),
            v => known_only(string_list(v)),
        });
        let mut tag_evidence = BTreeMap::new();
        if let Some(serde_yaml_ng::Value::Mapping(m)) = &raw.tag_evidence {
            for (k, v) in m {
                let Some(tag) = scalar(k) else { continue };
                if is_known_tag(&tag) {
                    tag_evidence.insert(tag, string_list(v));
                }
            }
        }
        let tags_computed = raw.tags_computed.as_ref().and_then(scalar);
        Some(Self {
            tags,
            tags_user,
            tag_evidence,
            tags_computed,
        })
    }

    /// `tags_user` when present, else `tags`. Owner surfaces only.
    pub fn effective(&self) -> Vec<String> {
        self.tags_user.clone().unwrap_or_else(|| self.tags.clone())
    }

    /// [`Self::effective`] through [`public_tags`]: what every other surface shows.
    pub fn effective_public(&self) -> Vec<String> {
        public_tags(self.effective())
    }

    /// The same fields with every owner-only tag and its evidence removed.
    pub fn without_owner_only(&self) -> Self {
        Self {
            tags: public_tags(&self.tags),
            tags_user: self.tags_user.as_ref().map(public_tags),
            tag_evidence: self
                .tag_evidence
                .iter()
                .filter(|(t, _)| !is_owner_only(t))
                .map(|(t, e)| (t.clone(), e.clone()))
                .collect(),
            tags_computed: self.tags_computed.clone(),
        }
    }

    fn has_owner_only(&self) -> bool {
        self.tags.iter().any(|t| is_owner_only(t))
            || self.tags_user.iter().flatten().any(|t| is_owner_only(t))
            || self.tag_evidence.keys().any(|t| is_owner_only(t))
    }
}

/// `(front matter body, rest of page after the closing delimiter)`.
fn split_front_matter(page: &str) -> Option<(&str, &str)> {
    let after = page.strip_prefix("---\n")?;
    if let Some(rest) = after.strip_prefix("---") {
        return Some(("", rest));
    }
    let end = after.find("\n---")?;
    Some((&after[..end + 1], &after[end + 4..]))
}

/// Whether `line` opens top-level key `key` (`tags:` but not `tags_user:`).
fn opens_key(line: &str, key: &str) -> bool {
    line.strip_prefix(key)
        .is_some_and(|rest| rest.starts_with(':'))
}

/// Drop top-level `keys` (and their indented / list continuation lines) from
/// front-matter text.
fn drop_keys(front: &str, keys: &[&str]) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in front.split_inclusive('\n') {
        let continuation =
            line.starts_with(' ') || line.starts_with('\t') || line.starts_with("- ");
        if skipping && continuation {
            continue;
        }
        skipping = keys.iter().any(|k| opens_key(line, k));
        if !skipping {
            out.push_str(line);
        }
    }
    out
}

fn yaml_quoted(s: &str) -> String {
    let mut q = String::with_capacity(s.len() + 2);
    q.push('"');
    for c in s.chars() {
        match c {
            '"' => q.push_str("\\\""),
            '\\' => q.push_str("\\\\"),
            '\n' => q.push_str("\\n"),
            c if c.is_control() => {}
            c => q.push(c),
        }
    }
    q.push('"');
    q
}

fn render_list(list: &[String]) -> String {
    format!("[{}]", list.join(", "))
}

fn render_fields(t: &PageTags, keys: &[&str]) -> String {
    let mut out = String::new();
    if keys.contains(&"tags") && !t.tags.is_empty() {
        out.push_str(&format!("tags: {}\n", render_list(&t.tags)));
    }
    if keys.contains(&"tags_user") {
        if let Some(user) = &t.tags_user {
            out.push_str(&format!("tags_user: {}\n", render_list(user)));
        }
    }
    if keys.contains(&"tag_evidence") && !t.tag_evidence.is_empty() {
        out.push_str("tag_evidence:\n");
        for (tag, ids) in &t.tag_evidence {
            let ids: Vec<String> = ids.iter().map(|i| yaml_quoted(i)).collect();
            out.push_str(&format!("  {tag}: [{}]\n", ids.join(", ")));
        }
    }
    if keys.contains(&"tags_computed") {
        if let Some(day) = &t.tags_computed {
            out.push_str(&format!("tags_computed: {day}\n"));
        }
    }
    out
}

fn rewrite(page: &str, fields: &PageTags, keys: &[&str]) -> Option<String> {
    let (front, rest) = split_front_matter(page)?;
    let kept = drop_keys(front, keys);
    Some(format!(
        "---\n{kept}{}---{rest}",
        render_fields(fields, keys)
    ))
}

/// Page text safe for any prompt, log or card that is not owner-only: owner-only
/// tags and their evidence are removed from `tags`, `tags_user` and
/// `tag_evidence`. Fails closed: front matter that does not parse loses every
/// tag key. Pages with nothing to remove come back unchanged.
pub fn redact_owner_only(page: &str) -> String {
    let Some((front, _)) = split_front_matter(page) else {
        return page.to_string();
    };
    match serde_yaml_ng::from_str::<RawTags>(front) {
        Ok(_) => {
            let t = PageTags::from_page(page);
            if !t.has_owner_only() && !mentions_owner_only(front) {
                return page.to_string();
            }
            rewrite(page, &t.without_owner_only(), &ALL_TAG_KEYS).unwrap_or_default()
        }
        Err(_) => {
            if !ALL_TAG_KEYS
                .iter()
                .any(|k| front.lines().any(|l| opens_key(l, k)))
            {
                return page.to_string();
            }
            rewrite(page, &PageTags::default(), &ALL_TAG_KEYS).unwrap_or_default()
        }
    }
}

/// An owner-only word inside a tag key, even in a shape the parser skipped.
fn mentions_owner_only(front: &str) -> bool {
    let mut inside = false;
    for line in front.lines() {
        let continuation =
            line.starts_with(' ') || line.starts_with('\t') || line.starts_with("- ");
        if !continuation {
            inside = ALL_TAG_KEYS.iter().any(|k| opens_key(line, k));
        }
        if inside && OWNER_ONLY_TAGS.iter().any(|t| line.contains(t)) {
            return true;
        }
    }
    false
}

/// One validated classifier tag with its evidence ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagFinding {
    pub tag: String,
    pub evidence: Vec<String>,
}

/// Merge classifier findings into a page and stamp `tags_computed: <today>`.
/// Union with the existing classifier tags and evidence (evidence-backed tags
/// are not dropped because one night's sample missed them); `tags_user` and
/// every other key are left byte-for-byte. The stamp is written even when no
/// tag changed, so the page records when it was last reviewed. Returns `None`
/// when the page would not change (same findings, same day).
pub fn apply_findings(page: &str, findings: &[TagFinding], today: &str) -> Option<String> {
    let current = PageTags::from_page(page);
    let mut next = current.clone();
    for f in findings {
        if !is_known_tag(&f.tag) || f.evidence.is_empty() {
            continue;
        }
        if !next.tags.contains(&f.tag) {
            next.tags.push(f.tag.clone());
        }
        let ids = next.tag_evidence.entry(f.tag.clone()).or_default();
        for id in &f.evidence {
            let id = id.trim();
            if !id.is_empty() && ids.len() < MAX_EVIDENCE_PER_TAG && !ids.iter().any(|i| i == id) {
                ids.push(id.to_string());
            }
        }
    }
    // A tag never stands without evidence.
    next.tags
        .retain(|t| next.tag_evidence.get(t).is_some_and(|e| !e.is_empty()));
    next.tags
        .sort_by_key(|t| VOCABULARY.iter().position(|v| v == t));
    next.tags_computed = Some(today.to_string());
    if next == current {
        return None;
    }
    rewrite(page, &next, &CLASSIFIER_KEYS)
}

/// The romantic rule (owner decision on #2793): at least two of three concrete
/// signals, each with evidence ids. In-person + flirtation is the strong pair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct RomanticSignals {
    /// An in-person meetup or hangout planned or confirmed.
    #[serde(default)]
    pub in_person: Vec<String>,
    /// Flirtatious exchanges.
    #[serde(default)]
    pub flirtation: Vec<String>,
    /// The person is a woman per an explicit signal.
    #[serde(default)]
    pub woman: Option<WomanSignal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WomanSignal {
    /// `contact_record`, `pronouns` or `owner_confirmation`. Anything else
    /// (notably a first name) does not count.
    pub basis: String,
    #[serde(default)]
    pub evidence: Vec<String>,
}

pub const WOMAN_BASES: [&str; 3] = ["contact_record", "pronouns", "owner_confirmation"];

impl RomanticSignals {
    /// Evidence ids for `romantic` when the rule is met, else `None`.
    /// `allowed` decides which ids count (ids the classifier was actually shown).
    pub fn evidence(&self, allowed: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
        let keep = |ids: &[String]| -> Vec<String> {
            ids.iter().filter(|i| allowed(i)).cloned().collect()
        };
        let in_person = keep(&self.in_person);
        let flirtation = keep(&self.flirtation);
        let woman = self
            .woman
            .as_ref()
            .filter(|w| WOMAN_BASES.contains(&w.basis.as_str()))
            .map(|w| keep(&w.evidence))
            .unwrap_or_default();
        let met = [&in_person, &flirtation, &woman]
            .iter()
            .filter(|ids| !ids.is_empty())
            .count();
        if met < 2 {
            return None;
        }
        let mut out: Vec<String> = Vec::new();
        for id in in_person.into_iter().chain(flirtation).chain(woman) {
            if !out.contains(&id) {
                out.push(id);
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "---\nkind: person\nkey: sam-example\nidentities:\n  phone: [\"+15555550100\"]\ncadence: weekly\n---\n\n# Sam Example\n\n## Relationship\nFriend from climbing.\n";

    fn finding(tag: &str, ids: &[&str]) -> TagFinding {
        TagFinding {
            tag: tag.into(),
            evidence: ids.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn vocabulary_is_the_contract() {
        assert_eq!(
            VOCABULARY,
            [
                "friend",
                "family",
                "tech-friend",
                "coworker",
                "community-builder",
                "investor",
                "entrepreneur",
                "industry",
                "ship-lead",
                "romantic"
            ]
        );
        assert!(is_owner_only("romantic"));
        assert!(!is_owner_only("friend"));
        assert!(!is_owner_only("family"));
        assert!(!is_owner_only("tech-friend"));
    }

    #[test]
    fn family_and_tech_friend_are_kept_on_read_and_write() {
        let page = "---\nkind: person\ntags: [tech-friend, family, cousin]\ntags_user: [friend, tech-friend]\n---\nbody\n";
        let t = PageTags::from_page(page);
        assert_eq!(t.tags, vec!["tech-friend", "family"]);
        assert_eq!(
            t.tags_user,
            Some(vec!["friend".to_string(), "tech-friend".to_string()])
        );
        assert_eq!(
            public_tags(["family", "tech-friend", "cousin"]),
            vec!["family", "tech-friend"]
        );
        let out = apply_findings(
            PAGE,
            &[
                finding("tech-friend", &["m2"]),
                finding("friend", &["m1"]),
                finding("family", &["m3"]),
            ],
            "2026-11-28",
        )
        .unwrap();
        assert!(
            out.contains("\ntags: [friend, family, tech-friend]\n"),
            "both new tags are written, in vocabulary order: {out}"
        );
    }

    #[test]
    fn public_tags_drops_owner_only_and_unknown() {
        assert_eq!(
            public_tags(["friend", "romantic", "bestie", "friend", "investor"]),
            vec!["friend", "investor"]
        );
    }

    #[test]
    fn unknown_tags_are_dropped_on_read_and_write() {
        let page =
            "---\nkind: person\ntags: [friend, bestie]\ntags_user: [vip, coworker]\n---\nbody\n";
        let t = PageTags::from_page(page);
        assert_eq!(t.tags, vec!["friend"]);
        assert_eq!(t.tags_user, Some(vec!["coworker".to_string()]));
        let out = apply_findings(PAGE, &[finding("bestie", &["m1"])], "2026-11-28").unwrap();
        assert!(
            !out.contains("bestie") && !out.contains("\ntags:"),
            "an unknown tag is not written: {out}"
        );
    }

    #[test]
    fn user_override_wins_even_when_empty() {
        let page = "---\ntags: [friend, investor]\ntags_user: [coworker]\n---\n";
        assert_eq!(PageTags::from_page(page).effective(), vec!["coworker"]);
        let cleared = "---\ntags: [friend]\ntags_user: []\n---\n";
        assert!(PageTags::from_page(cleared).effective().is_empty());
        let absent = "---\ntags: [friend]\n---\n";
        assert_eq!(PageTags::from_page(absent).effective(), vec!["friend"]);
    }

    #[test]
    fn effective_public_hides_romantic_from_either_source() {
        let page = "---\ntags: [friend, romantic]\n---\n";
        assert_eq!(PageTags::from_page(page).effective_public(), vec!["friend"]);
        let page = "---\ntags: [friend]\ntags_user: [romantic, coworker]\n---\n";
        assert_eq!(
            PageTags::from_page(page).effective_public(),
            vec!["coworker"]
        );
    }

    #[test]
    fn apply_writes_contract_fields_and_keeps_everything_else() {
        let out = apply_findings(
            PAGE,
            &[
                finding("coworker", &["slack:T1:C1:1.2"]),
                finding("friend", &["imessage:+15555550100:batch:7"]),
            ],
            "2026-11-28",
        )
        .unwrap();
        assert!(out.contains("tags: [friend, coworker]\n"), "{out}");
        assert!(out.contains("tag_evidence:\n  coworker: [\"slack:T1:C1:1.2\"]\n  friend: [\"imessage:+15555550100:batch:7\"]\n"), "{out}");
        assert!(out.contains("tags_computed: 2026-11-28\n"));
        assert!(out.contains("cadence: weekly\n"));
        assert!(out.ends_with("---\n\n# Sam Example\n\n## Relationship\nFriend from climbing.\n"));
        let t = PageTags::from_page(&out);
        assert_eq!(t.tags, vec!["friend", "coworker"]);
        assert_eq!(t.tags_computed.as_deref(), Some("2026-11-28"));
    }

    #[test]
    fn apply_is_idempotent_and_never_touches_tags_user() {
        let page = "---\nkind: person\ntags_user: [ship-lead]\n---\nbody\n";
        let once = apply_findings(page, &[finding("investor", &["m1"])], "2026-11-28").unwrap();
        assert!(once.contains("tags_user: [ship-lead]\n"));
        assert_eq!(
            apply_findings(&once, &[finding("investor", &["m1"])], "2026-11-28"),
            None
        );
        let next_day = apply_findings(&once, &[], "2026-12-05").unwrap();
        assert_eq!(
            next_day,
            once.replace("tags_computed: 2026-11-28", "tags_computed: 2026-12-05")
        );
    }

    #[test]
    fn apply_requires_evidence_and_unions_with_prior_tags() {
        let out = apply_findings(PAGE, &[finding("friend", &[])], "2026-11-28").unwrap();
        assert!(
            !out.contains("\ntags:") && out.contains("tags_computed: 2026-11-28\n"),
            "{out}"
        );
        let first = apply_findings(PAGE, &[finding("friend", &["m1"])], "2026-11-27").unwrap();
        let second = apply_findings(
            &first,
            &[finding("investor", &["m2"]), finding("friend", &["m3"])],
            "2026-11-28",
        )
        .unwrap();
        let t = PageTags::from_page(&second);
        assert_eq!(t.tags, vec!["friend", "investor"]);
        assert_eq!(t.tag_evidence["friend"], vec!["m1", "m3"]);
        // Rewriting does not duplicate the block.
        assert_eq!(second.matches("tag_evidence:").count(), 1);
        assert_eq!(second.matches("\ntags:").count(), 1);
    }

    #[test]
    fn evidence_is_capped_per_tag() {
        let ids: Vec<String> = (0..9).map(|i| format!("m{i}")).collect();
        let f = TagFinding {
            tag: "friend".into(),
            evidence: ids,
        };
        let out = apply_findings(PAGE, &[f], "2026-11-28").unwrap();
        assert_eq!(
            PageTags::from_page(&out).tag_evidence["friend"].len(),
            MAX_EVIDENCE_PER_TAG
        );
    }

    #[test]
    fn redact_strips_romantic_and_its_evidence_only() {
        let page = "---\nkind: person\ntags: [friend, romantic]\ntags_user: [romantic]\ntag_evidence:\n  friend: [\"m1\"]\n  romantic: [\"m2\", \"m3\"]\ntags_computed: 2026-11-28\ncadence: weekly\n---\n# Sam\n";
        let out = redact_owner_only(page);
        assert!(!out.contains("romantic"), "{out}");
        assert!(!out.contains("m2") && !out.contains("m3"), "{out}");
        assert!(
            out.contains("tags: [friend]")
                && out.contains("\"m1\"")
                && out.contains("cadence: weekly")
        );
        assert!(out.ends_with("---\n# Sam\n"));
        assert_eq!(
            redact_owner_only(PAGE),
            PAGE,
            "nothing to remove means unchanged"
        );
    }

    #[test]
    fn redact_handles_block_lists_and_fails_closed() {
        let block =
            "---\ntags:\n  - romantic\n  - friend\ntag_evidence:\n  romantic:\n    - m9\n---\nx\n";
        let out = redact_owner_only(block);
        assert!(!out.contains("romantic") && !out.contains("m9"), "{out}");
        let broken = "---\ntags: [romantic\nkind: person\n---\nx\n";
        let out = redact_owner_only(broken);
        assert!(!out.contains("romantic"), "{out}");
        assert!(out.contains("kind: person"));
    }

    #[test]
    fn romantic_needs_two_of_three_signals() {
        let all = |_: &str| true;
        let s = |ip: &[&str], fl: &[&str], w: Option<(&str, &[&str])>| RomanticSignals {
            in_person: ip.iter().map(|s| s.to_string()).collect(),
            flirtation: fl.iter().map(|s| s.to_string()).collect(),
            woman: w.map(|(b, ids)| WomanSignal {
                basis: b.into(),
                evidence: ids.iter().map(|s| s.to_string()).collect(),
            }),
        };
        assert_eq!(
            s(&["a"], &["b"], None).evidence(&all),
            Some(vec!["a".into(), "b".into()])
        );
        assert!(s(&["a"], &[], Some(("pronouns", &["c"])))
            .evidence(&all)
            .is_some());
        assert!(
            s(&["a"], &[], None).evidence(&all).is_none(),
            "one signal is not enough"
        );
        assert!(
            s(&["a"], &[], Some(("first_name", &["c"])))
                .evidence(&all)
                .is_none(),
            "a first name is never a gender signal"
        );
        assert!(
            s(&["a"], &[], Some(("pronouns", &[])))
                .evidence(&all)
                .is_none(),
            "signals need ids"
        );
        let only_shown = |id: &str| id != "invented";
        assert!(
            s(&["a"], &["invented"], None)
                .evidence(&only_shown)
                .is_none(),
            "ids must be ones the classifier saw"
        );
    }
}
