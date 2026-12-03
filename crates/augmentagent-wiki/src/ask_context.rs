//! Graph-aware context for `wiki ask` (#3099).
//!
//! Keyword search picks the top pages for a question, then the graph adds
//! their best one-hop neighbours (`link` and `org` edges, `cosource` with
//! weight >= 2) ranked by edge weight x freshness. Everything is rendered
//! into one `<wiki_context>` block that never exceeds the character budget.
//! Stale and unknown neighbours are labelled so the model verifies them.

use std::collections::BTreeMap;
use std::path::Path;

use crate::graph::{EdgeKind, Freshness, NodeKind, WikiGraph};
use crate::migrate::split_frontmatter;
use crate::touch::{emit, TouchEvent, TouchKind, TouchSink};

/// Neighbour pages added by default (`wiki ask --neighbors`).
pub const DEFAULT_NEIGHBORS: usize = 3;
/// Search hits used as expansion seeds.
pub const DEFAULT_SEEDS: usize = 3;
/// Whole-block budget in characters (about 6k tokens).
pub const DEFAULT_BUDGET_CHARS: usize = 24_000;
/// Touch actor for pages the ask primer reads.
pub const ACTOR: &str = "wiki_ask";

const MIN_COSOURCE_WEIGHT: u32 = 2;
const HEAD: &str = "<wiki_context>\nPages pre-selected for this question: search hits, then one-hop graph neighbours. Excerpts may be cut; read the page before quoting it. A neighbour marked STALE or UNKNOWN may be out of date, so verify it.\n";
const TAIL: &str = "</wiki_context>\n";
const STOPWORDS: &[&str] = &[
    "about", "and", "any", "are", "been", "can", "did", "does", "for", "from", "going", "has",
    "have", "how", "into", "know", "latest", "our", "tell", "that", "the", "their", "there",
    "they", "this", "was", "what", "whats", "when", "where", "which", "who", "why", "with",
];

#[derive(Debug, Clone, Copy)]
pub struct AskContextOpts {
    pub seeds: usize,
    pub neighbors: usize,
    pub budget_chars: usize,
}

