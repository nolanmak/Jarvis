//! Typed CRM view over `wiki/people/*.md` (#2798, epic #2790).
//!
//! The wiki stays the source of truth (epic D1). This module is the one place
//! the MCP server (`augmentagent crm mcp`), the Discord `/crm` commands and
//! the weekly drifting digest read contacts from, and the one place they
//! write through. Reads tolerate absence: every field of the shared contract
//! (`strength`, `tags`, `tags_user`, `tag_evidence`, `tags_computed`,
//! `cadence`, `close`, `trust`, `topics`, `identities`, `events`) is optional.
//!
//! Write rules (schema/wiki-skill.md, epic D5): a surface may set
//! `tags_user:` (the owner's own tags, which always win over classifier
//! `tags:`) and append to the `## Notes` and `## Interactions` sections.
//! Nothing here writes classifier fields, `strength`, other user-set fields,
//! or creates pages. Every other byte of the page is preserved.
//!
//! `romantic` is owner-only (epic D4). It counts only when the owner set it in
//! `tags_user`; a classifier `romantic` in `tags` is ignored everywhere. A
//! [`Audience::Shared`] read never shows it, and a shared edit can neither add
//! it nor silently remove one it cannot see.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use serde::Serialize;
use serde_yaml_ng::Value as Yaml;

/// The fixed tag vocabulary (epic D3). One list, owned by [`crate::tags`].
pub const TAG_VOCABULARY: [&str; crate::tags::VOCABULARY.len()] = crate::tags::VOCABULARY;
/// The owner-only tag.
pub const ROMANTIC: &str = "romantic";
/// Strength (0-100) at or above which a contact counts as strong.
pub const STRONG_STRENGTH: f64 = 40.0;
/// Days without contact before a strong contact with no cadence drifts.
pub const DEFAULT_DRIFT_DAYS: i64 = 30;

const NOTES: &str = "Notes";
const INTERACTIONS: &str = "Interactions";
const MAX_NOTE_CHARS: usize = 2000;
const MAX_BODY_CHARS: usize = 4000;
/// Cap on a lead's `why`, which is a reason line, not a report.
const MAX_WHY_CHARS: usize = 200;
/// The classifier tag the lead scorer may add (#2794).
pub const SHIP_LEAD_TAG: &str = "ship-lead";

/// Who will see the output. Decides whether `romantic` exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    /// The owner, in a private surface (owner-flagged MCP server, the private
    /// Jarvis channel, the owner's DM).
    Owner,
    /// Anything else. The default.
    Shared,
}

impl Audience {
    fn allows(self, tag: &str) -> bool {
        tag != ROMANTIC || self == Audience::Owner
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrmError {
    UnknownTag(String),
    UnknownRole(String),
    RomanticOwnerOnly,
    EmptyNote,
    BadDate(String),
    BadKind(String),
    BadSlug(String),
    BadShipLead(String),
    NotFound(String),
    Io(String),
}

impl fmt::Display for CrmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTag(t) => write!(
                f,
                "unknown tag `{t}`; allowed: {}",
                TAG_VOCABULARY
                    .iter()
                    .filter(|t| **t != ROMANTIC)
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::UnknownRole(r) => write!(
                f,
                "unknown role `{r}`; allowed: {}",
                crate::roles::ROLE_VOCABULARY.join(", ")
            ),
            Self::RomanticOwnerOnly => f.write_str("that tag is owner-only and not available here"),
            Self::EmptyNote => f.write_str("note text is empty"),
            Self::BadDate(d) => write!(f, "date `{d}` is not YYYY-MM-DD"),
            Self::BadKind(k) => write!(
                f,
                "interaction kind `{k}` must be a short word (letters, digits, dashes)"
            ),
            Self::BadSlug(s) => write!(f, "`{s}` is not a person page slug"),
            Self::BadShipLead(why) => write!(f, "ship_lead is not writable: {why}"),
            Self::NotFound(s) => write!(f, "no person page `{s}`"),
            Self::Io(e) => write!(f, "wiki io: {e}"),
        }
    }
}

