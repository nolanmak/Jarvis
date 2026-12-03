//! Local, bounded social-enrichment orchestration.
//!
//! The lookup backend is deliberately not wired to a browser yet.  Keeping the
//! policy here makes the eventual backend prove the same stop and write rules.

use anyhow::Result;
use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub page: String,
    pub x_handle: String,
}

/// Read only explicit Twitter/X identities from person-page frontmatter. Names
/// are deliberately not candidates, because abbreviated display names are not
/// a safe lookup key.
pub fn candidates_from_wiki(wiki: &std::path::Path) -> Result<Vec<Candidate>> {
    let people = wiki.join("people");
    let mut candidates = Vec::new();
    if !people.is_dir() { return Ok(candidates); }
    for entry in std::fs::read_dir(people)? {
        let entry = entry?;
        if entry.path().extension().and_then(|x| x.to_str()) != Some("md") { continue; }
        let page = entry.path().display().to_string();
        let source = std::fs::read_to_string(entry.path())?;
        for line in source.lines() {
            let trimmed = line.trim();
            if let Some(handle) = trimmed.strip_prefix("twitter:") {
                candidates.push(Candidate::new(page.clone(), handle.trim().trim_matches('\"')));
            }
        }
    }
    Ok(candidates)
}

impl Candidate {
    pub fn new(page: impl Into<String>, x_handle: impl Into<String>) -> Self {
        Self { page: page.into(), x_handle: x_handle.into() }
    }

    pub fn eligible(&self) -> bool {
        let handle = self.x_handle.trim().trim_start_matches('@');
        !handle.is_empty()
            && handle.len() <= 15
            && handle.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    /// Facts returned verbatim by the matched profile, never inferred.
    pub headline: Option<String>,
    pub company: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupOutcome {
    Profile(Profile),
    Limit,
    Captcha,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrichment {
    pub page: String,
    pub headline: Option<String>,
    pub company: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub dry_run: bool,
    pub eligible: usize,
    pub looked_up: usize,
    pub changed: usize,
    pub skipped: usize,
    pub paused: Option<String>,
}

/// Run sync before any candidate is considered.  Disabled live enrichment is a
/// report-only dry run; it intentionally calls neither lookup nor writer.
pub fn run<S, L, W>(
    candidates: &[Candidate],
    cap: usize,
    live: bool,
    sync: S,
    mut lookup: L,
    mut write: W,
) -> Result<Report>
where
    S: FnOnce() -> Result<()>,
    L: FnMut(&str) -> Result<LookupOutcome>,
    W: FnMut(Enrichment) -> Result<()>,
{
    sync()?;
    let eligible = randomized_eligible(candidates, SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64);
    let mut report = Report { dry_run: !live, eligible: eligible.len(), skipped: candidates.len() - eligible.len(), ..Report::default() };
    if !live {
        return Ok(report);
    }

    // Bound the randomized eligible order; malformed handles are never queried.
    for candidate in eligible.into_iter().take(cap.min(200)) {
        report.looked_up += 1;
        match lookup(candidate.x_handle.trim().trim_start_matches('@')) {
            Ok(LookupOutcome::Profile(profile)) => {
                let headline = nonempty(profile.headline);
                let company = nonempty(profile.company);
                if headline.is_some() || company.is_some() {
                    write(Enrichment { page: candidate.page.clone(), headline, company })?;
                    report.changed += 1;
                } else {
                    report.skipped += 1;
                }
            }
            Ok(LookupOutcome::Limit) => { report.paused = Some("limit".into()); break; }
            Ok(LookupOutcome::Captcha) => { report.paused = Some("captcha".into()); break; }
            Err(_) => { report.paused = Some("error".into()); break; }
        }
    }
    Ok(report)
}

fn randomized_eligible<'a>(candidates: &'a [Candidate], seed: u64) -> Vec<&'a Candidate> {
    let mut eligible: Vec<_> = candidates.iter().filter(|candidate| candidate.eligible()).collect();
    eligible.sort_by_key(|candidate| shuffle_key(&candidate.x_handle, seed));
    eligible
}

fn shuffle_key(handle: &str, seed: u64) -> u64 {
    handle.bytes().fold(seed ^ 0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_live_enrichment_looks_up_and_writes_nothing() {
        let mut lookups = 0;
        let mut writes = 0;
        let candidates = vec![Candidate::new("person.md", "example_handle")];
        let report = run(&candidates, 200, false, || Ok(()), |_| {
            lookups += 1; Ok(LookupOutcome::Profile(Profile::default()))
        }, |_| { writes += 1; Ok(()) }).unwrap();
        assert!(report.dry_run);
        assert_eq!(lookups, 0);
        assert_eq!(writes, 0);
    }

    #[test]
    fn sync_precedes_handle_only_lookup_and_cap() {
        let events = std::cell::RefCell::new(Vec::new());
        let candidates = vec![Candidate::new("a", "@valid_handle"), Candidate::new("b", "bad handle")];
        let report = run(&candidates, 1, true, || { events.borrow_mut().push("sync".to_string()); Ok(()) }, |handle| {
            events.borrow_mut().push(handle.to_string()); Ok(LookupOutcome::Profile(Profile::default()))
        }, |_| Ok(())).unwrap();
        assert_eq!(*events.borrow(), ["sync", "valid_handle"]);
        assert_eq!(report.looked_up, 1);
    }

    #[test]
    fn randomized_eligible_candidates_obey_the_cap() {
        let candidates = vec![Candidate::new("a", "alpha"), Candidate::new("b", "bravo"), Candidate::new("c", "charlie")];
        let mut calls = 0;
        let report = run(&candidates, 2, true, || Ok(()), |_| {
            calls += 1; Ok(LookupOutcome::Profile(Profile::default()))
        }, |_| Ok(())).unwrap();
        assert_eq!(report.eligible, 3);
        assert_eq!(calls, 2);
        assert_eq!(randomized_eligible(&candidates, 1).len(), 3);
    }

    #[test]
    fn pauses_on_limit_captcha_and_error() {
        for outcome in [Ok(LookupOutcome::Limit), Ok(LookupOutcome::Captcha), Err(anyhow::anyhow!("offline"))] {
            let mut calls = 0;
            let result = run(&[Candidate::new("a", "one"), Candidate::new("b", "two")], 200, true, || Ok(()), |_| {
                calls += 1;
                match &outcome { Ok(value) => Ok(value.clone()), Err(_) => Err(anyhow::anyhow!("offline")) }
            }, |_| Ok(())).unwrap();
            assert_eq!(calls, 1);
            assert!(result.paused.is_some());
        }
    }

    #[test]
    fn writes_only_explicit_profile_facts() {
        let mut writes = Vec::new();
        run(&[Candidate::new("person", "handle")], 200, true, || Ok(()), |_| Ok(LookupOutcome::Profile(Profile {
            headline: Some("Engineer".into()), company: Some("Example Org".into()),
        })), |change| { writes.push(change); Ok(()) }).unwrap();
        assert_eq!(writes[0].headline.as_deref(), Some("Engineer"));
        assert_eq!(writes[0].company.as_deref(), Some("Example Org"));
    }
}
