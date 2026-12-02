//! Resolve before create (#3183): find the person page a set of identities
//! already belongs to, and the one function every page writer calls before
//! it creates `people/<slug>.md`.
//!
//! Matching is on normalized identities only ([`crate::normalize`]). A name
//! is never enough to pick a page: two people can share one, and a wrong
//! merge is harder to undo than a duplicate. Names only break a tie between
//! pages that already share an identity, and they feed the duplicate report
//! as suggestions.

use std::path::PathBuf;

use crate::identity::{IdentityIndex, PersonPage};
use crate::layout::WikiLayout;
use crate::normalize::normalize_identity;
use crate::PersonPatch;

/// Short forms and the full first name they stand for.
const NICKNAMES: &[(&str, &str)] = &[
    ("matt", "matthew"),
    ("mike", "michael"),
    ("chris", "christopher"),
    ("dave", "david"),
    ("dan", "daniel"),
    ("nick", "nicholas"),
    ("tom", "thomas"),
    ("alex", "alexander"),
    ("josh", "joshua"),
    ("will", "william"),
    ("bill", "william"),
    ("jim", "james"),
    ("joe", "joseph"),
    ("tony", "anthony"),
    ("steve", "steven"),
    ("rob", "robert"),
    ("andy", "andrew"),
    ("jake", "jacob"),
    ("zack", "zachary"),
];

/// `(first, last)` of a display name, lowercased, with the first name
/// mapped through [`NICKNAMES`]. `None` for a single-word name: "Matt" alone
/// is no evidence of who someone is.
pub fn name_key(name: &str) -> Option<(String, String)> {
    let words: Vec<String> = name
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let (first, last) = (words.first()?, words.last()?);
    if words.len() < 2 {
        return None;
    }
    let first = NICKNAMES
        .iter()
        .find(|(short, _)| short == first)
        .map_or(first.as_str(), |(_, full)| full);
    Some((first.to_string(), last.clone()))
}

/// True when two display names name the same person modulo a nickname:
/// "Matt Elder" and "Matthew Elder", not "Matt Elder" and "Matt Jones".
pub fn same_name(a: &str, b: &str) -> bool {
    matches!((name_key(a), name_key(b)), (Some(x), Some(y)) if x == y)
}

impl IdentityIndex {
    /// The page `identities` (`platform -> id` pairs) already belong to.
    ///
    /// Any shared normalized identity is a match. When identities point at
    /// more than one page, the page whose name matches `name` (nicknames
    /// allowed) wins, else the page matched by the earliest identity. With
    /// no shared identity the answer is `None`, whatever the name says.
    pub fn resolve_person(
        &self,
        identities: &[(String, String)],
        name: Option<&str>,
    ) -> Option<&PersonPage> {
        let keys: Vec<_> = identities
            .iter()
            .filter_map(|(kind, id)| normalize_identity(kind, id))
            .collect();
        let mut hits: Vec<&PersonPage> = Vec::new();
        for key in &keys {
            for page in self.pages().iter().filter(|p| p.keys.contains(key)) {
                if !hits.iter().any(|h| h.slug == page.slug) {
                    hits.push(page);
                }
            }
        }
        let named = |p: &&PersonPage| match (name, p.name.as_deref()) {
            (Some(a), Some(b)) => same_name(a, b),
            _ => false,
        };
        hits.iter().copied().find(|p| named(p)).or(hits.first().copied())
    }
}

/// Where a writer puts a person's facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonTarget {
    pub slug: String,
    pub path: PathBuf,
}