impl std::error::Error for CrmError {}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Strength {
    /// 0-100. A 0-1 score (the schema's original example) is scaled up.
    pub score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub computed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msgs_365d: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_since_last: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Event {
    pub date: String,
    pub kind: String,
}

/// A validated fit against one Ship Systems fleet offering, ready to write as
/// `ship_lead:` (#2794). The scorer owns these four fields; the owner's
/// `stage:` is theirs and [`set_ship_lead`] carries it over untouched.
#[derive(Debug, Clone, PartialEq)]
pub struct ShipLead {
    pub offering: String,
    /// 0-1.
    pub fit: f64,
    pub why: String,
    pub computed: String,
}

impl ShipLead {
    /// A slug-shaped offering, a finite fit in 0-1, a non-empty `why` folded
    /// onto one bounded line, and a `YYYY-MM-DD` stamp.
    pub fn new(offering: &str, fit: f64, why: &str, computed: &str) -> Result<Self, CrmError> {
        let bad = |why: String| Err(CrmError::BadShipLead(why));
        let offering = offering.trim().to_string();
        if offering.is_empty()
            || offering.len() > 64
            || !offering
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return bad(format!("`{offering}` is not an offering id"));
        }
        if !fit.is_finite() || !(0.0..=1.0).contains(&fit) {
            return bad(format!("fit `{fit}` is not 0-1"));
        }
        let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
        if why.is_empty() {
            return bad("no reason given".into());
        }
        Ok(Self {
            offering,
            fit,
            why: truncate_chars(&why, MAX_WHY_CHARS),
            computed: valid_date(computed)?,
        })
    }
}

/// One person page, parsed.
#[derive(Debug, Clone, Default)]
pub struct Contact {
    pub slug: String,
    pub path: PathBuf,
    pub name: String,
    /// Classifier tags (`tags:`).
    pub tags: Vec<String>,
    /// Owner tags (`tags_user:`); present means they win, even when empty.
    pub tags_user: Option<Vec<String>>,
    pub tag_evidence: BTreeMap<String, Vec<String>>,
    pub tags_computed: Option<String>,
    /// Validated machine-owned Ship Systems fleet fit, if present.
    pub ship_lead: Option<ShipLead>,
    /// What the person does (`roles:`), known values only. Independent of tags.
    pub roles: Vec<String>,
    /// Orgs from `affiliations:` the person has not left (`until:` unset).
    pub orgs: Vec<String>,
    /// `crm_exclude:` marks the owner's own page, a bot or a service.
    pub crm_exclude: bool,
    pub strength: Option<Strength>,
    pub cadence: Option<String>,
    pub close: Option<bool>,
    pub trust: Option<i64>,
    pub topics: Vec<String>,
    pub identities: BTreeMap<String, Vec<String>>,
    pub events: Vec<Event>,
    pub notes: Vec<String>,
    pub interactions: Vec<String>,
    pub last_interaction: Option<NaiveDate>,
    pub body: String,
}

/// What a surface may show of a contact.
#[derive(Debug, Clone, Serialize)]
pub struct ContactView {
    pub slug: String,
    pub name: String,
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags_user: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags_classifier: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tag_evidence: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags_computed: Option<String>,
    pub roles: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strength: Option<Strength>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_since_last: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cadence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub identities: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<Event>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub interactions: Vec<String>,
}

/// Compact row for list results.
#[derive(Debug, Clone, Serialize)]
pub struct ContactSummary {
    pub slug: String,
    pub name: String,
    pub tags: Vec<String>,
    pub roles: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strength: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_since_last: Option<i64>,
}

impl Contact {
    /// Score on the 0-100 scale; 0 when the page has none.
    pub fn score(&self) -> f64 {
        self.strength.as_ref().map_or(0.0, |s| s.score)
    }

    /// Effective tags: `tags_user` when present, else classifier `tags`.
    /// A classifier `romantic` never counts (D4).
    fn effective_tags(&self) -> Vec<String> {
        match &self.tags_user {
            Some(user) => user.clone(),
            None => self
                .tags
                .iter()
                .filter(|t| *t != ROMANTIC)
                .cloned()
                .collect(),
        }
    }

    pub fn visible_tags(&self, audience: Audience) -> Vec<String> {
        self.effective_tags()
            .into_iter()
            .filter(|t| audience.allows(t))
            .collect()
    }

    pub fn has_owner_only_tag(&self) -> bool {
        self.effective_tags().iter().any(|t| t == ROMANTIC)
    }

