//! #3093 exit tests for the wiki graph builder.
use std::path::Path;

use crate::graph::{build_graph_at, EdgeKind, Freshness, NodeKind, WikiGraph};

const DAY_MS: i64 = 86_400_000;
// 2026-12-01T00:00:00Z.
const NOW_MS: i64 = 1_796_083_200_000;
const SENTINEL: &str = "SENTINEL-BODY-7f3a";

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ada = format!("---\nkind: person\nsources: [msg-shared1]\naffiliations:\n  - org: analytical\n    role: PM\ntags: [friend, romantic]\n---\n\n# Ada Lovelace\n\n{SENTINEL} works with [Bob](bob.md), see [me](./ada.md#top) and [thread](../threads/gone.md).\n\n```\n[fenced](fenced.md)\n```\n\nInline `[code](inline.md)` and [web](https://example.com/x.md).\n");
    let private = format!("# Private\n{SENTINEL} [x](ada.md) [y](leak.md)\n");
    for (rel, content) in [
        ("people/ada.md", ada.as_str()),
        (
            "people/bob.md",
            "---\nkind: person\n---\n\n## Timeline\n- met (m: msg-shared1)\n",
        ),
        (
            "orgs/analytical.md",
            "---\nsources: [msg-old001]\n---\n\n# Analytical Engines\n",
        ),
        ("people/index.md", "- [ada.md](ada.md)\n"),
        ("private.md", private.as_str()),
    ] {
        std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
        std::fs::write(root.join(rel), content).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("private.md"), root.join("people/sneaky.md")).unwrap();
    dir
}

fn build(root: &Path) -> WikiGraph {
    build_graph_at(
        root,
        &|id: &str| match id {
            "msg-shared1" => Some(NOW_MS - 3 * DAY_MS),
            "msg-old001" => Some(NOW_MS - 400 * DAY_MS),
            _ => None,
        },
        NOW_MS,
    )
    .unwrap()
}

#[test]
fn builds_typed_edges_and_ghosts() {
    let dir = fixture();
    let graph = build(dir.path());

    let ids: Vec<_> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
    // Symlinks, indexes, code spans and external links make no nodes.
    let expected = [
        "orgs/analytical.md",
        "people/ada.md",
        "people/bob.md",
        "threads/gone.md",
    ];
    assert_eq!(ids, expected);
    assert_eq!(graph.groups, ["people", "orgs", "threads"]);
    assert_eq!(graph.generated_at_ms, NOW_MS);

    let ada = graph.node("people/ada.md").unwrap();
    assert_eq!(
        (ada.title.as_str(), ada.group.as_str()),
        ("Ada Lovelace", "people")
    );
    assert_eq!(
        (ada.kind, ada.freshness, ada.degree),
        (NodeKind::Page, Freshness::Fresh, 4)
    );
    assert_eq!(ada.tags, ["friend"]); // owner-only `romantic` is dropped
    assert_eq!(ada.as_of_ms, Some(NOW_MS - 3 * DAY_MS));
    assert_eq!(
        graph.node("people/bob.md").unwrap().title,
        "bob",
        "slug fallback"
    );
    let org = graph.node("orgs/analytical.md").unwrap();
    assert_eq!(org.freshness, Freshness::Stale);

    let ghost = graph.node("threads/gone.md").unwrap();
    assert_eq!(
        (ghost.kind, ghost.group.as_str()),
        (NodeKind::Ghost, "threads")
    );
    assert_eq!(
        (ghost.freshness, ghost.as_of_ms),
        (Freshness::Unknown, None)
    );

    // Self-link dropped; undirected edges ordered with source < target.
    let edges: Vec<_> = (graph.edges.iter())
        .map(|e| (e.source.as_str(), e.target.as_str(), e.kind, e.weight))
        .collect();
    let (ada, bob) = ("people/ada.md", "people/bob.md");
    let expected = [
        ("orgs/analytical.md", ada, EdgeKind::Org, 1),
        (ada, bob, EdgeKind::Link, 1),
        (ada, bob, EdgeKind::Cosource, 1),
        (ada, "threads/gone.md", EdgeKind::Link, 1),
    ];
    assert_eq!(edges, expected);

    let near: Vec<_> = (graph.neighbors(bob).into_iter())
        .map(|(node, edge)| (node.id.as_str(), edge.kind))
        .collect();
    assert_eq!(near, [(ada, EdgeKind::Link), (ada, EdgeKind::Cosource)]);
}

#[test]
fn never_emits_bodies() {
    let dir = fixture();
    let json = serde_json::to_string(&build(dir.path())).unwrap();
    assert!(!json.contains(SENTINEL), "page body leaked: {json}");
    assert!(!json.contains("romantic"), "owner-only tag leaked: {json}");
    assert!(!json.contains("leak.md"), "followed a symlink: {json}");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    for key in ["nodes", "edges", "groups", "generated_at_ms"] {
        assert!(value.get(key).is_some(), "missing {key}");
    }
    assert_eq!(value["nodes"][3]["kind"], "ghost");
    assert_eq!(value["edges"][2]["kind"], "cosource");
}

// #3098 — memory nodes.
use crate::graph::{MemoryInput, MemorySubtype};

fn memory(id: &str, label: &str, subtype: MemorySubtype, evidence: &[&str]) -> MemoryInput {
    MemoryInput {
        id: id.into(),
        label: label.into(),
        subtype,
        as_of_ms: Some(NOW_MS - DAY_MS),
        evidence: evidence.iter().map(|e| e.to_string()).collect(),
    }
}

