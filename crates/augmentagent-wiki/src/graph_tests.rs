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
    assert_eq!(
        ada.tags,
        ["friend"],
        "owner-only tags never leave the crate"
    );
    assert!(ada.as_of_ms.is_some());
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