    /// Days since the last contact as of `today`: the strength snapshot's
    /// `days_since_last` aged by the days since it was computed, or the latest
    /// `## Interactions` entry, whichever is more recent.
    pub fn days_since_last(&self, today: NaiveDate) -> Option<i64> {
        let from_strength = self.strength.as_ref().and_then(|s| {
            let base = s.days_since_last?;
            let aged = s
                .computed
                .as_deref()
                .and_then(parse_date)
                .map_or(0, |c| (today - c).num_days().max(0));
            Some(base + aged)
        });
        let from_log = self.last_interaction.map(|d| (today - d).num_days().max(0));
        match (from_strength, from_log) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn cadence_days(&self) -> Option<i64> {
        match self
            .cadence
            .as_deref()?
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "daily" => Some(1),
            "weekly" => Some(7),
            "bi-weekly" | "biweekly" | "fortnightly" => Some(14),
            "monthly" => Some(30),
            "quarterly" => Some(90),
            _ => None,
        }
    }

    pub fn first_name(&self) -> &str {
        self.name.split_whitespace().next().unwrap_or(&self.name)
    }

    pub fn summary(&self, audience: Audience, today: NaiveDate) -> ContactSummary {
        ContactSummary {
            slug: self.slug.clone(),
            name: self.name.clone(),
            tags: self.visible_tags(audience),
            roles: self.roles.clone(),
            strength: self.strength.as_ref().map(|s| s.score),
            days_since_last: self.days_since_last(today),
        }
    }

    pub fn view(&self, audience: Audience, today: NaiveDate) -> ContactView {
        let keep = |v: &Vec<String>| {
            v.iter()
                .filter(|t| audience.allows(t))
                .cloned()
                .collect::<Vec<_>>()
        };
        ContactView {
            slug: self.slug.clone(),
            name: self.name.clone(),
            tags: self.visible_tags(audience),
            tags_user: self.tags_user.as_ref().map(keep),
            tags_classifier: self
                .tags
                .iter()
                .filter(|t| *t != ROMANTIC)
                .cloned()
                .collect(),
            tag_evidence: self
                .tag_evidence
                .iter()
                .filter(|(t, _)| audience.allows(t))
                .map(|(t, ids)| (t.clone(), ids.clone()))
                .collect(),
            tags_computed: self.tags_computed.clone(),
            roles: self.roles.clone(),
            strength: self.strength.clone(),
            days_since_last: self.days_since_last(today),
            cadence: self.cadence.clone(),
            close: self.close,
            trust: self.trust,
            topics: self.topics.clone(),
            identities: self.identities.clone(),
            events: self.events.clone(),
            notes: self.notes.clone(),
            interactions: self.interactions.clone(),
        }
    }

    /// The page body (no frontmatter), capped, for `get_person`.
    pub fn body_excerpt(&self) -> String {
        truncate_chars(&self.body, MAX_BODY_CHARS)
    }

    fn haystack(&self, audience: Audience) -> String {
        let mut parts = vec![self.name.clone(), self.slug.clone()];
        parts.extend(self.topics.iter().cloned());
        parts.extend(self.visible_tags(audience));
        parts.extend(self.roles.iter().cloned());
        parts.extend(self.identities.values().flatten().cloned());
        parts.join(" ").to_lowercase()
    }
}

// ---------------------------------------------------------------- reading

/// Parse every live person page in `people_dir`. Pages marked
/// `status: deprecated` or carrying a `redirect:` are merged duplicates and
/// are skipped; so are pages whose `kind` is something other than `person`.
pub fn load_contacts(people_dir: &Path) -> Vec<Contact> {
    let Ok(rd) = std::fs::read_dir(people_dir) else {
        return Vec::new();
    };
    let mut out: Vec<Contact> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("md"))
        .filter_map(|p| {
            let src = std::fs::read_to_string(&p).ok()?;
            parse_contact(&p, &src)
        })
        .collect();
    out.sort_by(|a, b| a.slug.cmp(&b.slug));
    out
}

