//! Likely duplicate person pages (#3183), for `augmentagent person
//! duplicates`. Report only: merging stays an explicit owner action.
//!
//! - **strong**: two or more pages hold the same normalized identity.
//! - **suggestion**: pages whose names match modulo a nickname and surname
//!   ("Matt Elder" / "Matthew Elder") but share no identity. A name alone
//!   can be two different people, so these are for a human to check.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::identity::IdentityIndex;
use crate::resolve::name_key;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Evidence {
    Strong,
    Suggestion,
}

/// One set of pages that are probably the same person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DuplicateGroup {
    pub evidence: Evidence,
    /// Sorted page slugs.
    pub slugs: Vec<String>,
    /// Why: the shared identities (`phone:+14155550123`) or the shared name.
    pub reasons: Vec<String>,
}

/// Strong groups first, then suggestions; each sorted by slugs.
pub fn find_duplicates(index: &IdentityIndex) -> Vec<DuplicateGroup> {
    let mut strong = shared_identity_groups(index);
    let mut suggestions = shared_name_groups(index, &strong);
    strong.append(&mut suggestions);
    strong
}

/// Pages grouped by each identity key they share; one group per distinct
/// set of pages, carrying every key that set shares.
fn shared_identity_groups(index: &IdentityIndex) -> Vec<DuplicateGroup> {
    let mut by_key: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for page in index.pages() {
        for key in &page.keys {
            by_key.entry(key.to_string()).or_default().insert(page.slug.clone());
        }
    }
    let mut by_slugs: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
    for (key, slugs) in by_key.into_iter().filter(|(_, s)| s.len() > 1) {
        by_slugs.entry(slugs.into_iter().collect()).or_default().push(key);
    }
    by_slugs
        .into_iter()
        .map(|(slugs, reasons)| DuplicateGroup { evidence: Evidence::Strong, slugs, reasons })
        .collect()
}

/// Pages grouped by nickname-aware `(first, last)` name, minus any pair the
/// strong groups already cover.
fn shared_name_groups(index: &IdentityIndex, strong: &[DuplicateGroup]) -> Vec<DuplicateGroup> {
    let mut by_name: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
    for page in index.pages() {
        let Some(name) = page.name.as_deref() else { continue };
        if let Some(key) = name_key(name) {
            by_name.entry(key).or_default().push((page.slug.clone(), name.to_string()));
        }
    }
    let covered = |slugs: &[String]| {
        strong.iter().any(|g| slugs.iter().all(|s| g.slugs.contains(s)))
    };
    let mut groups: Vec<DuplicateGroup> = by_name
        .into_values()
        .filter(|pages| pages.len() > 1)
        .filter_map(|mut pages| {
            pages.sort();
            let slugs: Vec<String> = pages.iter().map(|(s, _)| s.clone()).collect();
            if covered(&slugs) {
                return None;
            }
            let names: BTreeSet<&str> = pages.iter().map(|(_, n)| n.as_str()).collect();
            let reason = format!("name: {}", names.into_iter().collect::<Vec<_>>().join(" ~ "));
            Some(DuplicateGroup { evidence: Evidence::Suggestion, slugs, reasons: vec![reason] })
        })
        .collect();
    groups.sort_by(|a, b| a.slugs.cmp(&b.slugs));
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::WikiLayout;
    use std::fs;
    use tempfile::TempDir;

    fn report(pages: &[(&str, &str, &str)]) -> Vec<DuplicateGroup> {
        let dir = TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        fs::create_dir_all(layout.people_dir()).unwrap();
        for (slug, name, identities) in pages {
            let page = format!("---\nkind: person\nidentities:\n{identities}\n---\n\n# {name}\n");
            fs::write(layout.people_dir().join(format!("{slug}.md")), page).unwrap();
        }
        find_duplicates(&IdentityIndex::build(&layout).unwrap())
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_same_phone_in_different_formats_is_one_strong_group() {
        let groups = report(&[
            ("14155550123", "14155550123", "  phone: ['14155550123']"),
            ("4155550123", "4155550123", "  phone: ['4155550123']"),
            ("pat-doe", "Pat Doe", "  phone: ['+1 415-555-0123']\n  email: [pat@example.com]"),
            ("pat_doe_at_contact", "Pat Doe", "  whatsapp: ['14155550123@s.whatsapp.net']"),
            ("someone-else", "Sam Roe", "  phone: ['+14155550999']"),
        ]);
        assert_eq!(
            groups,
            vec![DuplicateGroup {
                evidence: Evidence::Strong,
                slugs: strings(&["14155550123", "4155550123", "pat-doe", "pat_doe_at_contact"]),
                reasons: strings(&["phone:+14155550123"]),
            }],
            "the shared Pat Doe name is already covered by the strong group"
        );
    }

    #[test]
    fn a_nickname_with_no_shared_identity_is_only_a_suggestion() {
        let groups = report(&[
            ("matt-elder", "Matt Elder", "  email: [matt@example.org]"),
            ("matthew-elder", "Matthew Elder", "  email: [matthew@example.com]"),
            ("matt-jones", "Matt Jones", "  email: [mj@example.com]"),
        ]);
        assert_eq!(
            groups,
            vec![DuplicateGroup {
                evidence: Evidence::Suggestion,
                slugs: strings(&["matt-elder", "matthew-elder"]),
                reasons: strings(&["name: Matt Elder ~ Matthew Elder"]),
            }]
        );
    }

    #[test]
    fn strong_groups_come_before_suggestions_and_list_every_shared_key() {
        let groups = report(&[
            ("a", "Mike Bradley", "  email: [mb@example.com]\n  phone: ['4155550100']"),
            ("b", "Michael Bradley", "  email: [MB@example.com]\n  phone: ['+14155550100']"),
            ("c", "Dan Roe", "  email: [dan@example.com]"),
            ("d", "Daniel Roe", "  email: [daniel@example.com]"),
        ]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].evidence, Evidence::Strong);
        assert_eq!(groups[0].slugs, strings(&["a", "b"]));
        assert_eq!(groups[0].reasons, strings(&["email:mb@example.com", "phone:+14155550100"]));
        assert_eq!(groups[1].evidence, Evidence::Suggestion);
        assert_eq!(groups[1].slugs, strings(&["c", "d"]));
    }

    #[test]
    fn distinct_people_produce_no_report() {
        let groups = report(&[
            ("a", "Pat Doe", "  phone: ['+14155550101']"),
            ("b", "Sam Roe", "  phone: ['+14155550102']"),
            ("c", "Matt", "  email: [m1@example.com]"),
            ("d", "Matthew", "  email: [m2@example.com]"),
        ]);
        assert!(groups.is_empty(), "{groups:?}");
    }
}
