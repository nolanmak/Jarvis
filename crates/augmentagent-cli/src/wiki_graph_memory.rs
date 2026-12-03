//! `wiki graph --include-memory` (#3098): load memory nodes from the store.
//!
//! Selects keys, paths, fingerprints, evidence and timestamps only. The
//! `owner_profile.value`, `loop_coverage.finding` and call `summary` columns
//! are never read, so no value can reach the graph JSON.
use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;
use augmentagent_phone::memory::NOTES_DIR;
use augmentagent_store::Store;
use augmentagent_wiki::graph::{MemoryInput, MemorySubtype, WikiGraph};

/// Most rows read per memory source, newest first.
const MEMORY_SOURCE_LIMIT: i64 = 500;

/// Call notes, then profile facts (linked to the call that taught them), then
/// loop findings (linked to the pages and message ids their evidence cites).
pub(crate) fn load_memory(
    store: &Store,
    graph: &WikiGraph,
    wiki_root: &Path,
) -> Result<Vec<MemoryInput>> {
    let calls: Vec<(String, String, i64)> =
        store.with_conn(|conn| {
            conn.prepare(
            "SELECT call_id, wiki_path, COALESCE(done_ms, created_ms) FROM phone_call_summary_jobs
             WHERE state='done' AND wiki_path IS NOT NULL ORDER BY done_ms DESC LIMIT ?1",
        )?
        .query_map([MEMORY_SOURCE_LIMIT], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect()
        })?;
    let facts: Vec<(String, String, i64)> = store.with_conn(|conn| {
        conn.prepare(
            "SELECT key, source_call_id, updated_ms FROM owner_profile
             ORDER BY updated_ms DESC, seq ASC LIMIT ?1",
        )?
        .query_map([MEMORY_SOURCE_LIMIT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect()
    })?;
    let findings: Vec<(String, Option<String>, String, i64)> = store.with_conn(|conn| {
        conn.prepare(
            "SELECT fingerprint, key, evidence, completed_at_ms FROM loop_coverage
             ORDER BY completed_at_ms DESC, fingerprint LIMIT ?1",
        )?
        .query_map([MEMORY_SOURCE_LIMIT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect()
    })?;

    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let notes_prefix = format!("{NOTES_DIR}/");
    let mut call_notes = std::collections::BTreeMap::new();
    for (call_id, path, at_ms) in calls {
        if !path.starts_with(&notes_prefix) || !seen.insert(path.clone()) {
            continue;
        }
        let date = path[notes_prefix.len()..]
            .get(..10)
            .unwrap_or_default()
            .to_string();
        call_notes.insert(call_id, path.clone());
        out.push(MemoryInput {
            evidence: graph.note_evidence(wiki_root, &path),
            label: format!("Phone call {date}").trim_end().to_string(),
            subtype: MemorySubtype::Call,
            as_of_ms: Some(at_ms),
            id: path,
        });
    }
    for (key, call_id, at_ms) in facts {
        let id = format!("memory/fact/{key}");
        if !augmentagent_store::phone::valid_profile_key(&key) || !seen.insert(id.clone()) {
            continue;
        }
        out.push(MemoryInput {
            id,
            label: key,
            subtype: MemorySubtype::Fact,
            as_of_ms: Some(at_ms),
            evidence: call_notes.get(&call_id).cloned().into_iter().collect(),
        });
    }
    for (fingerprint, key, evidence, at_ms) in findings {
        let short: String = fingerprint
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(16)
            .collect();
        let id = format!("memory/finding/{short}");
        if short.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        let label = key
            .filter(|k| !k.trim().is_empty())
            .map(|k| k.chars().take(80).collect())
            .unwrap_or_else(|| format!("finding {}", &short[..short.len().min(8)]));
        out.push(MemoryInput {
            id,
            label,
            subtype: MemorySubtype::Finding,
            as_of_ms: Some(at_ms),
            evidence: serde_json::from_str(&evidence).unwrap_or_default(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALUE: &str = "SENTINEL-FACT-VALUE-41c2";
    const FINDING: &str = "SENTINEL-FINDING-TEXT-9e0b";
    const SUMMARY: &str = "SENTINEL-CALL-SUMMARY-77aa";

    #[test]
    fn loads_memory_without_values() {
        let dir = tempfile::tempdir().unwrap();
        let wiki = dir.path().join("wiki");
        std::fs::create_dir_all(wiki.join("people")).unwrap();
        std::fs::create_dir_all(wiki.join("phone/calls")).unwrap();
        std::fs::write(
            wiki.join("people/ada.md"),
            "---\nsources: [msg-ab12]\n---\n\n# Ada Lovelace\n",
        )
        .unwrap();
        let note = "phone/calls/2026-11-30-call0001.md";
        std::fs::write(
            wiki.join(note),
            format!("# Phone call 2026-11-30\n\nAda Lovelace. {SUMMARY}\n"),
        )
        .unwrap();
        let store = Store::open(dir.path().join("db.sqlite")).unwrap();
        store
            .with_conn(|c| {
                c.execute_batch(&format!(
                    "INSERT INTO phone_calls(id,owner,request_id,conversation,destination,state,created_ms,max_duration_seconds)
                       VALUES ('call0001','owner','r1','conv','+15550000000','completed',1,60);
                     INSERT INTO phone_call_summary_jobs(call_id,state,created_ms,done_ms,summary,wiki_path)
                       VALUES ('call0001','done',1,2,'{SUMMARY}','{note}');
                     INSERT INTO owner_profile VALUES ('owner','favorite_color','{VALUE}',0.9,'call0001',3,0);
                     INSERT INTO loop_coverage(loop_id,fingerprint,finding,evidence,request_id,completed_at_ms,key)
                       VALUES ('loop','fp0123456789abcdefXYZ','{FINDING}','[\"people/ada.md v2\",\"m: msg-ab12\"]','r',4,NULL);"
                ))
            })
            .unwrap();

        let mut graph = augmentagent_wiki::build_graph(&wiki, &|_: &str| None).unwrap();
        let memory = load_memory(&store, &graph, &wiki).unwrap();
        graph.add_memory(memory);
        let json = serde_json::to_string(&graph).unwrap();
        for secret in [VALUE, FINDING, SUMMARY, "+15550000000", "msg-ab12"] {
            assert!(!json.contains(secret), "{secret} leaked: {json}");
        }
        let near = |id: &str| -> Vec<(String, String)> {
            (graph.neighbors(id).into_iter())
                .map(|(n, e)| {
                    (
                        n.id.clone(),
                        serde_json::to_value(e.kind)
                            .unwrap()
                            .as_str()
                            .unwrap()
                            .to_string(),
                    )
                })
                .collect()
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(near("memory/fact/favorite_color"), [pair(note, "link")]);
        assert_eq!(
            near("memory/finding/fp0123456789abcd"),
            [
                pair("people/ada.md", "link"),
                pair("people/ada.md", "cosource")
            ]
        );
        assert_eq!(graph.node(note).unwrap().title, "Phone call 2026-11-30");
        assert_eq!(
            graph.node("memory/finding/fp0123456789abcd").unwrap().title,
            "finding fp012345"
        );
        assert!(
            near(note).contains(&pair("people/ada.md", "link")),
            "{:?}",
            near(note)
        );
    }
}
