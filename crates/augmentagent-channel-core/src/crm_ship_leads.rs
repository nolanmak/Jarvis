//! Weekly Ship Systems fleet lead scoring (#2794, epic #2790).
//!
//! Score every contact the CRM already knows about against the fleet
//! offerings, write `ship_lead: {offering, fit, why, computed}` on the page
//! and add the classifier `ship-lead` tag at or above the threshold. The
//! contacts that became high-fit this run form the weekly approval card.
//!
//! Scoring is deterministic and reads only supported signals: the contact's
//! shared tags (never owner-only ones), `roles:`, `topics:` and the orgs they
//! have not left. No model call, and nothing is inferred from page or message
//! prose. Writes go through [`crm_contacts::update_page`], which re-reads and
//! replaces each page atomically, touching only the two keys owned here.
//!
//! Default-off twice over: the catalog is caller-supplied and empty until the
//! owner configures it, and [`LeadRunOpts::apply`] gates every write. Nothing
//! here can send anything — [`run`] returns the card for the owner to approve
//! in Discord, and no outreach happens until they do.

use std::path::Path;

use augmentagent_wiki::crm_contacts::{self, Audience, Contact, ShipLead, SHIP_LEAD_TAG};
use augmentagent_wiki::{roles, tags};
use serde::Serialize;
use tracing::{info, warn};

pub const ELIGIBLE_TAGS: [&str; 3] = ["entrepreneur", "industry", "investor"];

const TAG_WEIGHT: f64 = 0.5;
const ROLE_WEIGHT: f64 = 0.3;
const KEYWORD_WEIGHT: f64 = 0.2;

pub const DEFAULT_THRESHOLD: f64 = 0.6;

const MAX_LABEL_CHARS: usize = 80;

/// One fleet offering and the signals that map a contact to it. `label` is the
/// marketing wording; `tags`, `roles` and `keywords` are the only evidence
/// kinds scoring understands. `keywords` are matched against `topics:` and the
/// contact's current orgs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offering {
    pub id: String,
    pub label: String,
    pub tags: Vec<String>,
    pub roles: Vec<String>,
    pub keywords: Vec<String>,
}

