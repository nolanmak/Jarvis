//! Nightly contact tag classifier (#2793, epic #2790).
//!
//! For each significant contact (a `strength:` block on the page, or enough
//! recent direct messages), gather the wiki page and recent DM excerpts, ask
//! the reasoner for tags with evidence ids and confidence, validate the answer
//! against the fixed vocabulary and the ids actually shown, and merge the
//! survivors into the page with [`augmentagent_wiki::tags::apply_findings`].
//!
//! Writes only `tags`, `tag_evidence` and `tags_computed`. Never `tags_user`,
//! `cadence`, `trust`, `topics` or `close`.
//!
//! Privacy: owner-only tags (`romantic`) never appear in tracing output or in
//! the [`TagRunReport`] (which the CLI prints and the nightly unit appends to
//! a log file). The report lists public tags only.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use augmentagent_store::Store;
use augmentagent_wiki::tags::{self, PageTags, RomanticSignals, TagFinding};
use augmentagent_wiki::{IdentityIndex, WikiLayout};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::reasoner::{Reasoner, ReasonerOpts};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const EXCERPT_CHARS: usize = 400;
const PAGE_CHARS: usize = 6_000;

/// Knobs for one run. Defaults are the nightly job's.
#[derive(Debug, Clone)]
pub struct TagRunOpts {
    /// Write pages. Off = dry run (classify and report, write nothing).
    pub apply: bool,
    /// Most people classified per run (one model call each).
    pub limit: usize,
    /// DM count in the window that makes a contact significant without a
    /// `strength:` block.
    pub min_messages: i64,
    pub window_days: i64,
    /// Skip pages whose `tags_computed` is newer than this many days.
    pub recheck_days: i64,
    /// Tags below this confidence are omitted.
    pub min_confidence: f64,
    /// Most excerpts per person.
    pub excerpts: usize,
    /// Ignore `tags_computed` and reclassify.
    pub force: bool,
}

impl Default for TagRunOpts {
    fn default() -> Self {
        Self {
            apply: false,
            limit: 25,
            min_messages: 10,
            window_days: 90,
            recheck_days: 7,
            min_confidence: 0.7,
            excerpts: 60,
            force: false,
        }
    }
}

/// One person due for classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub slug: String,
    pub path: PathBuf,
    pub handles: Vec<String>,
    pub recent_messages: i64,
    pub has_strength: bool,
}

/// One message excerpt shown to the classifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    pub id: String,
    pub from_me: bool,
    pub ts_ms: i64,
    pub text: String,
}

