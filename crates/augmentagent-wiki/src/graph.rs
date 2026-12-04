//! Brain graph (#3093): the wiki as `{nodes, edges, groups}`.
//!
//! Built from the pages on disk, like `index.rs`, and printed by
//! `augmentagent wiki graph --json`. The payload carries names, paths, public
//! tags and links only, never page bodies, fact values or owner-only tags.
//!
//! JSON shape:
//! ```text
//! { "nodes": [{ "id", "title", "group", "kind": "page"|"ghost"|"memory", "degree",
//!               "freshness": "fresh"|"stale"|"unknown", "as_of_ms", "tags",
//!               "subtype"?: "fact"|"call"|"finding" }],
//!   "edges": [{ "source", "target", "kind": "link"|"org"|"cosource", "weight" }],
//!   "groups": ["people", ...], "generated_at_ms": 0 }
//! ```
//!
//! Edges reference nodes by **id** (the wiki-relative path, e.g.
//! `people/ada.md`), not by array index, so later producers (memory nodes,
//! #3098, [`WikiGraph::add_memory`]) can append nodes without renumbering. Edges are undirected: each
//! `(pair, kind)` appears once with `source < target`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_yaml_ng::Value;

use crate::freshness::{self, PageStatus};
use crate::index::{FirstSeenResolver, SECTIONS};
use crate::migrate::split_frontmatter;
use crate::tags::PageTags;

mod memory;
pub use memory::{MemoryInput, MemorySubtype};

/// Evidence older than this is stale (shared with the lint freshness report).
pub const STALE_DAYS: i64 = 90;

/// Ids cited by more pages than this (mass mail) add no O(n²) `cosource` edges.
pub const COSOURCE_MAX_PAGES: usize = 64;

const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    Page,
    /// A link or org target with nothing on disk (a broken link).
    Ghost,
    /// Something Jarvis remembers outside the core sections (#3098); see
    /// [`MemoryInput`]. Carries a `subtype`.
    Memory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    /// A markdown `[text](page.md)` link between pages.
    Link,
    /// A person page's `affiliations[].org` (or `org:`) to `orgs/<slug>.md`.
    Org,
    /// Both pages cite the same source message; weight = shared ids.
    Cosource,
}

