//! Memory nodes (#3098): what Jarvis remembers outside the core sections
//! (phone profile facts, call summary notes, loop findings) as
//! [`NodeKind::Memory`] nodes in the Brain graph.
//!
//! The caller reads its store and hands over a label and evidence only: a
//! fact key, never its value; a finding's key, never its text. Evidence that
//! names a graph node (`people/ada.md`, `wiki:people/ada.md`, another memory
//! id) becomes a `link` edge; a message id some page also cites becomes a
//! `cosource` edge (with those pages and other memories citing it) under the
//! same [`COSOURCE_MAX_PAGES`] cap. Evidence never
//! creates nodes and is never serialized.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use super::{
    body, page_links, pair, resolve_link, EdgeKind, Freshness, GraphEdge, GraphNode, NodeKind,
    WikiGraph, COSOURCE_MAX_PAGES, DAY_MS, STALE_DAYS,
};
use crate::freshness;

/// Group of every memory node.
pub const MEMORY_GROUP: &str = "memory";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MemorySubtype {
    /// A phone profile fact, labelled by its key.
    Fact,
    /// A phone call summary note (`phone/calls/*.md`).
    Call,
    /// A durable loop finding, labelled by its key or fingerprint.
    Finding,
}

/// One memory as the caller loads it. Holds no values or free text.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryInput {
    /// Stable node id, e.g. `memory/fact/<key>` or a call note path.
    pub id: String,
    /// Display label: a key, a fingerprint prefix or a dated title.
    pub label: String,
    pub subtype: MemorySubtype,
    /// When it was learned or last confirmed (epoch ms).
    pub as_of_ms: Option<i64>,
    /// Evidence strings; node ids and cited message ids inside are matched.
    pub evidence: Vec<String>,
}

impl WikiGraph {
    /// Append memory nodes and their edges. An id already in the graph (a
    /// page) is kept and the input dropped. Degrees and groups are recounted.
    pub fn add_memory(&mut self, inputs: Vec<MemoryInput>) {
        let mut nodes: BTreeMap<String, GraphNode> =
            self.nodes.drain(..).map(|n| (n.id.clone(), n)).collect();
        let fresh: Vec<_> = (inputs.into_iter())
            .filter(|m| !m.id.is_empty() && !nodes.contains_key(&m.id))
            .collect();
        for m in &fresh {
            nodes.insert(m.id.clone(), memory_node(m, self.generated_at_ms));
        }

        let mut edges: BTreeMap<(String, String, EdgeKind), u32> = (self.edges.drain(..))
            .map(|e| ((e.source, e.target, e.kind), e.weight))
            .collect();
        let mut new_cites: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for m in &fresh {
            for token in m.evidence.iter().flat_map(|e| tokens(e)) {
                if let Some(target) = node_ref(&nodes, token) {
                    if target != m.id {
                        edges
                            .entry(pair(m.id.clone(), target, EdgeKind::Link))
                            .or_insert(1);
                    }
                } else if self.cites.contains_key(token) {
                    let citers = new_cites.entry(token.to_string()).or_default();
                    if !citers.contains(&m.id) {
                        citers.push(m.id.clone());
                    }
                }
            }
        }
        for (id, mems) in new_cites {
            let known = self.cites.entry(id).or_default();
            if known.len() + mems.len() <= COSOURCE_MAX_PAGES {
                for (i, a) in mems.iter().enumerate() {
                    for b in known.iter().chain(&mems[i + 1..]) {
                        *edges
                            .entry(pair(a.clone(), b.clone(), EdgeKind::Cosource))
                            .or_insert(0) += 1;
                    }
                }
            }
            known.extend(mems);
        }

        nodes.values_mut().for_each(|n| n.degree = 0);
        for (source, target, _) in edges.keys() {
            for id in [source, target] {
                if let Some(node) = nodes.get_mut(id) {
                    node.degree += 1;
                }
            }
        }
        if !fresh.is_empty() && !self.groups.iter().any(|g| g == MEMORY_GROUP) {
            self.groups.push(MEMORY_GROUP.to_string());
        }
        self.nodes = nodes.into_values().collect();
        self.edges = (edges.into_iter())
            .map(|((source, target, kind), weight)| GraphEdge {
                source,
                target,
                kind,
                weight,
            })
            .collect();
    }

    /// Evidence from a note on disk (a call summary): node ids it links to,
    /// message ids it cites that pages also cite, and person pages whose
    /// full name (two words or more) it mentions. Ids only, never note text.
    /// Empty for a path that escapes `root`, a symlink or a non-file.
    pub fn note_evidence(&self, root: &Path, rel: &str) -> Vec<String> {
        if resolve_link(Path::new(""), rel).as_deref() != Some(rel) {
            return Vec::new();
        }
        let path = root.join(rel);
        if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return Vec::new();
        }
        let Ok(note) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        let text = body(&note).to_lowercase();
        let mut out: Vec<String> = (page_links(&note, rel).into_iter())
            .filter(|id| self.node(id).is_some())
            .chain(
                freshness::cited_ids(&note)
                    .into_iter()
                    .filter(|id| self.cites.contains_key(id)),
            )
            .chain(
                (self.nodes.iter())
                    .filter(|n| n.kind == NodeKind::Page && n.group == "people")
                    .filter(|n| n.title.contains(' ') && mentions(&text, &n.title.to_lowercase()))
                    .map(|n| n.id.clone()),
            )
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

fn memory_node(m: &MemoryInput, now_ms: i64) -> GraphNode {
    let freshness = match m.as_of_ms {
        None => Freshness::Unknown,
        Some(ms) if now_ms - ms > STALE_DAYS * DAY_MS => Freshness::Stale,
        Some(_) => Freshness::Fresh,
    };
    GraphNode {
        id: m.id.clone(),
        title: m.label.clone(),
        group: MEMORY_GROUP.to_string(),
        kind: NodeKind::Memory,
        degree: 0,
        freshness,
        as_of_ms: m.as_of_ms,
        tags: Vec::new(),
        subtype: Some(m.subtype),
    }
}

/// Evidence split on whitespace and punctuation that never occurs in ids.
fn tokens(evidence: &str) -> impl Iterator<Item = &str> {
    evidence
        .split(|c: char| c.is_whitespace() || ",;()[]<>\"'`|".contains(c))
        .map(|t| t.trim_end_matches(['.', ':']))
        .filter(|t| !t.is_empty())
}

/// The graph node a token names: a node id, a wiki path or `wiki:<path>`.
fn node_ref(nodes: &BTreeMap<String, GraphNode>, token: &str) -> Option<String> {
    if nodes.contains_key(token) {
        return Some(token.to_string());
    }
    let path = resolve_link(Path::new(""), token.strip_prefix("wiki:").unwrap_or(token))?;
    nodes.contains_key(&path).then_some(path)
}

/// `needle` in `text` with no letter or digit on either side.
fn mentions(text: &str, needle: &str) -> bool {
    text.match_indices(needle).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + needle.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}