/// Parse one page. `None` for redirects, deprecated and non-person pages.
pub fn parse_contact(path: &Path, src: &str) -> Option<Contact> {
    let slug = path.file_stem()?.to_string_lossy().into_owned();
    if matches!(slug.as_str(), "index" | "log") {
        return None;
    }
    let (fm, body) = match split_frontmatter(src) {
        Some(s) => (
            serde_yaml_ng::from_str::<Yaml>(&src[s.yaml_start..s.yaml_end]).unwrap_or(Yaml::Null),
            &src[s.body_start..],
        ),
        None => (Yaml::Null, src),
    };
    let get = |k: &str| fm.get(k);
    if get("redirect").is_some() || matches!(get("status").and_then(scalar).as_deref(), Some("draft" | "deprecated"))
    {
        return None;
    }
    if let Some(kind) = get("kind").and_then(scalar) {
        if kind != "person" {
            return None;
        }
    }
    let interactions = section_bullets(body, INTERACTIONS);
    let last_interaction = interactions
        .iter()
        .filter_map(|l| parse_date(l.split(':').next().unwrap_or("")))
        .max();
    Some(Contact {
        name: display_name(get("name").and_then(scalar), body, &slug),
        slug,
        path: path.to_path_buf(),
        tags: get("tags").map(string_list).unwrap_or_default(),
        tags_user: get("tags_user").map(string_list),
        tag_evidence: get("tag_evidence").map(string_map).unwrap_or_default(),
        tags_computed: get("tags_computed").and_then(scalar),
        ship_lead: get("ship_lead").and_then(parse_ship_lead),
        roles: crate::roles::known_roles(get("roles").map(string_list).unwrap_or_default()),
        orgs: get("affiliations").map(current_orgs).unwrap_or_default(),
        crm_exclude: get("crm_exclude").is_some(),
        strength: get("strength").and_then(parse_strength),
        cadence: get("cadence").and_then(scalar),
        close: get("close").and_then(Yaml::as_bool),
        trust: get("trust").and_then(Yaml::as_i64),
        topics: get("topics").map(string_list).unwrap_or_default(),
        identities: get("identities").map(string_map).unwrap_or_default(),
        events: get("events")
            .and_then(Yaml::as_sequence)
            .map(|seq| {
                seq.iter()
                    .filter_map(|e| {
                        Some(Event {
                            date: e.get("date").and_then(scalar)?,
                            kind: e
                                .get("kind")
                                .and_then(scalar)
                                .unwrap_or_else(|| "other".into()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        notes: section_bullets(body, NOTES),
        interactions,
        last_interaction,
        body: body.trim().to_string(),
    })
}

fn parse_strength(v: &Yaml) -> Option<Strength> {
    let raw = v.get("score").and_then(number)?;
    let score = if raw <= 1.0 { raw * 100.0 } else { raw };
    Some(Strength {
        score: (score * 10.0).round() / 10.0,
        computed: v.get("computed").and_then(scalar),
        msgs_365d: v.get("msgs_365d").and_then(number).map(|n| n as i64),
        days_since_last: v.get("days_since_last").and_then(number).map(|n| n as i64),
        channels: v.get("channels").map(string_list).unwrap_or_default(),
    })
}

/// Orgs from `affiliations: [{org, until}]` the person has not left.
fn current_orgs(v: &Yaml) -> Vec<String> {
    v.as_sequence()
        .into_iter()
        .flatten()
        .filter(|a| a.get("until").and_then(scalar).is_none())
        .filter_map(|a| a.get("org").and_then(scalar))
        .collect()
}

/// Reject partial or malformed hand-written lead objects rather than exposing
/// them as scored data. Offering recognition belongs to the configured catalog.
fn parse_ship_lead(v: &Yaml) -> Option<ShipLead> {
    ShipLead::new(
        &v.get("offering").and_then(scalar)?,
        v.get("fit").and_then(number)?,
        &v.get("why").and_then(scalar)?,
        &v.get("computed").and_then(scalar)?,
    )
    .ok()
}

fn number(v: &Yaml) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn scalar(v: &Yaml) -> Option<String> {
    match v {
        Yaml::String(s) => Some(s.clone()),
        Yaml::Number(n) => Some(n.to_string()),
        Yaml::Bool(b) => Some(b.to_string()),
        _ => None,
    }
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

fn string_list(v: &Yaml) -> Vec<String> {
    match v {
        Yaml::Sequence(seq) => seq.iter().filter_map(scalar).collect(),
        other => scalar(other).into_iter().collect(),
    }
}

fn string_map(v: &Yaml) -> BTreeMap<String, Vec<String>> {
    v.as_mapping()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((scalar(k)?, string_list(v))))
                .filter(|(_, v)| !v.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn display_name(fm_name: Option<String>, body: &str, slug: &str) -> String {
    if let Some(n) = fm_name {
        return n;
    }
    // Only the first non-blank body line can name the page.
    if let Some(line) = body.lines().map(str::trim).find(|l| !l.is_empty()) {
        if let Some(h) = line.strip_prefix("# ") {
            return h.trim().to_string();
        }
        if let Some(b) = line.strip_prefix("**").and_then(|r| r.strip_suffix("**")) {
            if !b.trim().is_empty() {
                return b.trim().to_string();
            }
        }
    }
    slug.split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn parse_date(s: &str) -> Option<NaiveDate> {
    let s = s.trim();
    NaiveDate::parse_from_str(s.get(..10).unwrap_or(s), "%Y-%m-%d").ok()
}

// ---------------------------------------------------------------- queries

#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub text: String,
    /// The contact must carry every tag listed.
    pub tags: Vec<String>,
    /// The contact must carry this role (`roles:`).
    pub role: Option<String>,
    pub min_strength: Option<f64>,
}

/// Search, strongest first. Asking for `romantic` on a shared surface is an
/// error, not an empty result, so callers can say why.
pub fn search<'a>(
    contacts: &'a [Contact],
    q: &SearchQuery,
    audience: Audience,
) -> Result<Vec<&'a Contact>, CrmError> {
    let tags = normalize_tags(&q.tags)?;
    if tags.iter().any(|t| !audience.allows(t)) {
        return Err(CrmError::RomanticOwnerOnly);
    }
    let role = match q.role.as_deref().map(|r| r.trim().to_lowercase()) {
        Some(r) if r.is_empty() => None,
        Some(r) if crate::roles::is_known_role(&r) => Some(r),
        Some(r) => return Err(CrmError::UnknownRole(r)),
        None => None,
    };
    let needle = q.text.trim().to_lowercase();
    let mut hits: Vec<&Contact> = contacts
        .iter()
        .filter(|c| needle.is_empty() || c.haystack(audience).contains(&needle))
        .filter(|c| {
            let have = c.visible_tags(audience);
            tags.iter().all(|t| have.contains(t))
        })
        .filter(|c| role.as_ref().is_none_or(|r| c.roles.contains(r)))
        .filter(|c| q.min_strength.is_none_or(|m| c.score() >= m))
        .collect();
    hits.sort_by(|a, b| {
        b.score()
            .total_cmp(&a.score())
            .then_with(|| a.slug.cmp(&b.slug))
    });
    Ok(hits)
}

pub enum Resolved<'a> {
    One(&'a Contact),
    Many(Vec<&'a Contact>),
    None,
}

/// Find one contact by slug, full name, or name/slug fragment.
pub fn resolve<'a>(contacts: &'a [Contact], query: &str) -> Resolved<'a> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Resolved::None;
    }
    let as_slug = q.split_whitespace().collect::<Vec<_>>().join("-");
    let pick = |v: Vec<&'a Contact>| match v.len() {
        0 => None,
        1 => Some(Resolved::One(v[0])),
        _ => Some(Resolved::Many(v)),
    };
    let exact: Vec<_> = contacts
        .iter()
        .filter(|c| {
            c.slug.to_lowercase() == q
                || c.slug.to_lowercase() == as_slug
                || c.name.to_lowercase() == q
        })
        .collect();
    if let Some(r) = pick(exact) {
        return r;
    }
    let partial: Vec<_> = contacts
        .iter()
        .filter(|c| c.name.to_lowercase().contains(&q) || c.slug.to_lowercase().contains(&as_slug))
        .collect();
    pick(partial).unwrap_or(Resolved::None)
}

pub struct Drift<'a> {
    pub contact: &'a Contact,
    pub days: i64,
    pub threshold: i64,
}

/// Strong contacts gone quiet, strongest first. `days` overrides each
/// contact's cadence; without either, [`DEFAULT_DRIFT_DAYS`] applies.
pub fn drifting(
    contacts: &[Contact],
    today: NaiveDate,
    days: Option<i64>,
    min_strength: f64,
) -> Vec<Drift<'_>> {
    let mut out: Vec<Drift<'_>> = contacts
        .iter()
        .filter(|c| c.score() >= min_strength)
        .filter_map(|c| {
            let since = c.days_since_last(today)?;
            let threshold = days
                .or_else(|| c.cadence_days())
                .unwrap_or(DEFAULT_DRIFT_DAYS);
            (since >= threshold).then_some(Drift {
                contact: c,
                days: since,
                threshold,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        b.contact
            .score()
            .total_cmp(&a.contact.score())
            .then_with(|| b.days.cmp(&a.days))
    });
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub total: usize,
    pub with_strength: usize,
    pub strong: usize,
    pub drifting: usize,
    pub by_tag: BTreeMap<String, usize>,
    /// Counts for strength 0-19, 20-39, 40-59, 60-79, 80-100.
    pub strength_buckets: [usize; 5],
}

pub fn stats(contacts: &[Contact], today: NaiveDate, audience: Audience) -> Stats {
    let mut by_tag = BTreeMap::new();
    let mut buckets = [0usize; 5];
    for c in contacts {
        for t in c.visible_tags(audience) {
            *by_tag.entry(t).or_insert(0) += 1;
        }
        if c.strength.is_some() {
            buckets[((c.score() / 20.0) as usize).min(4)] += 1;
        }
    }
    Stats {
        total: contacts.len(),
        with_strength: contacts.iter().filter(|c| c.strength.is_some()).count(),
        strong: contacts
            .iter()
            .filter(|c| c.score() >= STRONG_STRENGTH)
            .count(),
        drifting: drifting(contacts, today, None, STRONG_STRENGTH).len(),
        by_tag,
        strength_buckets: buckets,
    }
}

impl Stats {
    /// A compact monospace table for chat surfaces.
    pub fn render_table(&self) -> String {
        let mut s = String::from("```\n");
        s.push_str(&format!("{:<18}{:>6}\n", "contacts", self.total));
        s.push_str(&format!("{:<18}{:>6}\n", "scored", self.with_strength));
        s.push_str(&format!("{:<18}{:>6}\n", "strong (40+)", self.strong));
        s.push_str(&format!("{:<18}{:>6}\n", "drifting", self.drifting));
        s.push_str("\nstrength\n");
        let max = self
            .strength_buckets
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .max(1);
        for (i, n) in self.strength_buckets.iter().enumerate() {
            let label = format!(
                "{:>3}-{:<3}",
                i * 20,
                if i == 4 { 100 } else { i * 20 + 19 }
            );
            let bar = "#".repeat((n * 20).div_ceil(max).min(20));
            s.push_str(&format!("  {label} {n:>5} {bar}\n"));
        }
        if !self.by_tag.is_empty() {
            s.push_str("\ntags\n");
            for (t, n) in &self.by_tag {
                s.push_str(&format!("  {t:<18}{n:>5}\n"));
            }
        }
        s.push_str("```");
        s
    }
}

// ---------------------------------------------------------------- writes

/// Validate and dedupe tags against the vocabulary (case-insensitive).
pub fn normalize_tags(tags: &[String]) -> Result<Vec<String>, CrmError> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.trim().to_lowercase();
        if t.is_empty() {
            continue;
        }
        if !TAG_VOCABULARY.contains(&t.as_str()) {
            return Err(CrmError::UnknownTag(t));
        }
        if !out.contains(&t) {
            out.push(t);
        }
    }
    Ok(out)
}

/// Replace the page's `tags_user:` with `tags`, touching nothing else.
///
/// On a shared surface `romantic` cannot be set, and an existing owner
/// `romantic` (which that surface cannot see) is carried over unchanged.
pub fn set_tags_user(src: &str, tags: &[String], audience: Audience) -> Result<String, CrmError> {
    let mut tags = normalize_tags(tags)?;
    if tags.iter().any(|t| !audience.allows(t)) {
        return Err(CrmError::RomanticOwnerOnly);
    }
    if audience == Audience::Shared {
        let had_romantic = front_value(src, "tags_user")
            .map(|v| string_list(&v))
            .is_some_and(|v| v.iter().any(|t| t.trim().eq_ignore_ascii_case(ROMANTIC)));
        if had_romantic {
            tags.push(ROMANTIC.to_string());
        }
    }
    Ok(replace_front_key(
        src,
        "tags_user",
        &format!("tags_user: [{}]\n", tags.join(", ")),
    ))
}

/// Replace top-level `key` (and the indented or list lines it owns) with
/// `line`, appending it when the page has no such key. Every other byte of
/// the frontmatter and the body is preserved; a page without frontmatter gets
/// one holding `line` alone.
fn replace_front_key(src: &str, key: &str, line: &str) -> String {
    let Some(s) = split_frontmatter(src) else {
        return format!("---\n{line}---\n{src}");
    };
    let yaml = &src[s.yaml_start..s.yaml_end];
    let mut out_yaml = String::with_capacity(yaml.len() + line.len());
    let mut replaced = false;
    let mut skipping = false;
    for l in yaml.split_inclusive('\n') {
        if skipping {
            if l.starts_with(' ') || l.starts_with('\t') || l.starts_with("- ") || l.trim() == "-" {
                continue;
            }
            skipping = false;
        }
        if !replaced && is_top_key(l, key) {
            out_yaml.push_str(line);
            replaced = true;
            skipping = true;
            continue;
        }
        out_yaml.push_str(l);
    }
    if !replaced {
        if !out_yaml.is_empty() && !out_yaml.ends_with('\n') {
            out_yaml.push('\n');
        }
        out_yaml.push_str(line);
    }
    format!("{}{}{}", &src[..s.yaml_start], out_yaml, &src[s.yaml_end..])
}

/// Write the scorer-owned `ship_lead:` object, and append the classifier
/// `ship-lead` tag when `tag` is set (#2794).
///
/// Only those two keys change: an owner `stage:` inside `ship_lead` is
/// carried over, `tags_user` is never touched, and a tag already on the page
/// is never removed — a later run below the threshold leaves it alone.
pub fn set_ship_lead(src: &str, lead: &ShipLead, tag: bool) -> String {
    // A JSON string literal is also a YAML double-quoted scalar, so this
    // escapes a `why` or `stage` holding `"`, `\` or `:` for the flow mapping.
    let quoted = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    let stage = front_value(src, "ship_lead")
        .and_then(|v| v.get("stage").and_then(scalar))
        .map(|s| format!(", stage: {}", quoted(&s)))
        .unwrap_or_default();
    let object = format!(
        "ship_lead: {{offering: {}, fit: {:.2}, why: {}, computed: {}{stage}}}\n",
        lead.offering,
        lead.fit,
        quoted(&lead.why),
        lead.computed
    );
    let mut out = replace_front_key(src, "ship_lead", &object);
    let mut tags = front_value(src, "tags")
        .map(|v| string_list(&v))
        .unwrap_or_default();
    if tag && !tags.iter().any(|t| t == SHIP_LEAD_TAG) {
        tags.push(SHIP_LEAD_TAG.to_string());
        out = replace_front_key(&out, "tags", &format!("tags: [{}]\n", tags.join(", ")));
    }
    out
}

fn front_value(src: &str, key: &str) -> Option<Yaml> {
    let s = split_frontmatter(src)?;
    let fm = serde_yaml_ng::from_str::<Yaml>(&src[s.yaml_start..s.yaml_end]).ok()?;
    fm.get(key).cloned()
}

fn is_top_key(line: &str, key: &str) -> bool {
    line.strip_prefix(key)
        .is_some_and(|rest| rest.trim_start().starts_with(':'))
}

/// Append `- <date>: <text>` to `## Notes`. Text is flattened to one line so
/// it cannot open a section or close the frontmatter.
pub fn append_note(src: &str, date: &str, text: &str) -> Result<String, CrmError> {
    let date = valid_date(date)?;
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return Err(CrmError::EmptyNote);
    }
    Ok(append_bullet(
        src,
        NOTES,
        &format!("- {date}: {}", truncate_chars(&flat, MAX_NOTE_CHARS)),
    ))
}

/// Append `- <date>: <kind>` to `## Interactions`.
pub fn append_interaction(src: &str, kind: &str, date: &str) -> Result<String, CrmError> {
    let date = valid_date(date)?;
    let k = kind.trim().to_lowercase();
    let ok =
        !k.is_empty() && k.len() <= 32 && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !ok {
        return Err(CrmError::BadKind(kind.to_string()));
    }
    Ok(append_bullet(src, INTERACTIONS, &format!("- {date}: {k}")))
}

fn valid_date(date: &str) -> Result<String, CrmError> {
    let d = date.trim();
    match NaiveDate::parse_from_str(d, "%Y-%m-%d") {
        Ok(p) if d.len() == 10 => Ok(p.format("%Y-%m-%d").to_string()),
        _ => Err(CrmError::BadDate(date.to_string())),
    }
}

fn append_bullet(src: &str, heading: &str, bullet: &str) -> String {
    let body_start = split_frontmatter(src).map_or(0, |s| s.body_start);
    let lines: Vec<&str> = src[body_start..].split_inclusive('\n').collect();
    let mut in_fence = false;
    let mut start = None;
    let mut end = lines.len();
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
        }
        if in_fence {
            continue;
        }
        let is_heading = t.starts_with("# ") || t.starts_with("## ");
        if start.is_some() && is_heading {
            end = i;
            break;
        }
        if start.is_none()
            && t.strip_prefix("## ")
                .is_some_and(|h| h.trim().eq_ignore_ascii_case(heading))
        {
            start = Some(i);
        }
    }
    let mut out = src[..body_start].to_string();
    match start {
        Some(s) => {
            // After the section's last non-blank line.
            let last = (s..end)
                .rev()
                .find(|&i| !lines[i].trim().is_empty())
                .unwrap_or(s);
            for l in &lines[..=last] {
                out.push_str(l);
            }
            if !out.ends_with('\n') {
                out.push('\n');
            }
            if last == s {
                out.push('\n');
            }
            out.push_str(bullet);
            out.push('\n');
            for l in &lines[last + 1..] {
                out.push_str(l);
            }
        }
        None => {
            for l in &lines {
                out.push_str(l);
            }
            if !out.ends_with('\n') {
                out.push('\n');
            }
            if !out.ends_with("\n\n") {
                out.push('\n');
            }
            out.push_str(&format!("## {heading}\n\n{bullet}\n"));
        }
    }
    out
}

