//! Person-page `roles:` facet (epic #2790): what a person does, independent
//! of the relationship tags in [`crate::tags`]. A person can be
//! `tags: [friend, tech-friend]` and `roles: [engineer, founder]`.
//!
//! Field contract on `people/<slug>.md` front matter (optional):
//!
//! ```yaml
//! roles: [engineer, founder]
//! ```
//!
//! Writers: the profile-fact harvester / ingest on an explicit signal, and
//! the owner (dashboard). Unknown values are dropped on read. Pure string
//! transforms: no IO.

/// The fixed role vocabulary. Anything else is dropped.
pub const ROLE_VOCABULARY: [&str; 13] = [
    "engineer",
    "founder",
    "designer",
    "product",
    "sales-gtm",
    "marketing",
    "operator",
    "researcher",
    "investor",
    "creator",
    "artist",
    "student",
    "other",
];

pub fn is_known_role(role: &str) -> bool {
    ROLE_VOCABULARY.contains(&role)
}

/// Known roles only, trimmed and lowercased, deduplicated, in input order.
pub fn known_roles<I, S>(roles: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = Vec::new();
    for r in roles {
        let r = r.as_ref().trim().to_lowercase();
        if is_known_role(&r) && !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabulary_is_the_contract() {
        assert_eq!(
            ROLE_VOCABULARY,
            [
                "engineer",
                "founder",
                "designer",
                "product",
                "sales-gtm",
                "marketing",
                "operator",
                "researcher",
                "investor",
                "creator",
                "artist",
                "student",
                "other"
            ]
        );
    }

    #[test]
    fn unknown_roles_are_dropped_and_duplicates_collapsed() {
        assert_eq!(
            known_roles(["Engineer", "ninja", "founder", "engineer", " sales-gtm "]),
            vec!["engineer", "founder", "sales-gtm"]
        );
        assert!(known_roles(["friend"]).is_empty(), "tags are not roles");
    }
}