/// Rule G1: no resolvable evidence is `Unknown`, never `Fresh`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Freshness {
    Fresh,
    /// Evidence older than [`STALE_DAYS`], past `stale_after:`, or deprecated.
    Stale,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct GraphNode {
    /// Wiki-relative path, e.g. `people/ada.md`.
    pub id: String,
    /// First `# ` heading, else the file stem.
    pub title: String,
    /// Section directory (`people`, `orgs`, ...), else `other`.
    pub group: String,
    pub kind: NodeKind,
    pub degree: usize,
    pub freshness: Freshness,
    /// Newest freshness event as UTC midnight epoch ms; `None` when unknown.
    pub as_of_ms: Option<i64>,
    /// Effective tags through `public_tags` (owner-only tags removed).
    pub tags: Vec<String>,
    /// Set on [`NodeKind::Memory`] nodes only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtype: Option<MemorySubtype>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GraphEdge {
    pub source: String,
    pub target: String,
    pub kind: EdgeKind,
    pub weight: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct WikiGraph {
    /// Sorted by id.
    pub nodes: Vec<GraphNode>,
    /// Sorted by `(source, target, kind)`.
    pub edges: Vec<GraphEdge>,
    /// Groups present, in `SECTIONS` order, then `other`.
    pub groups: Vec<String>,
    pub generated_at_ms: i64,
    /// Message id -> node ids citing it, for memory `cosource` edges.
    #[serde(skip)]
    cites: BTreeMap<String, Vec<String>>,
}

impl WikiGraph {
    pub fn node(&self, id: &str) -> Option<&GraphNode> {
        self.nodes
            .binary_search_by(|n| n.id.as_str().cmp(id))
            .ok()
            .map(|i| &self.nodes[i])
    }

    /// One-hop neighbours of `id` with the joining edge, once per edge kind.
    pub fn neighbors(&self, id: &str) -> Vec<(&GraphNode, &GraphEdge)> {
        self.edges
            .iter()
            .filter_map(|edge| {
                let other = match (edge.source == id, edge.target == id) {
                    (true, _) => &edge.target,
                    (_, true) => &edge.source,
                    _ => return None,
                };
                Some((self.node(other)?, edge))
            })
            .collect()
    }
}

/// [`build_graph_at`] stamped with the current time.
pub fn build_graph(root: &Path, resolve: FirstSeenResolver) -> Result<WikiGraph> {
    build_graph_at(root, resolve, chrono::Utc::now().timestamp_millis())
}

/// Build the graph from `<root>/<section>/*.md`. Symlinks are never
/// followed, `index.md` / `log.md` are skipped, unreadable pages are left
/// out. `resolve` maps a cited message id to `emails.firstSeenAt` (ms).
pub fn build_graph_at(root: &Path, resolve: FirstSeenResolver, now_ms: i64) -> Result<WikiGraph> {
    let mut nodes: BTreeMap<String, GraphNode> = BTreeMap::new();
    let mut targets: Vec<(String, String, EdgeKind)> = Vec::new();
    let mut cites: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for &(_, dir) in SECTIONS {
        for (id, page) in section_pages(root, dir)? {
            let fm = split_frontmatter(&page).map_or("", |(inner, _)| inner);
            for target in page_links(&page, &id) {
                targets.push((id.clone(), target, EdgeKind::Link));
            }
            for slug in org_slugs(fm).into_iter().filter(|_| dir == "people") {
                targets.push((id.clone(), format!("orgs/{slug}.md"), EdgeKind::Org));
            }
            for cited in freshness::cited_ids(&page) {
                cites.entry(cited).or_default().push(id.clone());
            }
            let (freshness, as_of_ms) = page_freshness(&page, resolve, now_ms);
            nodes.insert(
                id.clone(),
                GraphNode {
                    title: page_title(&page).unwrap_or_else(|| stem(&id)),
                    group: dir.to_string(),
                    kind: NodeKind::Page,
                    degree: 0,
                    freshness,
                    as_of_ms,
                    tags: PageTags::from_page(&page).effective_public(),
                    subtype: None,
                    id,
                },
            );
        }
    }

    let mut edges: BTreeMap<(String, String, EdgeKind), u32> = BTreeMap::new();
    for (from, to, kind) in targets {
        if from == to {
            continue;
        }
        if !nodes.contains_key(&to) {
            // Only a target with nothing on disk is a ghost; a real file
            // outside the sections (about/, a symlink) is just not graphed.
            if root.join(&to).symlink_metadata().is_ok() {
                continue;
            }
            nodes.insert(to.clone(), ghost(&to));
        }
        edges.entry(pair(from, to, kind)).or_insert(1);
    }
    for pages in cites.values() {
        if pages.len() > COSOURCE_MAX_PAGES {
            continue;
        }
        for (i, a) in pages.iter().enumerate() {
            for b in &pages[i + 1..] {
                if a != b {
                    *edges
                        .entry(pair(a.clone(), b.clone(), EdgeKind::Cosource))
                        .or_insert(0) += 1;
                }
            }
        }
    }

    for (source, target, _) in edges.keys() {
        for id in [source, target] {
            if let Some(node) = nodes.get_mut(id) {
                node.degree += 1;
            }
        }
    }
    let groups = SECTIONS
        .iter()
        .map(|&(_, dir)| dir)
        .chain(["other"])
        .filter(|dir| nodes.values().any(|n| n.group == *dir))
        .map(str::to_string)
        .collect();

    Ok(WikiGraph {
        nodes: nodes.into_values().collect(),
        edges: edges
            .into_iter()
            .map(|((source, target, kind), weight)| GraphEdge {
                source,
                target,
                kind,
                weight,
            })
            .collect(),
        groups,
        generated_at_ms: now_ms,
        cites,
    })
}

/// `(id, contents)` for each regular `*.md` file directly in `<root>/<dir>`.
fn section_pages(root: &Path, dir: &str) -> Result<Vec<(String, String)>> {
    let abs = root.join(dir);
    if !abs.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Ok(Vec::new());
    }
    let mut pages = Vec::new();
    for entry in std::fs::read_dir(&abs).with_context(|| format!("read_dir {}", abs.display()))? {
        let entry = entry?;
        // `file_type` does not follow symlinks, so a symlink is never a file here.
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !entry.file_type()?.is_file()
            || !name.ends_with(".md")
            || matches!(name.as_str(), "index.md" | "log.md")
        {
            continue;
        }
        if let Ok(page) = std::fs::read_to_string(entry.path()) {
            pages.push((format!("{dir}/{name}"), page));
        }
    }
    pages.sort();
    Ok(pages)
}