/// The single creation point for person pages (#3183). Returns the existing
/// page `patch`'s identities resolve to, else `people/<new_slug>.md`. The
/// caller then merges `patch` there (fill-blanks), so a new identity lands
/// on the existing page instead of on a duplicate.
///
/// Either way the patch's identities are recorded in `index`, so a later
/// record in the same run (two contact cards for one number) resolves to
/// this page too, even in a dry run that never writes it.
pub fn get_or_create_person(
    layout: &WikiLayout,
    index: &mut IdentityIndex,
    patch: &PersonPatch,
    new_slug: &str,
) -> PersonTarget {
    let name = patch.display_name.as_deref();
    let target = match index.resolve_person(&patch.identities, name) {
        Some(page) => PersonTarget { slug: page.slug.clone(), path: page.path.clone() },
        None => PersonTarget {
            slug: new_slug.to_string(),
            path: layout.people_dir().join(format!("{new_slug}.md")),
        },
    };
    index.attach(&target.slug, &target.path, &patch.identities, name);
    target
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge_person_page;
    use std::fs;
    use tempfile::TempDir;

    fn wiki(pages: &[(&str, &str)]) -> (TempDir, WikiLayout) {
        let dir = TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        fs::create_dir_all(layout.people_dir()).unwrap();
        for (slug, page) in pages {
            fs::write(layout.people_dir().join(format!("{slug}.md")), page).unwrap();
        }
        (dir, layout)
    }

    fn ids(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn resolve(layout: &WikiLayout, pairs: &[(&str, &str)], name: Option<&str>) -> Option<String> {
        let index = IdentityIndex::build(layout).unwrap();
        index.resolve_person(&ids(pairs), name).map(|p| p.slug.clone())
    }

    const MATTHEW: &str = "---\nkind: person\nname: Matthew Elder\nidentities:\n  email: [matthew@example.com]\n  phone: ['+14155550123']\n---\n\n# Matthew Elder\n";

    #[test]
    fn every_phone_format_resolves_to_the_one_page() {
        let (_d, layout) = wiki(&[("matthew-elder", MATTHEW)]);
        for raw in ["14155550123", "4155550123", "+1 415-555-0123", "(415) 555-0123"] {
            assert_eq!(
                resolve(&layout, &[("phone", raw)], None).as_deref(),
                Some("matthew-elder"),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_legacy_unformatted_phone_on_the_page_still_matches() {
        let page = "---\nkind: person\nidentities:\n  phone: ['14155550123']\n---\n# Pat Doe\n";
        let (_d, layout) = wiki(&[("14155550123", page)]);
        assert_eq!(
            resolve(&layout, &[("phone", "+14155550123")], None).as_deref(),
            Some("14155550123")
        );
    }

    #[test]
    fn whatsapp_number_jid_resolves_to_the_phone_page() {
        let (_d, layout) = wiki(&[("matthew-elder", MATTHEW)]);
        assert_eq!(
            resolve(&layout, &[("whatsapp", "14155550123@s.whatsapp.net")], None).as_deref(),
            Some("matthew-elder")
        );
        assert_eq!(
            resolve(&layout, &[("imessage", "+14155550123")], None).as_deref(),
            Some("matthew-elder")
        );
    }

    #[test]
    fn a_whatsapp_lid_matches_only_the_same_lid() {
        let page = "---\nkind: person\nidentities:\n  whatsapp: ['123456789012345@lid']\n---\n# Pat Doe\n";
        let (_d, layout) = wiki(&[("pat-doe", page)]);
        assert_eq!(resolve(&layout, &[("whatsapp", "123456789012345@LID")], None).as_deref(), Some("pat-doe"));
        assert_eq!(resolve(&layout, &[("whatsapp", "999999999999999@lid")], None), None);
    }

    #[test]
    fn a_nickname_with_a_shared_email_resolves() {
        let (_d, layout) = wiki(&[("matthew-elder", MATTHEW)]);
        assert_eq!(
            resolve(&layout, &[("email", "Matthew@Example.com")], Some("Matt Elder")).as_deref(),
            Some("matthew-elder")
        );
    }

    #[test]
    fn a_name_alone_never_resolves() {
        let (_d, layout) = wiki(&[("matthew-elder", MATTHEW)]);
        assert_eq!(resolve(&layout, &[("email", "matt@example.org")], Some("Matt Elder")), None);
        assert_eq!(resolve(&layout, &[], Some("Matthew Elder")), None);
    }

    #[test]
    fn when_identities_hit_two_pages_the_matching_name_wins() {
        let other = "---\nkind: person\nidentities:\n  email: [shared@example.com]\n---\n# Sam Jones\n";
        let mine = "---\nkind: person\nidentities:\n  phone: ['+14155550199']\n---\n# Michael Bradley\n";
        let (_d, layout) = wiki(&[("sam-jones", other), ("michael-bradley", mine)]);
        let pairs = [("email", "shared@example.com"), ("phone", "+14155550199")];
        assert_eq!(resolve(&layout, &pairs, Some("Mike Bradley")).as_deref(), Some("michael-bradley"));
        assert_eq!(resolve(&layout, &pairs, None).as_deref(), Some("sam-jones"), "earliest identity");
    }

    #[test]
    fn name_keys_map_nicknames_and_need_two_words() {
        assert!(same_name("Matt Elder", "Matthew Elder"));
        assert!(same_name("mike  bradley", "Michael Bradley"));
        assert!(same_name("Bill Gates", "Will Gates"), "both are William");
        assert!(same_name("Matthew J. Elder", "Matt Elder"));
        assert!(!same_name("Matt Elder", "Matt Jones"));
        assert!(!same_name("Matt", "Matthew"));
        assert_eq!(name_key("Zack Doe"), Some(("zachary".into(), "doe".into())));
    }

    #[test]
    fn get_or_create_attaches_to_the_existing_page() {
        let (_d, layout) = wiki(&[("matthew-elder", MATTHEW)]);
        let mut index = IdentityIndex::build(&layout).unwrap();
        let patch = PersonPatch::new()
            .with_display_name("Matt Elder")
            .identity("phone", "415.555.0123")
            .identity("email", "matt@example.org");
        let target = get_or_create_person(&layout, &mut index, &patch, "matt_elder_at_contact");
        assert_eq!(target.slug, "matthew-elder");
        let merged = merge_person_page(fs::read_to_string(&target.path).ok().as_deref(), &patch);
        assert!(!merged.created);
        assert!(merged.content.contains("matt@example.org"), "{}", merged.content);
    }

    #[test]
    fn get_or_create_uses_the_new_slug_and_remembers_it_for_the_run() {
        let (_d, layout) = wiki(&[]);
        let mut index = IdentityIndex::build(&layout).unwrap();
        let first = PersonPatch::new().with_display_name("Pat Doe").identity("phone", "4155550111");
        let target = get_or_create_person(&layout, &mut index, &first, "pat_doe_at_contact");
        assert_eq!(target.slug, "pat_doe_at_contact");
        assert_eq!(target.path, layout.people_dir().join("pat_doe_at_contact.md"));

        // Nothing written yet (dry run): a second card for the same number
        // must still land on the first page.
        let second = PersonPatch::new().with_display_name("P. Doe").identity("phone", "+1 415 555 0111");
        let again = get_or_create_person(&layout, &mut index, &second, "p_doe_at_contact");
        assert_eq!(again.slug, "pat_doe_at_contact");
    }
}