fn section_bullets(body: &str, heading: &str) -> Vec<String> {
    let mut found = false;
    let mut out = Vec::new();
    for l in body.lines() {
        let t = l.trim();
        if let Some(h) = t.strip_prefix("## ") {
            if found {
                break;
            }
            found = h.trim().eq_ignore_ascii_case(heading);
            continue;
        }
        if found {
            if let Some(b) = t.strip_prefix("- ") {
                out.push(b.to_string());
            }
        }
    }
    out
}

/// Resolve `slug` to an existing page under `people_dir`, following one
/// `redirect:` hop from a merged duplicate. Never creates anything.
pub fn page_path(people_dir: &Path, slug: &str) -> Result<PathBuf, CrmError> {
    let path = slug_path(people_dir, slug)?;
    let src = std::fs::read_to_string(&path).map_err(|e| CrmError::Io(e.to_string()))?;
    let redirect = split_frontmatter(&src)
        .and_then(|s| serde_yaml_ng::from_str::<Yaml>(&src[s.yaml_start..s.yaml_end]).ok())
        .and_then(|fm| fm.get("redirect").and_then(scalar));
    match redirect {
        Some(target) => {
            let target = target.trim_start_matches("people/");
            let target = target.strip_suffix(".md").unwrap_or(target);
            slug_path(people_dir, target)
        }
        None => Ok(path),
    }
}