/// What the run did. Public tags only: this is printed and logged.
#[derive(Debug, Default, Clone, Serialize, PartialEq)]
pub struct TagRunReport {
    pub dry_run: bool,
    pub candidates: usize,
    pub classified: usize,
    pub failed: usize,
    pub people: Vec<PersonTagReport>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PersonTagReport {
    pub slug: String,
    /// Non-owner-only tags this run added (or would add, on a dry run).
    pub public_tags_added: Vec<String>,
}

fn front_matter(page: &str) -> &str {
    page.strip_prefix("---\n")
        .and_then(|after| after.find("\n---").map(|end| &after[..end]))
        .unwrap_or("")
}

fn top_level_key(front: &str, key: &str) -> bool {
    front
        .lines()
        .any(|l| l.strip_prefix(key).is_some_and(|r| r.starts_with(':')))
}

fn inactive(front: &str) -> bool {
    front.lines().any(|l| {
        let l = l.trim();
        // crm_exclude marks the owner's own pages, bots and services.
        l == "kind: redirect" || l == "status: deprecated" || l.starts_with("crm_exclude:")
    })
}

fn due(page: &str, today: &str, recheck_days: i64) -> bool {
    let Some(stamp) = PageTags::from_page(page).tags_computed else {
        return true;
    };
    let (Some(last), Some(now)) = (
        augmentagent_wiki::freshness::parse_iso_date(&stamp),
        augmentagent_wiki::freshness::parse_iso_date(today),
    ) else {
        return true;
    };
    (now - last).whole_days() >= recheck_days
}

fn handles_for(store: &Store, slug: &str) -> anyhow::Result<Vec<String>> {
    Ok(store.with_conn(|c| {
        let mut stmt =
            c.prepare("SELECT handle FROM message_people WHERE person_key = ?1 ORDER BY handle")?;
        let rows = stmt.query_map([slug], |r| r.get::<_, String>(0))?;
        rows.collect()
    })?)
}

fn in_list(n: usize, start: usize) -> String {
    (start..start + n)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn dm_count(store: &Store, handles: &[String], since_ms: i64) -> anyhow::Result<i64> {
    if handles.is_empty() {
        return Ok(0);
    }
    let marks = in_list(handles.len(), 2);
    let sql = format!(
        "SELECT COUNT(*) FROM message_index WHERE conv_kind = 'dm' AND ts_ms >= ?1 \
         AND (counterpart_handle IN ({marks}) OR (from_me = 0 AND sender_handle IN ({marks})))"
    );
    Ok(store.with_conn(|c| {
        let mut bound: Vec<&dyn augmentagent_store::rusqlite::ToSql> = vec![&since_ms];
        bound.extend(
            handles
                .iter()
                .map(|h| h as &dyn augmentagent_store::rusqlite::ToSql),
        );
        c.query_row(&sql, bound.as_slice(), |r| r.get(0))
    })?)
}

/// People due for classification, most active first, capped at `opts.limit`.
pub fn candidates(
    store: &Store,
    wiki_root: &Path,
    now_ms: i64,
    today: &str,
    opts: &TagRunOpts,
) -> anyhow::Result<Vec<Candidate>> {
    let index = IdentityIndex::build(&WikiLayout::new(wiki_root))?;
    let since = now_ms - opts.window_days * DAY_MS;
    let mut out = Vec::new();
    for page in index.pages() {
        let Ok(raw) = std::fs::read_to_string(&page.path) else {
            continue;
        };
        let front = front_matter(&raw);
        if inactive(front) || (!opts.force && !due(&raw, today, opts.recheck_days)) {
            continue;
        }
        let handles = handles_for(store, &page.slug)?;
        let recent_messages = dm_count(store, &handles, since)?;
        let has_strength = top_level_key(front, "strength");
        if !has_strength && recent_messages < opts.min_messages {
            continue;
        }
        if recent_messages == 0 {
            // Nothing to read beyond the page; the page alone is not new evidence.
            continue;
        }
        out.push(Candidate {
            slug: page.slug.clone(),
            path: page.path.clone(),
            handles,
            recent_messages,
            has_strength,
        });
    }
    out.sort_by(|a, b| {
        b.recent_messages
            .cmp(&a.recent_messages)
            .then_with(|| a.slug.cmp(&b.slug))
    });
    out.truncate(opts.limit);
    Ok(out)
}

/// The newest DM excerpts with this person, oldest first.
pub fn excerpts(store: &Store, handles: &[String], limit: usize) -> anyhow::Result<Vec<Excerpt>> {
    if handles.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let marks = in_list(handles.len(), 2);
    let sql = format!(
        "SELECT mi.message_id, mi.from_me, mi.ts_ms, substr(COALESCE(e.body, ''), 1, {EXCERPT_CHARS}) \
         FROM message_index mi JOIN emails e ON e.messageId = mi.message_id \
         WHERE mi.conv_kind = 'dm' AND e.kind != 'compose' \
         AND (mi.counterpart_handle IN ({marks}) OR (mi.from_me = 0 AND mi.sender_handle IN ({marks}))) \
         ORDER BY mi.ts_ms DESC LIMIT ?1"
    );
    let limit = limit as i64;
    let mut rows: Vec<Excerpt> = store.with_conn(|c| {
        let mut bound: Vec<&dyn augmentagent_store::rusqlite::ToSql> = vec![&limit];
        bound.extend(
            handles
                .iter()
                .map(|h| h as &dyn augmentagent_store::rusqlite::ToSql),
        );
        let mut stmt = c.prepare(&sql)?;
        let it = stmt.query_map(bound.as_slice(), |r| {
            Ok(Excerpt {
                id: r.get(0)?,
                from_me: r.get::<_, i64>(1)? != 0,
                ts_ms: r.get(2)?,
                text: r.get(3)?,
            })
        })?;
        it.collect()
    })?;
    rows.reverse();
    Ok(rows)
}

/// The page id the classifier may cite for page-derived evidence.
pub fn page_id(slug: &str) -> String {
    format!("wiki:people/{slug}.md")
}

/// The classifier's user message, plus the ids it may cite. Existing tag
/// fields are removed from the page so the model judges from evidence, not
/// from a previous answer.
pub fn build_prompt(slug: &str, page: &str, excerpts: &[Excerpt]) -> (String, BTreeSet<String>) {
    let mut allowed = BTreeSet::new();
    let pid = page_id(slug);
    allowed.insert(pid.clone());
    let page = strip_tag_fields(page);
    let page: String = page.chars().take(PAGE_CHARS).collect();
    let mut msg =
        format!("Person: {slug}\n\n[{pid}]\n{page}\n\nRecent direct messages (oldest first):\n");
    for e in excerpts {
        allowed.insert(e.id.clone());
        let who = if e.from_me { "owner" } else { "them" };
        let when = chrono::DateTime::from_timestamp_millis(e.ts_ms)
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        let text = e.text.replace('\n', " ");
        msg.push_str(&format!("[{}] {when} {who}: {text}\n", e.id));
    }
    msg.push_str("\nAnswer with the JSON object only.");
    (msg, allowed)
}

fn strip_tag_fields(page: &str) -> String {
    // Re-render with no tag fields at all: redact first (fails closed), then
    // drop the remaining tag keys.
    let redacted = augmentagent_wiki::tags::redact_owner_only(page);
    let Some(after) = redacted.strip_prefix("---\n") else {
        return redacted;
    };
    let Some(end) = after.find("\n---") else {
        return redacted;
    };
    let (front, rest) = (&after[..end + 1], &after[end + 4..]);
    let mut kept = String::new();
    let mut skipping = false;
    for line in front.split_inclusive('\n') {
        let continuation =
            line.starts_with(' ') || line.starts_with('\t') || line.starts_with("- ");
        if skipping && continuation {
            continue;
        }
        skipping = ["tags", "tags_user", "tag_evidence", "tags_computed"]
            .iter()
            .any(|k| line.strip_prefix(k).is_some_and(|r| r.starts_with(':')));
        if !skipping {
            kept.push_str(line);
        }
    }
    format!("---\n{kept}---{rest}")
}

#[derive(Debug, Deserialize)]
struct RawAnswer {
    #[serde(default)]
    tags: Vec<RawTag>,
}

#[derive(Debug, Deserialize)]
struct RawTag {
    tag: String,
    #[serde(default)]
    confidence: f64,
    #[serde(default)]
    evidence: Vec<String>,
    #[serde(default)]
    signals: Option<RomanticSignals>,
}

/// Validate a model answer: known tags, confidence at or above the floor,
/// evidence ids drawn only from `allowed`, and the two-of-three rule for
/// `romantic`. An unparseable answer yields nothing.
pub fn parse_answer(raw: &str, allowed: &BTreeSet<String>, min_confidence: f64) -> Vec<TagFinding> {
    let blob = crate::decision::extract_json_blob(raw).unwrap_or_else(|| raw.trim().to_string());
    let Ok(answer) = serde_json::from_str::<RawAnswer>(&blob) else {
        return Vec::new();
    };
    let shown = |id: &str| allowed.contains(id);
    let mut out: Vec<TagFinding> = Vec::new();
    for t in answer.tags {
        let tag = t.tag.trim().to_string();
        if !tags::is_known_tag(&tag) || t.confidence.is_nan() || t.confidence < min_confidence {
            continue;
        }
        let evidence = if tag == "romantic" {
            match t.signals.as_ref().and_then(|s| s.evidence(&shown)) {
                Some(ids) => ids,
                None => continue,
            }
        } else {
            t.evidence.into_iter().filter(|i| shown(i)).collect()
        };
        if evidence.is_empty() || out.iter().any(|f| f.tag == tag) {
            continue;
        }
        out.push(TagFinding { tag, evidence });
    }
    out
}

/// Reasoner options for the classifier: no tools, no wiki access, pinned model.
pub fn classifier_opts() -> ReasonerOpts {
    ReasonerOpts::pinned(
        crate::providers::ModelTier::Quality,
        include_str!("../../../schema/crm-tags.md"),
    )
}

fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("md.crm-tags.tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

/// One full run: select, classify, validate, merge (when `opts.apply`).
pub async fn run(
    store: &Store,
    reasoner: &dyn Reasoner,
    wiki_root: &Path,
    opts: &TagRunOpts,
    now_ms: i64,
    today: &str,
) -> anyhow::Result<TagRunReport> {
    let due = candidates(store, wiki_root, now_ms, today, opts)?;
    let mut report = TagRunReport {
        dry_run: !opts.apply,
        candidates: due.len(),
        ..Default::default()
    };
    let system = classifier_opts();
    for c in due {
        let Ok(page) = std::fs::read_to_string(&c.path) else {
            report.failed += 1;
            continue;
        };
        let shown = excerpts(store, &c.handles, opts.excerpts)?;
        let (prompt, allowed) = build_prompt(&c.slug, &page, &shown);
        let answer = match reasoner.call(&system, &prompt).await {
            Ok(a) => a,
            Err(e) => {
                // The error comes from the provider, never from page content.
                warn!(slug = %c.slug, error = %e, "crm tags: classifier call failed");
                report.failed += 1;
                continue;
            }
        };
        report.classified += 1;
        let findings = parse_answer(&answer, &allowed, opts.min_confidence);
        let before = PageTags::from_page(&page).tags;
        let added: Vec<String> = tags::public_tags(
            findings
                .iter()
                .map(|f| f.tag.as_str())
                .filter(|t| !before.iter().any(|b| b == t)),
        );
        if opts.apply {
            let path = c.path.clone();
            let today = today.to_string();
            augmentagent_wiki::with_page_lock(&c.path, move || async move {
                // Re-read under the lock: an ingest may have edited the page.
                let fresh = std::fs::read_to_string(&path)?;
                if let Some(next) = tags::apply_findings(&fresh, &findings, &today) {
                    write_atomic(&path, &next)?;
                }
                anyhow::Ok(())
            })
            .await?;
        }
        info!(slug = %c.slug, public_tags_added = ?added, "crm tags: classified");
        if !added.is_empty() {
            report.people.push(PersonTagReport {
                slug: c.slug,
                public_tags_added: added,
            });
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::rusqlite::params;
    use std::sync::Mutex;

    const T0: i64 = 1_764_288_000_000; // 2025-11-28T00:00:00Z

    struct Fixture {
        _dir: tempfile::TempDir,
        store: Store,
        wiki: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let wiki = dir.path().join("wiki");
        std::fs::create_dir_all(wiki.join("people")).unwrap();
        Fixture {
            _dir: dir,
            store,
            wiki,
        }
    }

    fn page(f: &Fixture, slug: &str, front: &str) {
        std::fs::write(
            f.wiki.join(format!("people/{slug}.md")),
            format!("---\nkind: person\n{front}---\n# {slug}\n\n## Relationship\nSynthetic test contact.\n"),
        )
        .unwrap();
    }

    fn handle(f: &Fixture, handle: &str, slug: &str) {
        f.store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO message_people(handle, person_key) VALUES (?1, ?2)",
                    params![handle, slug],
                )
            })
            .unwrap();
    }

    fn dm(f: &Fixture, id: &str, handle: &str, from_me: bool, ts_ms: i64, body: &str) {
        f.store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO emails(messageId, threadId, fromEmail, subject, body, receivedAt, firstSeenAt, platform, kind) \
                     VALUES (?1, 't', ?2, '', ?3, '2025-11-01', 1, 'imessage', 'dm')",
                    params![id, if from_me { "me" } else { handle }, body],
                )?;
                c.execute(
                    "INSERT OR REPLACE INTO message_index(message_id, platform, conv_kind, conversation_id, sender_handle, \
                     counterpart_handle, from_me, ts_ms, has_attachment, extractor_version) \
                     VALUES (?1, 'imessage', 'dm', 'conv', ?2, ?3, ?4, ?5, 0, 1)",
                    params![id, if from_me { "owner" } else { handle }, handle, from_me as i64, ts_ms],
                )
            })
            .unwrap();
    }

    fn busy(f: &Fixture, slug: &str, h: &str, n: usize) {
        handle(f, h, slug);
        for i in 0..n {
            dm(
                f,
                &format!("{slug}-m{i}"),
                h,
                i % 2 == 0,
                T0 - (i as i64 + 1) * 60_000,
                &format!("synthetic {i}"),
            );
        }
    }

    struct Answer {
        reply: String,
        prompts: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl Reasoner for Answer {
        async fn call(&self, opts: &ReasonerOpts, msg: &str) -> anyhow::Result<String> {
            assert!(
                opts.allowed_tools.is_empty() && opts.add_dirs.is_empty(),
                "classifier gets no tools"
            );
            self.prompts.lock().unwrap().push(msg.to_string());
            Ok(self.reply.clone())
        }
    }

    fn answer(v: serde_json::Value) -> Answer {
        Answer {
            reply: v.to_string(),
            prompts: Mutex::new(Vec::new()),
        }
    }

    fn allowed(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn significance_uses_strength_or_recent_volume_and_skips_recent_reviews() {
        let f = fixture();
        page(&f, "busy-person", "");
        busy(&f, "busy-person", "phone:+15555550101", 12);
        page(&f, "scored-person", "strength:\n  score: 41\n");
        busy(&f, "scored-person", "phone:+15555550102", 2);
        page(&f, "quiet-person", "");
        busy(&f, "quiet-person", "phone:+15555550103", 3);
        page(&f, "reviewed-person", "tags_computed: 2025-11-25\n");
        busy(&f, "reviewed-person", "phone:+15555550104", 30);
        page(&f, "moved-person", "status: deprecated\n");
        busy(&f, "moved-person", "phone:+15555550105", 30);
        let opts = TagRunOpts::default();
        let got: Vec<String> = candidates(&f.store, &f.wiki, T0, "2025-11-28", &opts)
            .unwrap()
            .into_iter()
            .map(|c| c.slug)
            .collect();
        assert_eq!(got, ["busy-person", "scored-person"]);
        let forced = TagRunOpts {
            force: true,
            limit: 1,
            ..TagRunOpts::default()
        };
        let got = candidates(&f.store, &f.wiki, T0, "2025-11-28", &forced).unwrap();
        assert_eq!(got.len(), 1, "limit caps the run");
        assert_eq!(got[0].slug, "reviewed-person", "most active first");
    }

    #[test]
    fn excerpts_are_chronological_dm_only_and_carry_ids() {
        let f = fixture();
        busy(&f, "p", "phone:+15555550101", 3);
        let ex = excerpts(&f.store, &["phone:+15555550101".into()], 2).unwrap();
        assert_eq!(
            ex.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["p-m1", "p-m0"]
        );
        let (prompt, ids) = build_prompt(
            "p",
            "---\ntags: [romantic]\ntags_user: [friend]\n---\n# p\n",
            &ex,
        );
        assert!(prompt.contains("[p-m0]") && prompt.contains("[wiki:people/p.md]"));
        assert!(
            !prompt.contains("romantic") && !prompt.contains("tags_user"),
            "{prompt}"
        );
        assert_eq!(ids, allowed(&["p-m0", "p-m1", "wiki:people/p.md"]));
    }

    #[test]
    fn answers_are_held_to_vocabulary_confidence_and_shown_ids() {
        let ids = allowed(&["m1", "m2", "m3"]);
        let raw = serde_json::json!({"tags": [
            {"tag": "friend", "confidence": 0.9, "evidence": ["m1", "made-up"]},
            {"tag": "investor", "confidence": 0.4, "evidence": ["m2"]},
            {"tag": "bestie", "confidence": 0.99, "evidence": ["m2"]},
            {"tag": "coworker", "confidence": 0.95, "evidence": ["made-up"]},
            {"tag": "romantic", "confidence": 0.9, "evidence": ["m3"]}
        ]})
        .to_string();
        let got = parse_answer(&format!("Here you go:\n```json\n{raw}\n```"), &ids, 0.7);
        assert_eq!(
            got,
            vec![TagFinding {
                tag: "friend".into(),
                evidence: vec!["m1".into()]
            }]
        );
        assert!(parse_answer("not json", &ids, 0.7).is_empty());
    }

    #[test]
    fn romantic_follows_the_two_of_three_rule() {
        let ids = allowed(&["m1", "m2", "m3"]);
        let one = serde_json::json!({"tags": [{"tag": "romantic", "confidence": 0.9,
            "signals": {"in_person": ["m1"], "woman": {"basis": "first_name", "evidence": ["m2"]}}}]});
        assert!(
            parse_answer(&one.to_string(), &ids, 0.7).is_empty(),
            "a name is not a signal"
        );
        let two = serde_json::json!({"tags": [{"tag": "romantic", "confidence": 0.9,
            "signals": {"in_person": ["m1"], "flirtation": ["m2", "m3"]}}]});
        assert_eq!(
            parse_answer(&two.to_string(), &ids, 0.7),
            vec![TagFinding {
                tag: "romantic".into(),
                evidence: vec!["m1".into(), "m2".into(), "m3".into()]
            }]
        );
    }

    #[tokio::test]
    async fn run_writes_only_with_apply_and_never_touches_owner_fields() {
        let f = fixture();
        page(
            &f,
            "sam-example",
            "tags_user: [coworker]\ncadence: weekly\ntrust: 4\ntopics: [climbing]\nclose: true\n",
        );
        busy(&f, "sam-example", "phone:+15555550101", 12);
        let reasoner = answer(serde_json::json!({"tags": [
            {"tag": "friend", "confidence": 0.9, "evidence": ["sam-example-m0"]}
        ]}));
        let path = f.wiki.join("people/sam-example.md");
        let before = std::fs::read_to_string(&path).unwrap();

        let dry = run(
            &f.store,
            &reasoner,
            &f.wiki,
            &TagRunOpts::default(),
            T0,
            "2025-11-28",
        )
        .await
        .unwrap();
        assert!(dry.dry_run);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "dry run writes nothing"
        );
        assert_eq!(dry.people[0].public_tags_added, vec!["friend"]);

        let opts = TagRunOpts {
            apply: true,
            ..TagRunOpts::default()
        };
        run(&f.store, &reasoner, &f.wiki, &opts, T0, "2025-11-28")
            .await
            .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        for owner_line in [
            "tags_user: [coworker]\n",
            "cadence: weekly\n",
            "trust: 4\n",
            "topics: [climbing]\n",
            "close: true\n",
        ] {
            assert!(after.contains(owner_line), "{owner_line} changed: {after}");
        }
        let t = PageTags::from_page(&after);
        assert_eq!(t.tags, vec!["friend"]);
        assert_eq!(t.tag_evidence["friend"], vec!["sam-example-m0"]);
        assert_eq!(t.tags_computed.as_deref(), Some("2025-11-28"));
        assert_eq!(
            t.effective(),
            vec!["coworker"],
            "the owner's tags still win"
        );

        // Reviewed today: the next nightly run skips the page entirely.
        let again = run(&f.store, &reasoner, &f.wiki, &opts, T0, "2025-11-28")
            .await
            .unwrap();
        assert_eq!(again.candidates, 0);
    }

    #[tokio::test]
    async fn romantic_reaches_the_page_but_never_the_report_or_logs() {
        use tracing_subscriber::fmt::MakeWriter;
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Buf {
                self.clone()
            }
        }
        // A process-wide subscriber: a thread-scoped one misses events when a
        // parallel test cached the callsite as disabled first.
        static LOGS: std::sync::OnceLock<Buf> = std::sync::OnceLock::new();
        let logs = LOGS
            .get_or_init(|| {
                let buf = Buf::default();
                let subscriber = tracing_subscriber::fmt()
                    .with_writer(buf.clone())
                    .with_max_level(tracing::Level::TRACE)
                    .with_ansi(false)
                    .finish();
                tracing::subscriber::set_global_default(subscriber)
                    .expect("no other global subscriber");
                tracing::callsite::rebuild_interest_cache();
                buf
            })
            .clone();

        let f = fixture();
        page(&f, "alex-example", "");
        busy(&f, "alex-example", "phone:+15555550101", 12);
        let reasoner = answer(serde_json::json!({"tags": [
            {"tag": "friend", "confidence": 0.9, "evidence": ["alex-example-m1"]},
            {"tag": "romantic", "confidence": 0.9, "signals": {
                "in_person": ["alex-example-m2"], "flirtation": ["alex-example-m3"]}}
        ]}));
        let opts = TagRunOpts {
            apply: true,
            ..TagRunOpts::default()
        };
        let report = run(&f.store, &reasoner, &f.wiki, &opts, T0, "2025-11-28")
            .await
            .unwrap();

        let page = std::fs::read_to_string(f.wiki.join("people/alex-example.md")).unwrap();
        let t = PageTags::from_page(&page);
        assert_eq!(
            t.tags,
            vec!["friend", "romantic"],
            "owner-only tags still land on the page"
        );
        assert_eq!(
            t.tag_evidence["romantic"],
            vec!["alex-example-m2", "alex-example-m3"]
        );

        let printed = serde_json::to_string(&report).unwrap();
        assert!(printed.contains("friend"));
        assert!(!printed.contains("romantic"), "{printed}");
        let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("alex-example"),
            "the run does log: {logged}"
        );
        assert!(
            !logged.contains("romantic") && !logged.contains("alex-example-m2"),
            "{logged}"
        );
    }
}