fn pair(a: String, b: String, kind: EdgeKind) -> (String, String, EdgeKind) {
    if a <= b {
        (a, b, kind)
    } else {
        (b, a, kind)
    }
}

fn ghost(id: &str) -> GraphNode {
    let group = id
        .split_once('/')
        .map(|(dir, _)| dir)
        .filter(|dir| SECTIONS.iter().any(|&(_, s)| s == *dir))
        .unwrap_or("other");
    GraphNode {
        id: id.to_string(),
        title: stem(id),
        group: group.to_string(),
        kind: NodeKind::Ghost,
        degree: 0,
        freshness: Freshness::Unknown,
        as_of_ms: None,
        tags: Vec::new(),
        subtype: None,
    }
}

fn stem(id: &str) -> String {
    id.rsplit('/')
        .next()
        .unwrap_or(id)
        .trim_end_matches(".md")
        .to_string()
}

fn body(page: &str) -> &str {
    match split_frontmatter(page) {
        Some((_, close)) => page[close..]
            .find('\n')
            .map_or("", |nl| &page[close + nl + 1..]),
        None => page,
    }
}

fn page_title(page: &str) -> Option<String> {
    body(page)
        .lines()
        .find_map(|line| line.trim().strip_prefix("# "))
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| !t.is_empty())
}

fn page_freshness(page: &str, resolve: FirstSeenResolver, now_ms: i64) -> (Freshness, Option<i64>) {
    let f = freshness::compute(page, resolve);
    let as_of_ms = (f.as_of).map(|d| d.midnight().assume_utc().unix_timestamp() * 1000);
    let today = freshness::ms_to_date(now_ms).unwrap_or_else(freshness::today_utc);
    let state = match as_of_ms {
        _ if f.status == PageStatus::Deprecated || f.past_stale_after(today) => Freshness::Stale,
        None => Freshness::Unknown,
        Some(ms) if now_ms - ms > STALE_DAYS * DAY_MS => Freshness::Stale,
        Some(_) => Freshness::Fresh,
    };
    (state, as_of_ms)
}

/// Org slugs from `affiliations: [{org: slug}]` and a scalar `org:`.
fn org_slugs(fm: &str) -> BTreeSet<String> {
    let Ok(value) = serde_yaml_ng::from_str::<Value>(fm) else {
        return BTreeSet::new();
    };
    (value.get("affiliations").and_then(Value::as_sequence))
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("org"))
        .chain(value.get("org"))
        .filter_map(Value::as_str)
        .map(|s| s.trim().trim_start_matches("orgs/").trim_end_matches(".md"))
        .filter(|s| !s.is_empty() && !s.contains(['/', '\\']) && *s != "..")
        .map(str::to_string)
        .collect()
}

/// Wiki-relative targets of `[text](x.md)` links in the body, outside code
/// fences and inline code. Relative links resolve against the page's dir,
/// `/x.md` against the root; anything escaping the root is dropped.
fn page_links(page: &str, id: &str) -> Vec<String> {
    let base = Path::new(id).parent().unwrap_or(Path::new(""));
    let mut out = Vec::new();
    let mut fence: Option<&str> = None;
    for line in body(page).lines() {
        let trimmed = line.trim_start();
        if let Some(open) = fence {
            if trimmed.starts_with(open) {
                fence = None;
            }
            continue;
        }
        if let Some(marker) = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m)) {
            fence = Some(marker);
            continue;
        }
        for (i, segment) in line.split('`').enumerate() {
            if i % 2 == 1 {
                continue; // inside an inline code span
            }
            for raw in segment.split("](").skip(1) {
                let Some(end) = raw.find(')') else { continue };
                if let Some(target) = resolve_link(base, &raw[..end]) {
                    out.push(target);
                }
            }
        }
    }
    out
}

fn resolve_link(base: &Path, raw: &str) -> Option<String> {
    let target = raw
        .trim_start_matches([' ', '<'])
        .split([' ', '>', '#', '?'])
        .next()?;
    if !target.ends_with(".md") || target.contains("://") || target.starts_with("mailto:") {
        return None;
    }
    let joined = match target.strip_prefix('/') {
        Some(abs) => PathBuf::from(abs),
        None => base.join(target),
    };
    let mut parts: Vec<String> = Vec::new();
    for component in joined.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}
