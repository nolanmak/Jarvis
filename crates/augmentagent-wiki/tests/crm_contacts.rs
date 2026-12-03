//! #2798 — CRM contact model: reads, owner-only `romantic`, drifting
//! selection and the narrow write rules the MCP server and Discord share.

use augmentagent_wiki::crm_contacts::{
    self, append_interaction, append_note, drifting, load_contacts, resolve, search, set_ship_lead,
    set_tags_user, stats, Audience, CrmError, Resolved, SearchQuery, ShipLead,
};
use chrono::NaiveDate;

fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 28).unwrap()
}

const ALEX: &str = "---
kind: person
key: alex-example
created: 2026-01-02
updated: 2026-11-01
identities:
  email: [alex@example.com]
  phone: [\"+15550000001\"]
cadence: monthly
topics: [climbing, ai-agents]
tags: [friend, coworker]
tags_user: [friend, romantic]
tag_evidence:
  friend: [m1, m2]
  coworker: [m3]
tags_computed: 2026-11-27
strength:
  score: 82.5
  computed: 2026-11-20
  msgs_365d: 900
  days_since_last: 40
  channels: [imessage, whatsapp]
---

# Alex Example

## Identity

A made-up fixture person.
";

const BLAKE: &str = "---
kind: person
key: blake-sample
tags: [investor, romantic]
strength:
  score: 55
  computed: 2026-11-28
  days_since_last: 10
---

**Blake Sample**
";

const CASEY: &str = "---
kind: person
tags: [industry]
strength:
  score: 12
  computed: 2026-11-28
  days_since_last: 200
---

# Casey Placeholder
";

const DREW: &str = "---
kind: person
key: drew-fixture
tags: [entrepreneur]
tags_user: [entrepreneur, romantic]
roles: [founder]
topics: [logistics]
affiliations:
  - org: harbor-works
    role: COO
  - org: old-venture
    until: 2024-02-29
ship_lead: {offering: fleet-ops, fit: 0.2, why: \"stale\", computed: 2026-10-01, stage: contacted}
cadence: monthly
---

# Drew Fixture
";

const OLD: &str = "---
kind: person
status: deprecated
redirect: alex-example.md
---

Merged into alex-example.
";

fn wiki() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let people = d.path().join("people");
    std::fs::create_dir_all(&people).unwrap();
    std::fs::write(people.join("alex-example.md"), ALEX).unwrap();
    std::fs::write(people.join("blake-sample.md"), BLAKE).unwrap();
    std::fs::write(people.join("casey-placeholder.md"), CASEY).unwrap();
    std::fs::write(people.join("alex-old.md"), OLD).unwrap();
    d
}

fn people(d: &tempfile::TempDir) -> std::path::PathBuf {
    d.path().join("people")
}

#[test]
fn loads_contract_fields_and_skips_deprecated_pages() {
    let d = wiki();
    let all = load_contacts(&people(&d));
    assert_eq!(all.len(), 3, "deprecated redirect page is not a contact");
    let alex = all.iter().find(|c| c.slug == "alex-example").unwrap();
    assert_eq!(alex.name, "Alex Example");
    let s = alex.strength.as_ref().unwrap();
    assert_eq!(s.score, 82.5);
    assert_eq!(s.msgs_365d, Some(900));
    assert_eq!(s.channels, vec!["imessage", "whatsapp"]);
    assert_eq!(alex.cadence.as_deref(), Some("monthly"));
    assert_eq!(alex.identities["phone"], vec!["+15550000001"]);
    let blake = all.iter().find(|c| c.slug == "blake-sample").unwrap();
    assert_eq!(blake.name, "Blake Sample", "bold label line names the page");
}

#[test]
fn user_tags_win_and_romantic_is_owner_only() {
    let d = wiki();
    let all = load_contacts(&people(&d));
    let alex = all.iter().find(|c| c.slug == "alex-example").unwrap();
    assert_eq!(
        alex.visible_tags(Audience::Owner),
        vec!["friend", "romantic"]
    );
    assert_eq!(alex.visible_tags(Audience::Shared), vec!["friend"]);
    // Classifier tags never carry romantic, even to the owner (D4).
    let blake = all.iter().find(|c| c.slug == "blake-sample").unwrap();
    assert_eq!(blake.visible_tags(Audience::Owner), vec!["investor"]);
}

#[test]
fn shared_view_never_serializes_romantic() {
    let d = wiki();
    let all = load_contacts(&people(&d));
    let alex = all.iter().find(|c| c.slug == "alex-example").unwrap();
    let shared = serde_json::to_string(&alex.view(Audience::Shared, today())).unwrap();
    assert!(!shared.contains("romantic"), "{shared}");
    let owner = serde_json::to_string(&alex.view(Audience::Owner, today())).unwrap();
    assert!(owner.contains("romantic"));
}

#[test]
fn search_filters_by_text_tags_and_strength() {
    let d = wiki();
    let all = load_contacts(&people(&d));
    let q = SearchQuery {
        text: "alex".into(),
        ..Default::default()
    };
    let hits = search(&all, &q, Audience::Shared).unwrap();
    assert_eq!(hits.len(), 1);

    let q = SearchQuery {
        min_strength: Some(50.0),
        ..Default::default()
    };
    let hits: Vec<_> = search(&all, &q, Audience::Shared)
        .unwrap()
        .into_iter()
        .map(|c| c.slug.clone())
        .collect();
    assert_eq!(
        hits,
        vec!["alex-example", "blake-sample"],
        "strongest first"
    );

    let q = SearchQuery {
        tags: vec!["investor".into()],
        ..Default::default()
    };
    assert_eq!(search(&all, &q, Audience::Shared).unwrap().len(), 1);

    let q = SearchQuery {
        tags: vec!["romantic".into()],
        ..Default::default()
    };
    assert_eq!(
        search(&all, &q, Audience::Shared).unwrap_err(),
        CrmError::RomanticOwnerOnly
    );
    assert_eq!(search(&all, &q, Audience::Owner).unwrap().len(), 1);

    // Shared text search must not reveal romantic through a tag match.
    let q = SearchQuery {
        text: "romantic".into(),
        ..Default::default()
    };
    assert!(search(&all, &q, Audience::Shared).unwrap().is_empty());
}

#[test]
fn resolve_by_slug_name_or_fragment() {
    let d = wiki();
    let all = load_contacts(&people(&d));
    assert!(matches!(resolve(&all, "alex-example"), Resolved::One(c) if c.slug == "alex-example"));
    assert!(matches!(resolve(&all, "blake sample"), Resolved::One(c) if c.slug == "blake-sample"));
    assert!(matches!(resolve(&all, "Casey"), Resolved::One(_)));
    assert!(matches!(resolve(&all, "a"), Resolved::Many(v) if v.len() >= 2));
    assert!(matches!(resolve(&all, "nobody-here"), Resolved::None));
}

#[test]
fn drifting_ages_strength_snapshot_and_honors_cadence() {
    let d = wiki();
    let all = load_contacts(&people(&d));
    // Alex: 40 days at computed 2026-11-20, now 48 days; cadence monthly (30).
    let alex = all.iter().find(|c| c.slug == "alex-example").unwrap();
    assert_eq!(alex.days_since_last(today()), Some(48));
    let drift = drifting(&all, today(), None, crm_contacts::STRONG_STRENGTH);
    let slugs: Vec<_> = drift.iter().map(|d| d.contact.slug.as_str()).collect();
    assert_eq!(
        slugs,
        vec!["alex-example"],
        "Blake is recent, Casey is weak"
    );
    // An explicit window overrides cadence.
    assert!(drifting(&all, today(), Some(60), crm_contacts::STRONG_STRENGTH).is_empty());
    assert_eq!(drifting(&all, today(), Some(5), 0.0).len(), 3);
}

#[test]
fn logged_interaction_resets_drift() {
    let d = wiki();
    let path = people(&d).join("alex-example.md");
    let src = std::fs::read_to_string(&path).unwrap();
    let next = append_interaction(&src, "coffee", "2026-11-25").unwrap();
    std::fs::write(&path, next).unwrap();
    let all = load_contacts(&people(&d));
    let alex = all.iter().find(|c| c.slug == "alex-example").unwrap();
    assert_eq!(alex.days_since_last(today()), Some(3));
}

#[test]
fn stats_hide_romantic_counts_from_shared() {
    let d = wiki();
    let all = load_contacts(&people(&d));
    let shared = stats(&all, today(), Audience::Shared);
    assert_eq!(shared.total, 3);
    assert!(!shared.by_tag.contains_key("romantic"));
    assert!(!shared.render_table().contains("romantic"));
    let owner = stats(&all, today(), Audience::Owner);
    assert_eq!(owner.by_tag.get("romantic"), Some(&1));
}

#[test]
fn set_tags_user_rewrites_only_that_key() {
    let next = set_tags_user(
        CASEY,
        &["Friend".into(), "investor".into(), "friend".into()],
        Audience::Shared,
    )
    .unwrap();
    assert!(next.contains("tags_user: [friend, investor]\n"), "{next}");
    // Everything else is byte-identical.
    assert_eq!(next.replace("tags_user: [friend, investor]\n", ""), CASEY);

    let again = set_tags_user(&next, &["industry".into()], Audience::Shared).unwrap();
    assert!(again.contains("tags_user: [industry]\n"));
    assert_eq!(again.matches("tags_user").count(), 1);
}

#[test]
fn set_tags_user_replaces_block_form_lists() {
    let src = "---\nkind: person\ntags_user:\n  - friend\n  - coworker\nstrength:\n  score: 3\n---\n# X\n";
    let next = set_tags_user(src, &["entrepreneur".into()], Audience::Owner).unwrap();
    assert_eq!(
        next,
        "---\nkind: person\ntags_user: [entrepreneur]\nstrength:\n  score: 3\n---\n# X\n"
    );
}

#[test]
fn set_tags_user_rejects_unknown_and_shared_romantic() {
    assert_eq!(
        set_tags_user(CASEY, &["bestie".into()], Audience::Owner).unwrap_err(),
        CrmError::UnknownTag("bestie".into())
    );
    assert_eq!(
        set_tags_user(CASEY, &["romantic".into()], Audience::Shared).unwrap_err(),
        CrmError::RomanticOwnerOnly
    );
    assert!(set_tags_user(CASEY, &["romantic".into()], Audience::Owner).is_ok());
}

#[test]
fn family_and_tech_friend_are_settable_and_searchable() {
    // A person can be both `friend` and `tech-friend`.
    let next = set_tags_user(
        CASEY,
        &["friend".into(), "tech-friend".into(), "family".into()],
        Audience::Shared,
    )
    .unwrap();
    assert!(
        next.contains("tags_user: [friend, tech-friend, family]\n"),
        "{next}"
    );

    let d = wiki();
    std::fs::write(people(&d).join("casey-placeholder.md"), &next).unwrap();
    let all = load_contacts(&people(&d));
    for tag in ["family", "tech-friend"] {
        let q = SearchQuery {
            tags: vec![tag.into()],
            ..Default::default()
        };
        let hits: Vec<_> = search(&all, &q, Audience::Shared)
            .unwrap()
            .into_iter()
            .map(|c| c.slug.clone())
            .collect();
        assert_eq!(hits, vec!["casey-placeholder"], "{tag}");
    }
}

#[test]
fn unknown_tag_error_lists_new_tags_but_not_romantic() {
    let msg = CrmError::UnknownTag("cousin".into()).to_string();
    assert!(
        msg.contains("family") && msg.contains("tech-friend"),
        "{msg}"
    );
    assert!(msg.contains("ship-lead"), "{msg}");
    assert!(!msg.contains("romantic"), "{msg}");
    assert_eq!(
        crm_contacts::TAG_VOCABULARY,
        augmentagent_wiki::tags::VOCABULARY
    );
}

#[test]
fn shared_tag_edit_preserves_hidden_romantic() {
    // A shared surface cannot see romantic, so it must not silently drop it.
    let next = set_tags_user(ALEX, &["coworker".into()], Audience::Shared).unwrap();
    assert!(next.contains("tags_user: [coworker, romantic]\n"), "{next}");
}

#[test]
fn writes_never_touch_classifier_or_strength_fields() {
    let tagged = set_tags_user(ALEX, &["friend".into()], Audience::Owner).unwrap();
    let noted = append_note(&tagged, "2026-11-28", "Met at a meetup").unwrap();
    let logged = append_interaction(&noted, "call", "2026-11-28").unwrap();
    let fm = |s: &str| s.split("\n---\n").next().unwrap().to_string();
    for key in [
        "tags: [friend, coworker]",
        "tag_evidence:",
        "tags_computed: 2026-11-27",
        "score: 82.5",
        "cadence: monthly",
    ] {
        assert!(fm(&logged).contains(key), "lost {key}");
    }
    assert!(
        logged.contains("## Notes\n\n- 2026-11-28: Met at a meetup\n"),
        "{logged}"
    );
    assert!(
        logged.contains("## Interactions\n\n- 2026-11-28: call\n"),
        "{logged}"
    );
}

#[test]
fn notes_append_to_existing_section_and_are_single_line() {
    let a = append_note(CASEY, "2026-11-01", "first").unwrap();
    let b = append_note(&a, "2026-11-02", "second\n## Injected\n---").unwrap();
    assert_eq!(b.matches("## Notes").count(), 1);
    assert!(
        b.contains("- 2026-11-01: first\n- 2026-11-02: second ## Injected ---\n"),
        "{b}"
    );
    assert!(!b.contains("\n## Injected"));
    assert_eq!(
        append_note(CASEY, "2026-11-01", "   ").unwrap_err(),
        CrmError::EmptyNote
    );
}

#[test]
fn interaction_validates_kind_and_date() {
    assert!(matches!(
        append_interaction(CASEY, "call", "11/28/2026"),
        Err(CrmError::BadDate(_))
    ));
    assert!(matches!(
        append_interaction(CASEY, "call\n## x", "2026-11-28"),
        Err(CrmError::BadKind(_))
    ));
    assert!(append_interaction(CASEY, "Coffee", "2026-11-28")
        .unwrap()
        .contains("- 2026-11-28: coffee\n"));
}

#[test]
fn page_path_rejects_traversal_and_follows_redirects() {
    let d = wiki();
    let dir = people(&d);
    assert!(matches!(
        crm_contacts::page_path(&dir, "../secrets"),
        Err(CrmError::BadSlug(_))
    ));
    assert!(matches!(
        crm_contacts::page_path(&dir, "nobody"),
        Err(CrmError::NotFound(_))
    ));
    let p = crm_contacts::page_path(&dir, "alex-old").unwrap();
    assert!(p.ends_with("alex-example.md"));
}

#[test]
fn set_ship_lead_rewrites_only_the_lead_object_and_the_classifier_tag() {
    let drew = crm_contacts::parse_contact(std::path::Path::new("drew-fixture.md"), DREW).unwrap();
    assert_eq!(
        drew.orgs,
        vec!["harbor-works"],
        "an ended affiliation is not a current company signal"
    );
    assert!(!drew.crm_exclude);
    assert_eq!(
        drew.ship_lead,
        Some(ShipLead::new("fleet-ops", 0.2, "stale", "2026-10-01").unwrap()),
        "valid persisted lead objects are parsed"
    );

    let lead = ShipLead::new("fleet-ops", 0.8, "tags: entrepreneur", "2026-11-28").unwrap();
    let next = set_ship_lead(DREW, &lead, true);
    assert!(
        next.contains("ship_lead: {offering: fleet-ops, fit: 0.80, why: \"tags: entrepreneur\", computed: 2026-11-28, stage: \"contacted\"}\n"),
        "the owner's stage survives a rewrite: {next}"
    );
    assert!(next.contains("tags: [entrepreneur, ship-lead]\n"), "{next}");
    for owner_line in [
        "tags_user: [entrepreneur, romantic]\n",
        "roles: [founder]\n",
        "topics: [logistics]\n",
        "cadence: monthly\n",
        "  - org: harbor-works\n",
        "    until: 2024-02-29\n",
    ] {
        assert!(next.contains(owner_line), "lost {owner_line}: {next}");
    }
    assert!(next.ends_with("---\n\n# Drew Fixture\n"), "{next}");

    // A repeat run rewrites in place; dropping the tag flag never un-tags.
    let again = set_ship_lead(&next, &lead, false);
    assert_eq!(again.matches("ship_lead:").count(), 1);
    assert_eq!(again.matches("ship-lead").count(), 1, "{again}");

    // On a page that never earned the tag, a low fit does not add it.
    let low = ShipLead::new("fleet-ops", 0.3, "tags: industry", "2026-11-28").unwrap();
    let fresh = set_ship_lead(CASEY, &low, false);
    assert!(!fresh.contains("ship-lead"), "{fresh}");
    assert!(fresh.contains("tags: [industry]\n"), "{fresh}");
    assert!(
        fresh.contains("ship_lead: {offering: fleet-ops, fit: 0.30"),
        "{fresh}"
    );
}

#[test]
fn roles_are_a_separate_facet_parsed_filtered_and_serialized() {
    let src = "---\nkind: person\ntags: [friend, tech-friend]\nroles: [Engineer, founder, ninja, engineer]\n---\n# Riley Fixture\n";
    let c = crm_contacts::parse_contact(std::path::Path::new("riley-fixture.md"), src).unwrap();
    assert_eq!(
        c.roles,
        vec!["engineer", "founder"],
        "unknown dropped, deduped"
    );
    assert_eq!(
        c.visible_tags(Audience::Shared),
        vec!["friend", "tech-friend"]
    );

    let view = serde_json::to_value(c.view(Audience::Shared, today())).unwrap();
    assert_eq!(view["roles"], serde_json::json!(["engineer", "founder"]));
    let row = serde_json::to_value(c.summary(Audience::Shared, today())).unwrap();
    assert_eq!(row["roles"], serde_json::json!(["engineer", "founder"]));

    let d = wiki();
    let all = {
        let mut v = load_contacts(&people(&d));
        v.push(c);
        v
    };
    let by_role = |r: &str| -> Result<Vec<String>, CrmError> {
        let q = SearchQuery {
            role: Some(r.into()),
            ..Default::default()
        };
        Ok(search(&all, &q, Audience::Shared)?
            .into_iter()
            .map(|c| c.slug.clone())
            .collect())
    };
    assert_eq!(by_role("founder").unwrap(), vec!["riley-fixture"]);
    assert_eq!(by_role("Engineer").unwrap(), vec!["riley-fixture"]);
    assert!(by_role("designer").unwrap().is_empty());
    assert_eq!(
        by_role("ninja").unwrap_err(),
        CrmError::UnknownRole("ninja".into())
    );
    // A role is matched by free text too.
    let q = SearchQuery {
        text: "founder".into(),
        ..Default::default()
    };
    let hits = search(&all, &q, Audience::Shared).unwrap();
    assert_eq!(hits.len(), 1);
    // `roles` is not `tags`: a role does not satisfy a tag filter.
    let q = SearchQuery {
        tags: vec!["investor".into()],
        role: Some("investor".into()),
        ..Default::default()
    };
    assert!(search(&all, &q, Audience::Shared).unwrap().is_empty());
}