fn slug_path(people_dir: &Path, slug: &str) -> Result<PathBuf, CrmError> {
    let s = slug.trim();
    let valid = !s.is_empty()
        && !s.starts_with('.')
        && s.len() <= 200
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        return Err(CrmError::BadSlug(slug.to_string()));
    }
    let path = people_dir.join(format!("{s}.md"));
    if !path.is_file() {
        return Err(CrmError::NotFound(s.to_string()));
    }
    Ok(path)
}

/// Read-modify-write one person page. The new text replaces the file
/// atomically (temp file + rename), and an unchanged page is not rewritten.
pub fn update_page(
    people_dir: &Path,
    slug: &str,
    edit: impl FnOnce(&str) -> Result<String, CrmError>,
) -> Result<PathBuf, CrmError> {
    let path = page_path(people_dir, slug)?;
    let io = |e: std::io::Error| CrmError::Io(e.to_string());
    let src = std::fs::read_to_string(&path).map_err(io)?;
    let next = edit(&src)?;
    if next != src {
        let tmp = path.with_extension(format!("md.crm-{}.tmp", std::process::id()));
        std::fs::write(&tmp, &next).map_err(io)?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            io(e)
        })?;
    }
    Ok(path)
}

// ---------------------------------------------------------------- helpers

struct Frontmatter {
    yaml_start: usize,
    yaml_end: usize,
    body_start: usize,
}

fn split_frontmatter(src: &str) -> Option<Frontmatter> {
    let yaml_start = if src.starts_with("---\n") {
        4
    } else if src.starts_with("---\r\n") {
        5
    } else {
        return None;
    };
    let mut offset = yaml_start;
    for l in src[yaml_start..].split_inclusive('\n') {
        if l.trim_end() == "---" {
            return Some(Frontmatter {
                yaml_start,
                yaml_end: offset,
                body_start: offset + l.len(),
            });
        }
        offset += l.len();
    }
    None
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    }
}