impl Default for AskContextOpts {
    fn default() -> Self {
        Self {
            seeds: DEFAULT_SEEDS,
            neighbors: DEFAULT_NEIGHBORS,
            budget_chars: DEFAULT_BUDGET_CHARS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    Hit,
    Neighbor { via: String, edge: EdgeKind },
}

#[derive(Debug, Clone)]
pub struct ContextPage {
    pub id: String,
    pub role: Role,
    pub freshness: Freshness,
    pub page: String,
}

#[derive(Debug, Clone, Default)]
pub struct AskContext {
    pub pages: Vec<ContextPage>,
    pub budget_chars: usize,
}

/// Select hits and neighbours for `question`. Reports hits as `search_hit`
/// and every selected page as a `read` touch by [`ACTOR`].
pub fn build_ask_context(
    root: &Path,
    graph: &WikiGraph,
    question: &str,
    opts: AskContextOpts,
    touch: TouchSink,
) -> AskContext {
    let terms = terms(question);
    let mut pages: Vec<ContextPage> = Vec::new();
    if terms.is_empty() || opts.seeds == 0 {
        return AskContext {
            pages,
            budget_chars: opts.budget_chars,
        };
    }
    let mut scored: Vec<(usize, &str, String)> = (graph.nodes.iter())
        .filter(|n| n.kind == NodeKind::Page)
        .filter_map(|n| {
            let page = read_page(root, &n.id)?;
            let text = body(&page).to_lowercase();
            let title = format!("{} {}", n.title, n.id).to_lowercase();
            let score = (terms.iter())
                .map(|t| 3 * usize::from(title.contains(t)) + usize::from(text.contains(t)))
                .sum::<usize>();
            (score > 0).then_some((score, n.id.as_str(), page))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    for (_, id, page) in scored.into_iter().take(opts.seeds) {
        let freshness = graph.node(id).map_or(Freshness::Unknown, |n| n.freshness);
        pages.push(ContextPage {
            id: id.to_string(),
            role: Role::Hit,
            freshness,
            page,
        });
    }

    // Best edge into each candidate neighbour: weight x freshness factor.
    let mut best: BTreeMap<&str, (f64, String, EdgeKind)> = BTreeMap::new();
    for hit in &pages {
        for (node, edge) in graph.neighbors(&hit.id) {
            let eligible = node.kind == NodeKind::Page
                && (edge.kind != EdgeKind::Cosource || edge.weight >= MIN_COSOURCE_WEIGHT)
                && !pages.iter().any(|p| p.id == node.id);
            if !eligible {
                continue;
            }
            let score = f64::from(edge.weight) * freshness_factor(node.freshness);
            let slot = best
                .entry(node.id.as_str())
                .or_insert((score, hit.id.clone(), edge.kind));
            if score > slot.0 {
                *slot = (score, hit.id.clone(), edge.kind);
            }
        }
    }
    let mut ranked: Vec<_> = best.into_iter().collect();
    ranked.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0).then(a.0.cmp(b.0)));
    for (id, (_, via, edge)) in ranked.into_iter().take(opts.neighbors) {
        let Some(page) = read_page(root, id) else {
            continue;
        };
        let freshness = graph.node(id).map_or(Freshness::Unknown, |n| n.freshness);
        let role = Role::Neighbor { via, edge };
        pages.push(ContextPage {
            id: id.to_string(),
            role,
            freshness,
            page,
        });
    }

    for p in &pages {
        if p.role == Role::Hit {
            emit(touch, TouchEvent::new(&p.id, TouchKind::SearchHit, ACTOR));
        }
        emit(touch, TouchEvent::new(&p.id, TouchKind::Read, ACTOR));
    }
    AskContext {
        pages,
        budget_chars: opts.budget_chars,
    }
}

impl AskContext {
    /// The `<wiki_context>` block, at most `budget_chars` characters; empty
    /// when nothing was selected or the budget cannot hold the frame.
    pub fn render(&self) -> String {
        let frame = HEAD.len() + TAIL.len();
        if self.pages.is_empty() || self.budget_chars <= frame {
            return String::new();
        }
        let share = (self.budget_chars - frame) / self.pages.len();
        let mut out = String::from(HEAD);
        for p in &self.pages {
            let header = format!("\n--- {} ({}) ---\n", p.id, label(p));
            let room = share.saturating_sub(header.chars().count() + 1);
            if room == 0 {
                continue;
            }
            out.push_str(&header);
            out.extend(p.page.trim().chars().take(room));
            out.push('\n');
        }
        out.push_str(TAIL);
        out
    }
}

fn label(p: &ContextPage) -> String {
    let role = match &p.role {
        Role::Hit => "search hit".to_string(),
        Role::Neighbor { via, edge } => format!("neighbour of {via} via {}", edge_name(*edge)),
    };
    match (&p.role, p.freshness) {
        (Role::Neighbor { .. }, Freshness::Stale) => format!("{role}; STALE"),
        (Role::Neighbor { .. }, Freshness::Unknown) => format!("{role}; UNKNOWN freshness"),
        _ => role,
    }
}

fn edge_name(kind: EdgeKind) -> &'static str {
    match kind {
        EdgeKind::Link => "link",
        EdgeKind::Org => "org",
        EdgeKind::Cosource => "shared source",
    }
}

fn freshness_factor(f: Freshness) -> f64 {
    match f {
        Freshness::Fresh => 1.0,
        Freshness::Unknown => 0.5,
        Freshness::Stale => 0.25,
    }
}

fn terms(question: &str) -> Vec<String> {
    let mut out: Vec<String> = (question.to_lowercase())
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 3 && !STOPWORDS.contains(t))
        .map(str::to_string)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// A graph page by id, refusing anything that is not a plain file in the wiki.
fn read_page(root: &Path, id: &str) -> Option<String> {
    let path = root.join(id);
    let meta = path.symlink_metadata().ok()?;
    meta.is_file()
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

fn body(page: &str) -> &str {
    split_frontmatter(page).map_or(page, |(_, close)| &page[close..])
}

#[cfg(test)]
mod wiki_ask_tests {
    use super::*;
    use crate::graph::build_graph_at;
    use std::cell::RefCell;

    const DAY_MS: i64 = 86_400_000;
    const NOW_MS: i64 = 1_796_083_200_000; // 2026-12-01

    fn write(root: &Path, pages: &[(&str, &str)]) {
        for (rel, content) in pages {
            std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
            std::fs::write(root.join(rel), content).unwrap();
        }
    }

    fn graph(root: &Path) -> WikiGraph {
        let resolve = |id: &str| match id {
            "msg-new01" => Some(NOW_MS - 2 * DAY_MS),
            "msg-old01" => Some(NOW_MS - 400 * DAY_MS),
            _ => None,
        };
        build_graph_at(root, &resolve, NOW_MS).unwrap()
    }

    fn ask(
        root: &Path,
        question: &str,
        neighbors: usize,
        budget: usize,
    ) -> (String, Vec<TouchEvent>) {
        let touches = RefCell::new(Vec::new());
        let sink = |e: TouchEvent| touches.borrow_mut().push(e);
        let opts = AskContextOpts {
            neighbors,
            budget_chars: budget,
            ..Default::default()
        };
        let ctx = build_ask_context(root, &graph(root), question, opts, &sink);
        (ctx.render(), touches.into_inner())
    }

    #[test]
    fn expands_one_hop_within_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let filler = "Background notes. ".repeat(400);
        let acme = format!("# Acme Corp\n\nCustomer. People: [Lee](../people/lee.md).\n\n{filler}");
        write(root, &[
            ("orgs/acme.md", acme.as_str()),
            ("people/jo.md", "---\naffiliations:\n  - org: acme\n---\n\n# Jo Park\n\nRenewal moved to March 3 (m: msg-new01).\n"),
            ("people/lee.md", "# Lee Chan\n\nOld pricing contact (m: msg-old01).\n"),
            ("people/zed.md", "# Zed Moss\n\nUnrelated page.\n"),
        ]);
        let budget = 2_000;

        let (without, _) = ask(root, "What's going on with Acme?", 0, budget);
        assert!(without.contains("orgs/acme.md"), "{without}");
        assert!(
            !without.contains("March 3"),
            "answer must need expansion: {without}"
        );

        let (with, touches) = ask(root, "What's going on with Acme?", 3, budget);
        assert!(with.contains("March 3"), "neighbour answer missing: {with}");
        assert!(
            with.contains("people/jo.md (neighbour of orgs/acme.md via org)"),
            "{with}"
        );
        assert!(
            with.contains("people/lee.md (neighbour of orgs/acme.md via link; STALE)"),
            "{with}"
        );
        assert!(!with.contains("zed"), "unlinked page pulled in: {with}");
        assert!(
            with.chars().count() <= budget,
            "over budget: {}",
            with.chars().count()
        );
        let fresh_first =
            with.find("--- people/jo.md").unwrap() < with.find("--- people/lee.md").unwrap();
        assert!(fresh_first, "fresh neighbour must rank above stale");

        let read: Vec<_> = (touches.iter())
            .filter(|t| t.kind == TouchKind::Read && t.actor == ACTOR)
            .map(|t| t.path.as_str())
            .collect();
        assert_eq!(read, ["orgs/acme.md", "people/jo.md", "people/lee.md"]);
    }

    #[test]
    fn multihop_eval_cases_need_expansion() {
        let eval: serde_json::Value =
            serde_json::from_str(include_str!("../../../eval/wiki-ask-multihop.json")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pages: Vec<(String, String)> = (eval["pages"].as_object().unwrap().iter())
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect();
        let refs: Vec<_> = pages
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        write(dir.path(), &refs);
        let cases = eval["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 5);
        for case in cases {
            let (q, fact) = (
                case["question"].as_str().unwrap(),
                case["fact"].as_str().unwrap(),
            );
            let (before, _) = ask(dir.path(), q, 0, DEFAULT_BUDGET_CHARS);
            let (after, _) = ask(dir.path(), q, DEFAULT_NEIGHBORS, DEFAULT_BUDGET_CHARS);
            assert!(
                !before.contains(fact),
                "{}: found without expansion",
                case["id"]
            );
            assert!(
                after.contains(fact),
                "{}: not found with expansion:\n{after}",
                case["id"]
            );
        }
    }
}