fn with_call_note(root: &Path) -> &'static str {
    let rel = "phone/calls/2026-11-30-abc12345.md";
    std::fs::create_dir_all(root.join("phone/calls")).unwrap();
    let note = format!("---\ntype: phone-call\ncall_id: abc12345\ndate: 2026-11-30\n---\n\n# Phone call 2026-11-30\n\nTalked about ada lovelace's launch. {SENTINEL}\n");
    std::fs::write(root.join(rel), note).unwrap();
    rel
}

#[test]
fn memory_nodes_link_by_evidence() {
    let dir = fixture();
    let mut graph = build(dir.path());
    let call = with_call_note(dir.path());
    let call_evidence = graph.note_evidence(dir.path(), call);
    assert_eq!(call_evidence, ["people/ada.md"], "people mentioned by full name");

    graph.add_memory(vec![
        memory("memory/fact/favorite_color", "favorite_color", MemorySubtype::Fact, &[call]),
        MemoryInput { evidence: call_evidence, ..memory(call, "Phone call 2026-11-30", MemorySubtype::Call, &[]) },
        memory(
            "memory/finding/f00d",
            "launch-date",
            MemorySubtype::Finding,
            &["wiki:people/bob.md (v3), m: msg-shared1; threads/gone.md, ../escape.md, nope.md"],
        ),
        memory("people/ada.md", "collides", MemorySubtype::Fact, &[]),
    ]);

    let finding = graph.node("memory/finding/f00d").unwrap();
    assert_eq!(
        (finding.kind, finding.subtype, finding.group.as_str(), finding.title.as_str()),
        (NodeKind::Memory, Some(MemorySubtype::Finding), "memory", "launch-date")
    );
    assert_eq!(finding.freshness, Freshness::Fresh);
    assert_eq!(graph.node("people/ada.md").unwrap().kind, NodeKind::Page, "pages win id collisions");
    assert_eq!(graph.groups, ["people", "orgs", "threads", "memory"]);

    let near = |id: &str| -> Vec<(String, EdgeKind)> {
        (graph.neighbors(id).into_iter())
            .map(|(node, edge)| (node.id.clone(), edge.kind))
            .collect()
    };
    let (ada, bob) = ("people/ada.md".to_string(), "people/bob.md".to_string());
    // Explicit page paths link (ghost targets too, nothing new is made); a
    // cited message id reuses cosource with every page citing it.
    assert_eq!(
        near("memory/finding/f00d"),
        [
            (ada.clone(), EdgeKind::Cosource),
            (bob.clone(), EdgeKind::Link),
            (bob.clone(), EdgeKind::Cosource),
            ("threads/gone.md".into(), EdgeKind::Link),
        ]
    );
    assert_eq!(near("memory/fact/favorite_color"), [(call.to_string(), EdgeKind::Link)]);
    assert_eq!(
        near(call),
        [("memory/fact/favorite_color".into(), EdgeKind::Link), (ada.clone(), EdgeKind::Link)]
    );
    assert!(graph.node("nope.md").is_none() && graph.node("escape.md").is_none());
    let ada_node = graph.node("people/ada.md").unwrap();
    assert_eq!(ada_node.degree, 4 + 2, "degree recounted with memory edges");
}

#[test]
fn memory_cosource_respects_the_mass_mail_cap() {
    let dir = fixture();
    let mut graph = build(dir.path());
    let crowd: Vec<_> = (0..crate::graph::COSOURCE_MAX_PAGES)
        .map(|i| memory(&format!("memory/finding/{i:03}"), "x", MemorySubtype::Finding, &["msg-shared1"]))
        .collect();
    graph.add_memory(crowd);
    assert!(
        graph.edges.iter().all(|e| e.kind != EdgeKind::Cosource || !e.source.starts_with("memory/")),
        "an id cited past the cap adds no memory cosource edges"
    );
}

#[test]
fn memory_nodes_have_no_values() {
    let dir = fixture();
    let mut graph = build(dir.path());
    let call = with_call_note(dir.path());
    let evidence = graph.note_evidence(dir.path(), call);
    graph.add_memory(vec![
        MemoryInput { evidence, ..memory(call, "Phone call 2026-11-30", MemorySubtype::Call, &[]) },
        memory("memory/fact/first_name", "first_name", MemorySubtype::Fact, &[call]),
    ]);
    let json = serde_json::to_string(&graph).unwrap();
    assert!(!json.contains(SENTINEL), "call summary leaked: {json}");
    assert!(!json.contains("msg-shared1"), "message ids are edges, not payload: {json}");
    assert!(!json.contains("\"cites\""), "{json}");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let node = |id: &str| (value["nodes"].as_array().unwrap().iter()).find(|n| n["id"] == id).unwrap();
    let fact = node("memory/fact/first_name");
    assert_eq!((fact["kind"].as_str(), fact["subtype"].as_str()), (Some("memory"), Some("fact")));
    let page = node("people/ada.md");
    assert!(page.get("subtype").is_none(), "pages carry no subtype: {page}");
    // A note path that escapes the root or is a symlink yields nothing.
    assert!(graph.note_evidence(dir.path(), "../outside.md").is_empty());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.path().join("private.md"), dir.path().join("phone/calls/link.md")).unwrap();
        assert!(graph.note_evidence(dir.path(), "phone/calls/link.md").is_empty());
    }
}
