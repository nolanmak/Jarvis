//! Knowledge-gap report (#3099), printed by `augmentagent wiki gaps`.
//!
//! Computed from the [`WikiGraph`] alone, so it carries ids and counts only,
//! never page bodies. A ranked to-do list for lint, autoship and CRM
//! enrichment: missing pages people keep linking to, pages nothing connects
//! to, people with no org, stale hubs and small islands.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::graph::{EdgeKind, Freshness, NodeKind, WikiGraph};

/// A stale page with at least this many edges is a hub worth refreshing.
pub const HUB_MIN_DEGREE: usize = 5;
/// Components of 2..=this many pages, apart from the largest, are islands.
pub const SMALL_CLUSTER_MAX: usize = 3;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GhostGap {
    pub id: String,
    /// Distinct pages linking to the missing page.
    pub inbound: usize,
    pub linked_from: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StaleHub {
    pub id: String,
    pub degree: usize,
    pub as_of_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GapsReport {
    /// Most inbound links first.
    pub ghosts: Vec<GhostGap>,
    /// Pages with no edge at all.
    pub orphans: Vec<String>,
    /// People pages with no `org` edge.
    pub people_without_org: Vec<String>,
    /// Highest degree first.
    pub stale_hubs: Vec<StaleHub>,
    /// Small connected components cut off from the main graph, largest first.
    pub isolated_clusters: Vec<Vec<String>>,
}

pub fn gaps(graph: &WikiGraph) -> GapsReport {
    let is_page = |id: &str| graph.node(id).is_some_and(|n| n.kind == NodeKind::Page);
    let pages = || graph.nodes.iter().filter(|n| n.kind == NodeKind::Page);

    let mut ghosts: Vec<GhostGap> = (graph.nodes.iter())
        .filter(|n| n.kind == NodeKind::Ghost)
        .map(|n| {
            let from: BTreeSet<String> = (graph.neighbors(&n.id).into_iter())
                .filter(|(other, _)| other.kind == NodeKind::Page)
                .map(|(other, _)| other.id.clone())
                .collect();
            GhostGap {
                id: n.id.clone(),
                inbound: from.len(),
                linked_from: from.into_iter().collect(),
            }
        })
        .collect();
    ghosts.sort_by(|a, b| b.inbound.cmp(&a.inbound).then_with(|| a.id.cmp(&b.id)));

    let orphans = pages()
        .filter(|n| n.degree == 0)
        .map(|n| n.id.clone())
        .collect();
    let people_without_org = pages()
        .filter(|n| n.group == "people")
        .filter(|n| {
            !graph
                .neighbors(&n.id)
                .iter()
                .any(|(_, e)| e.kind == EdgeKind::Org)
        })
        .map(|n| n.id.clone())
        .collect();
    let mut stale_hubs: Vec<StaleHub> = pages()
        .filter(|n| n.freshness == Freshness::Stale && n.degree >= HUB_MIN_DEGREE)
        .map(|n| StaleHub {
            id: n.id.clone(),
            degree: n.degree,
            as_of_ms: n.as_of_ms,
        })
        .collect();
    stale_hubs.sort_by(|a, b| b.degree.cmp(&a.degree).then_with(|| a.id.cmp(&b.id)));

    // Connected components over page-to-page edges (union-find on ids).
    let mut parent: BTreeMap<&str, &str> =
        pages().map(|n| (n.id.as_str(), n.id.as_str())).collect();
    fn find<'a>(parent: &mut BTreeMap<&'a str, &'a str>, mut id: &'a str) -> &'a str {
        while parent[id] != id {
            let up = parent[parent[id]];
            parent.insert(id, up);
            id = up;
        }
        id
    }
    for edge in graph
        .edges
        .iter()
        .filter(|e| is_page(&e.source) && is_page(&e.target))
    {
        let (a, b) = (
            find(&mut parent, &edge.source),
            find(&mut parent, &edge.target),
        );
        if a != b {
            parent.insert(a.max(b), a.min(b));
        }
    }
    let mut components: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for id in parent.keys().copied().collect::<Vec<_>>() {
        let rootid = find(&mut parent, id);
        components.entry(rootid).or_default().push(id.to_string());
    }
    let largest = components.values().map(Vec::len).max().unwrap_or(0);
    let mut seen_largest = false;
    let mut isolated_clusters: Vec<Vec<String>> = Vec::new();
    for members in components.into_values() {
        if members.len() == largest && !seen_largest {
            seen_largest = true;
            continue;
        }
        if (2..=SMALL_CLUSTER_MAX).contains(&members.len()) {
            isolated_clusters.push(members);
        }
    }
    isolated_clusters.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    GapsReport {
        ghosts,
        orphans,
        people_without_org,
        stale_hubs,
        isolated_clusters,
    }
}

#[cfg(test)]
mod graph_tests {
    use super::*;
    use crate::graph::build_graph_at;

    const NOW_MS: i64 = 1_796_083_200_000; // 2026-12-01
    const OLD_MS: i64 = NOW_MS - 400 * 86_400_000;

    #[test]
    fn gaps_report_ranks_ghosts_by_inbound_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let hub_links: String = ["a", "b", "c", "d"]
            .iter()
            .map(|s| format!("[{s}]({s}.md) "))
            .collect();
        let pages = [
            ("people/hub.md".to_string(), format!("---\norg: acme\n---\n# Hub (m: msg-old001)\n{hub_links}[gone](../orgs/gone.md)\n")),
            ("people/a.md".into(), "[x](../orgs/gone.md) [y](../threads/lost.md)\n".into()),
            ("people/b.md".into(), "[x](../orgs/gone.md)\n".into()),
            ("people/c.md".into(), "---\norg: acme\n---\nplain\n".into()),
            ("people/d.md".into(), "plain\n".into()),
            ("people/lonely.md".into(), "nobody links here\n".into()),
            ("projects/p1.md".into(), "[p2](p2.md)\n".into()),
            ("projects/p2.md".into(), "back\n".into()),
        ];
        for (rel, content) in &pages {
            std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
            std::fs::write(root.join(rel), content).unwrap();
        }
        let resolve = |id: &str| (id == "msg-old001").then_some(OLD_MS);
        let report = gaps(&build_graph_at(root, &resolve, NOW_MS).unwrap());

        let ranked: Vec<_> = report
            .ghosts
            .iter()
            .map(|g| (g.id.as_str(), g.inbound))
            .collect();
        assert_eq!(
            ranked,
            [
                ("orgs/gone.md", 3),
                ("orgs/acme.md", 2),
                ("threads/lost.md", 1)
            ]
        );
        assert_eq!(
            report.ghosts[0].linked_from,
            ["people/a.md", "people/b.md", "people/hub.md"]
        );
        assert_eq!(report.orphans, ["people/lonely.md"]);
        assert_eq!(
            report.people_without_org,
            [
                "people/a.md",
                "people/b.md",
                "people/d.md",
                "people/lonely.md"
            ]
        );
        let hubs: Vec<_> = report
            .stale_hubs
            .iter()
            .map(|h| (h.id.as_str(), h.degree))
            .collect();
        assert_eq!(hubs, [("people/hub.md", 6)]);
        assert_eq!(
            report.isolated_clusters,
            [vec!["projects/p1.md".to_string(), "projects/p2.md".into()]]
        );
        let json = serde_json::to_string(&report).unwrap();
        assert!(
            !json.contains("plain") && !json.contains("nobody"),
            "body leaked: {json}"
        );
    }
}