impl Offering {
    pub fn new(id: &str, label: &str, tags: &[&str], roles: &[&str], keywords: &[&str]) -> Self {
        let owned = |v: &[&str]| v.iter().map(|s| s.trim().to_lowercase()).collect();
        Self {
            id: id.trim().to_lowercase(),
            label: label.trim().to_string(),
            tags: owned(tags),
            roles: owned(roles),
            keywords: owned(keywords),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    offerings: Vec<Offering>,
}

impl Catalog {
    /// The default: no offerings, so no contact is ever scored.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Validate a configured catalog. Rejects an empty catalog, ids that are
    /// not slugs, missing labels, signals outside the tag and role
    /// vocabularies (owner-only tags included), and an offering that nothing
    /// could ever match.
    pub fn new(offerings: Vec<Offering>) -> anyhow::Result<Self> {
        anyhow::ensure!(!offerings.is_empty(), "no fleet offerings configured");
        let mut seen = std::collections::BTreeSet::new();
        for o in &offerings {
            let id = o.id.as_str();
            let slug_shaped = !id.is_empty()
                && id.len() <= 64
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
            anyhow::ensure!(slug_shaped, "`{id}` is not an offering id");
            anyhow::ensure!(seen.insert(id), "offering `{id}` is listed twice");
            let labelled = !o.label.is_empty() && o.label.chars().count() <= MAX_LABEL_CHARS;
            anyhow::ensure!(labelled, "offering `{id}` needs a short label");
            let signals = o.tags.len() + o.roles.len() + o.keywords.len();
            anyhow::ensure!(signals > 0, "offering `{id}` lists no signals to match");
            for t in &o.tags {
                let scorable = tags::is_known_tag(t) && !tags::is_owner_only(t);
                anyhow::ensure!(scorable, "`{t}` is not a scorable contact tag");
            }
            for r in &o.roles {
                anyhow::ensure!(roles::is_known_role(r), "`{r}` is not a known role");
            }
            for keyword in &o.keywords {
                anyhow::ensure!(
                    !keyword.is_empty() && !keyword.chars().any(char::is_whitespace),
                    "`{keyword}` is not a keyword"
                );
            }
        }
        Ok(Self { offerings })
    }

    pub fn offerings(&self) -> &[Offering] {
        &self.offerings
    }

    pub fn is_empty(&self) -> bool {
        self.offerings.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LeadFit {
    pub offering: String,
    pub fit: f64,
    pub why: String,
}

/// Score `contact` against `offering`. `None` when the contact carries none of
/// the signals that make them a lead: an eligible tag, a role the offering
/// serves, or a topic/org keyword it names.
pub fn score(contact: &Contact, offering: &Offering) -> Option<LeadFit> {
    let visible = contact.visible_tags(Audience::Shared);
    let keywords: Vec<String> = contact
        .topics
        .iter()
        .chain(contact.orgs.iter())
        .map(|t| t.trim().to_lowercase())
        .collect();
    let hits = |want: &[String], have: &[String]| -> Vec<String> {
        want.iter()
            .filter(|w| have.iter().any(|h| h == *w))
            .cloned()
            .collect()
    };
    let classes = [
        (hits(&offering.tags, &visible), TAG_WEIGHT, "tags"),
        (hits(&offering.roles, &contact.roles), ROLE_WEIGHT, "roles"),
        (hits(&offering.keywords, &keywords), KEYWORD_WEIGHT, "signals"),
    ];
    let eligible = classes[0].0.iter().any(|t| ELIGIBLE_TAGS.contains(&t.as_str()))
        || !classes[1].0.is_empty()
        || !classes[2].0.is_empty();
    if !eligible {
        return None;
    }
    let mut fit = 0.0;
    let mut why = vec![offering.label.clone()];
    for (hit, weight, what) in &classes {
        if !hit.is_empty() {
            fit += weight;
            why.push(format!("{what} {}", hit.join("/")));
        }
    }
    Some(LeadFit {
        offering: offering.id.clone(),
        fit: (f64::min(fit, 1.0) * 100.0).round() / 100.0,
        // Catalog and vocabulary terms only: never page or message content.
        why: why.join("; "),
    })
}

/// The offering that fits best, ties broken by catalog order. Pages the owner
/// excluded from the CRM are never scored.
pub fn best_match(contact: &Contact, catalog: &Catalog) -> Option<LeadFit> {
    if contact.crm_exclude {
        return None;
    }
    catalog
        .offerings()
        .iter()
        .filter_map(|o| score(contact, o))
        .reduce(|best, next| if next.fit > best.fit { next } else { best })
}

/// Knobs for one weekly run. The defaults write nothing.
#[derive(Debug, Clone)]
pub struct LeadRunOpts {
    /// Write pages. Off = dry run (score and report, write nothing).
    pub apply: bool,
    /// Fit at or above which a contact is tagged and reaches the card.
    pub threshold: f64,
    /// Most leads written per run.
    pub limit: usize,
}

impl Default for LeadRunOpts {
    fn default() -> Self {
        Self {
            apply: false,
            threshold: DEFAULT_THRESHOLD,
            limit: 50,
        }
    }
}

/// One scored contact, as the report, the log and the card see it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LeadResult {
    pub slug: String,
    pub offering: String,
    pub fit: f64,
    pub why: String,
    /// At or above the run's threshold.
    pub high: bool,
    /// High fit on a page that did not already carry `ship-lead`.
    pub newly_high: bool,
}

/// The weekly approval card: the leads that became high-fit this run, best
/// first. [`run`] only builds and returns it — the owner approves in Discord,
/// and no outreach happens until they do.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ApprovalCard {
    pub week_of: String,
    pub leads: Vec<LeadResult>,
}

impl ApprovalCard {
    pub fn is_empty(&self) -> bool {
        self.leads.is_empty()
    }

    pub fn render(&self) -> String {
        let mut out = format!("**New ship leads** (week of {})\n", self.week_of);
        if self.leads.is_empty() {
            out.push_str("No new high-fit leads this week.\n");
            return out;
        }
        for l in &self.leads {
            out.push_str(&format!(
                "- {} — {} (fit {:.2}): {}\n",
                l.slug, l.offering, l.fit, l.why
            ));
        }
        out.push_str("Approve before any outreach; nothing has been sent.\n");
        out
    }
}

/// What the run did.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LeadRunReport {
    pub dry_run: bool,
    /// False when no catalog is configured; then nothing is scored.
    pub enabled: bool,
    pub candidates: usize,
    pub scored: usize,
    pub tagged: usize,
    pub failed: usize,
    pub leads: Vec<LeadResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card: Option<ApprovalCard>,
}

/// One full run: select, score, persist (when `opts.apply`), then build the
/// card from the contacts that became high-fit this run.
pub fn run(
    wiki_root: &Path,
    catalog: &Catalog,
    opts: &LeadRunOpts,
    today: &str,
) -> anyhow::Result<LeadRunReport> {
    let mut report = LeadRunReport {
        dry_run: !opts.apply,
        enabled: !catalog.is_empty(),
        ..Default::default()
    };
    if !report.enabled {
        return Ok(report);
    }
    if !opts.threshold.is_finite() || !(0.0..=1.0).contains(&opts.threshold) {
        anyhow::bail!("crm ship leads: threshold must be 0-1");
    }
    let people = wiki_root.join("people");
    for c in crm_contacts::load_contacts(&people) {
        let Some(fit) = best_match(&c, catalog) else {
            continue;
        };
        report.candidates += 1;
        if report.scored >= opts.limit {
            continue;
        }
        let high = fit.fit >= opts.threshold;
        let lead = match ShipLead::new(&fit.offering, fit.fit, &fit.why, today) {
            Ok(lead) => lead,
            Err(e) => {
                // The error names the offering and the score, never the page.
                warn!(slug = %c.slug, error = %e, "crm ship leads: lead rejected");
                report.failed += 1;
                continue;
            }
        };
        let already_tagged = c
            .tags
            .iter()
            .chain(c.tags_user.iter().flatten())
            .any(|t| t == SHIP_LEAD_TAG);
        if opts.apply {
            let written = crm_contacts::update_page(&people, &c.slug, |src| {
                Ok(crm_contacts::set_ship_lead(src, &lead, high))
            });
            if let Err(e) = written {
                warn!(slug = %c.slug, error = %e, "crm ship leads: page not written");
                report.failed += 1;
                continue;
            }
        }
        report.scored += 1;
        report.tagged += usize::from(high);
        info!(slug = %c.slug, offering = %fit.offering, fit = fit.fit, high, "crm ship leads: scored");
        report.leads.push(LeadResult {
            slug: c.slug,
            offering: fit.offering,
            fit: fit.fit,
            why: fit.why,
            high,
            newly_high: high && !already_tagged,
        });
    }
    let mut leads: Vec<LeadResult> = report
        .leads
        .iter()
        .filter(|l| l.newly_high)
        .cloned()
        .collect();
    leads.sort_by(|a, b| b.fit.total_cmp(&a.fit).then_with(|| a.slug.cmp(&b.slug)));
    report.card = Some(ApprovalCard {
        week_of: today.to_string(),
        leads,
    });
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_fleet_offerings_and_writes_new_high_fit_leads() {
        let dir = tempfile::tempdir().unwrap();
        let people = dir.path().join("people");
        std::fs::create_dir(&people).unwrap();
        for (slug, front) in [
            ("drew-fixture", "tags: [entrepreneur]\nroles: [founder]\ntopics: [logistics]\naffiliations: [{org: harbor-works}]\n"),
            ("kai-fixture", "tags: [investor]\n"),
            ("owner-fixture", "crm_exclude: true\ntags: [entrepreneur]\nroles: [founder]\n"),
        ] {
            std::fs::write(people.join(format!("{slug}.md")), format!("---\nkind: person\n{front}---\n# {slug}\n")).unwrap();
        }
        let catalog = Catalog::new(vec![
            Offering::new("fleet-ops", "Fleet ops crew", &["entrepreneur"], &["founder"], &["logistics", "harbor-works"]),
            Offering::new("fleet-research", "Fleet research crew", &["investor"], &[], &[]),
        ]).unwrap();
        let report = run(dir.path(), &catalog, &LeadRunOpts { apply: true, ..Default::default() }, "2026-11-28").unwrap();

        assert_eq!(report.leads.iter().map(|l| (l.slug.as_str(), l.fit)).collect::<Vec<_>>(), vec![("drew-fixture", 1.0), ("kai-fixture", 0.5)]);
        let drew = std::fs::read_to_string(people.join("drew-fixture.md")).unwrap();
        assert!(drew.contains("ship_lead: {offering: fleet-ops, fit: 1.00"));
        assert!(drew.contains("tags: [entrepreneur, ship-lead]"));
        assert!(!std::fs::read_to_string(people.join("owner-fixture.md")).unwrap().contains("ship_lead"));
        assert_eq!(report.card.unwrap().leads.len(), 1);
    }
}
