//! Claims shared with the other agents that work this repository's issues.
//!
//! CI-Agent and QA-Agent file and fix issues here too. They agree on one
//! convention, and autoship follows it in both directions:
//!
//! - `ci-agent` / `ci-agent-fixing` belong to CI-Agent. Autoship never takes them.
//!   That covers its pull requests too: one that carries the label, sits on a
//!   `ci-agent/` head branch or closes such an issue is never adopted, resumed
//!   or swept. [`routed_away`] is the one check for this and `autoship-manual`.
//! - `qa-agent` issues are QA-Agent's. Autoship takes one only when it also
//!   carries the explicit opt-in label `autoship`.
//! - An issue assigned to anyone but the autoship account is taken.
//! - An issue that an open PR, from a branch autoship did not create, closes
//!   with a closing keyword (`fixes #N`, `Closes owner/repo#N`, …) is taken.
//! - While autoship works an issue it carries `autoship-working`, so the other
//!   agents can see it. The label mirrors the durable workflow: a sweep adds
//!   it to active workflows and removes it once a workflow is merged,
//!   retired, closed or held for a person. A crash therefore cannot leave it
//!   on an issue for good.
//!
//! The skips are selection decisions, made before any workflow, ledger row or
//! model call exists, so they never count as attempts or failures.
use super::*;
use std::collections::BTreeSet;

/// Shown on an issue while autoship works it.
pub(super) const WORKING_LABEL: &str = "autoship-working";
const WORKING_LABEL_COLOR: &str = "1D76DB";
const WORKING_LABEL_DESCRIPTION: &str = "Autoship is working on this issue";
/// The explicit opt-in that lets autoship take a QA-Agent issue.
pub(super) const OPT_IN_LABEL: &str = "autoship";
const CI_AGENT_LABELS: &[&str] = &["ci-agent", "ci-agent-fixing"];
/// Head branches CI-Agent pushes its own fixes to.
const CI_AGENT_BRANCH_PREFIX: &str = "ci-agent/";
const QA_AGENT_LABEL: &str = "qa-agent";
/// Same-repository head branches autoship creates itself.
const AUTOSHIP_BRANCH_PREFIXES: &[&str] =
    &[BRANCH_PREFIX, "agent-fix/", "agent-baseline/", "autoship-"];
const CLOSING_KEYWORDS: &[&str] = &[
    "closes", "closed", "close", "fixes", "fixed", "fix", "resolves", "resolved", "resolve",
];

fn labelled(row: &serde_json::Value, label: &str) -> bool {
    row.get("labels")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|labels| {
            labels.iter().any(|l| {
                l.get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case(label))
            })
        })
}

/// Why automatic routing leaves an issue or PR alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RoutedAway {
    /// `autoship-manual`: a person's work. The stale PR sweep may hand it back.
    Manual,
    /// CI-Agent's own issue or PR. Nothing in autoship hands it over.
    CiAgent,
}

/// Is this issue or PR row routed away from autoship, and why? A PR row is
/// CI-Agent's by its head branch (`headRefName`) as well, so taking the label
/// off its PR does not hand the PR over. CI-Agent wins over manual.
pub(super) fn routed_away(row: &serde_json::Value) -> Option<RoutedAway> {
    let branch = row.get("headRefName").and_then(serde_json::Value::as_str);
    if CI_AGENT_LABELS.iter().any(|label| labelled(row, label))
        || branch.is_some_and(|branch| branch.starts_with(CI_AGENT_BRANCH_PREFIX))
    {
        return Some(RoutedAway::CiAgent);
    }
    labelled(row, MANUAL_ENGINEERING_LABEL).then_some(RoutedAway::Manual)
}

/// Why another agent's label keeps autoship off this issue row, if it does.
pub(super) fn label_skip(row: &serde_json::Value) -> Option<&'static str> {
    if routed_away(row) == Some(RoutedAway::CiAgent) {
        return Some("skip: CI-Agent owns this issue (ci-agent label)");
    }
    if labelled(row, QA_AGENT_LABEL) && !labelled(row, OPT_IN_LABEL) {
        return Some("skip: QA-Agent issue without the `autoship` opt-in label");
    }
    None
}

/// Assignees of an issue row other than the autoship account. With the
/// account unknown every assignee counts: a lookup failure must not let
/// autoship take someone's issue.
pub(super) fn foreign_assignees(row: &serde_json::Value, autoship: Option<&str>) -> Vec<String> {
    let mut logins: Vec<&str> = row
        .get("assignees")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("login").and_then(serde_json::Value::as_str))
        .collect();
    if let Some(login) = row
        .pointer("/assignee/login")
        .and_then(serde_json::Value::as_str)
    {
        if !logins.iter().any(|l| l.eq_ignore_ascii_case(login)) {
            logins.push(login);
        }
    }
    logins
        .into_iter()
        .filter(|login| !login.trim().is_empty())
        .filter(|login| autoship.is_none_or(|me| !me.eq_ignore_ascii_case(login)))
        .map(str::to_string)
        .collect()
}

/// Open issues in a REST or `gh` issue inventory assigned to someone else.
pub(super) fn foreign_assigned(
    issues: &serde_json::Value,
    autoship: Option<&str>,
) -> std::collections::BTreeMap<u64, Vec<String>> {
    issues
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row.get("pull_request").is_none())
        .filter_map(|row| {
            let number = row.get("number").and_then(serde_json::Value::as_u64)?;
            let who = foreign_assignees(row, autoship);
            (!who.is_empty()).then_some((number, who))
        })
        .collect()
}

/// Does `text` close `issue` of `repository` with a GitHub closing keyword?
/// Matches `#N`, `owner/repo#N` and the issue URL, case-insensitively.
pub(super) fn closes_issue(text: &str, repository: &str, issue: u64) -> bool {
    let lower = text.to_ascii_lowercase();
    let repository = repository.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for start in 0..bytes.len() {
        if start > 0 && word(bytes[start - 1]) {
            continue;
        }
        let Some(keyword) = CLOSING_KEYWORDS
            .iter()
            .find(|k| bytes[start..].starts_with(k.as_bytes()))
        else {
            continue;
        };
        let mut at = start + keyword.len();
        if bytes.get(at) == Some(&b':') {
            at += 1;
        }
        let spaced = at;
        while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        if at > spaced && referenced_issue(&bytes[at..], &repository) == Some(issue) {
            return true;
        }
    }
    false
}

/// The issue number a reference at the start of `rest` names in `repository`
/// (lowercase): `#N`, `owner/repo#N` or `https://github.com/owner/repo/issues/N`.
fn referenced_issue(rest: &[u8], repository: &str) -> Option<u64> {
    let digits = if let Some(after) = rest.strip_prefix(b"#") {
        after
    } else if let Some(url) = rest.strip_prefix(b"https://github.com/") {
        url.strip_prefix(repository.as_bytes())?
            .strip_prefix(b"/issues/")?
    } else {
        rest.strip_prefix(repository.as_bytes())?
            .strip_prefix(b"#")?
    };
    let len = digits.iter().take_while(|b| b.is_ascii_digit()).count();
    if len == 0
        || digits
            .get(len)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    std::str::from_utf8(&digits[..len]).ok()?.parse().ok()
}

/// Open PRs, from branches autoship did not create, that close `issue`.
/// `own_pr` is the PR this issue's own workflow owns, which is never a claim
/// against itself. A malformed inventory is an error, never an empty answer.
pub(super) fn closing_pr_claims(
    prs: &serde_json::Value,
    repository: &str,
    issue: u64,
    own_pr: Option<u64>,
) -> Result<BTreeSet<u64>> {
    let mut found = BTreeSet::new();
    for row in prs
        .as_array()
        .context("open PR inventory is not an array")?
    {
        let number = row
            .get("number")
            .and_then(serde_json::Value::as_u64)
            .filter(|n| *n > 0)
            .context("open PR inventory lacks a PR number")?;
        if own_pr == Some(number) {
            continue;
        }
        let branch = row
            .get("headRefName")
            .and_then(serde_json::Value::as_str)
            .context("open PR lacks its head branch")?;
        // An unknown repository is treated as a fork: it cannot be ours.
        let fork = row
            .get("isCrossRepository")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        if !fork
            && AUTOSHIP_BRANCH_PREFIXES
                .iter()
                .any(|prefix| branch.starts_with(prefix))
        {
            continue;
        }
        let text = |key: &str| -> Result<&str> {
            match row.get(key) {
                None | Some(serde_json::Value::Null) => Ok(""),
                Some(value) => value.as_str().context("open PR text malformed"),
            }
        };
        if closes_issue(
            &format!("{}\n{}", text("title")?, text("body")?),
            repository,
            issue,
        ) {
            found.insert(number);
        }
    }
    Ok(found)
}

/// [`closing_pr_claims`] over the tick's shared open-PR listing.
pub(super) async fn claimed_by_pr(
    root: &Path,
    repository: &str,
    issue: u64,
    own_pr: Option<u64>,
) -> Result<BTreeSet<u64>> {
    let raw = complete_repository_inventory(
        root,
        "pr",
        Some(repository),
        "number,headRefName,isCrossRepository,title,body",
    )
    .await?;
    closing_pr_claims(
        &serde_json::from_str(&raw).context("open PR inventory malformed")?,
        repository,
        issue,
        own_pr,
    )
}

static AUTOSHIP_LOGIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The GitHub account autoship acts as (the `gh` login), cached once known.
/// The one lookup of the controller identity: every caller shares it, so the
/// viewer query runs at most once per process after a success. A failure is
/// not cached. `None` when it cannot be read; claim callers then treat every
/// assignee as foreign. GraphQL `viewer`, unlike REST `/user`, also answers
/// for a GitHub App installation token (as `<slug>[bot]`).
pub(super) async fn autoship_login(root: &Path) -> Option<String> {
    if let Some(login) = AUTOSHIP_LOGIN.get() {
        return Some(login.clone());
    }
    let (ok, out, _) = run(
        &gh_bin(),
        &[
            "api",
            "graphql",
            "-f",
            "query=query AutoshipViewer { viewer { login } }",
        ],
        root,
    )
    .await
    .ok()?;
    let identity: serde_json::Value = serde_json::from_str(&out).ok()?;
    let login = identity.pointer("/data/viewer/login")?.as_str()?.trim();
    if !ok
        || login.is_empty()
        || !login
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'[' || c == b']')
    {
        return None;
    }
    Some(AUTOSHIP_LOGIN.get_or_init(|| login.to_string()).clone())
}

// ---------------------------------------------------------------------------
// `autoship-working`
// ---------------------------------------------------------------------------

/// Is autoship working this workflow, as far as other agents should know?
/// Merged, retired, held for a person and parked on an issue edit are not.
/// A review hold that resumes on its own still is.
pub(super) fn working(checkpoint: &crate::autoship_workflow::Checkpoint) -> bool {
    use crate::autoship_workflow::Stage;
    match checkpoint.stage {
        Stage::Merged | Stage::Retired => false,
        Stage::Held => {
            crate::autoship_workflow::is_review_hold_reason(&checkpoint.next.reason)
                && checkpoint.next.action == "resume_preserved_work"
        }
        _ => !crate::autoship_workflow::awaits_initial_input(checkpoint),
    }
}

/// Issue workflows of `repository` in the store: the working ones, and the
/// ones whose checkpoint could not be read (left alone by the sweep).
pub(super) fn issue_workflows(
    path: &Path,
    repository: &str,
) -> Result<(BTreeSet<u64>, BTreeSet<u64>)> {
    let (mut active, mut unknown) = (BTreeSet::new(), BTreeSet::new());
    if !path.exists() {
        return Ok((active, unknown));
    }
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let prefix = format!("{}#", repository.to_ascii_lowercase());
    let mut query = conn.prepare("SELECT id, checkpoint FROM workflow WHERE instr(id, ?1) = 1")?;
    let rows = query
        .query_map([&prefix], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, checkpoint) in rows {
        let Some(number) = id
            .strip_prefix(&prefix)
            .and_then(|n| n.parse::<u64>().ok())
            .filter(|n| *n > 0)
        else {
            continue;
        };
        match serde_json::from_str::<crate::autoship_workflow::Checkpoint>(&checkpoint) {
            Ok(checkpoint) if working(&checkpoint) => {
                active.insert(number);
            }
            Ok(_) => {}
            Err(_) => {
                unknown.insert(number);
            }
        }
    }
    Ok((active, unknown))
}

/// Issues autoship has put the label on and not yet seen it come off.
/// Recorded before each add, so a crash between the two leaves the issue to
/// the next sweep rather than labelled for good.
fn record_path(path: &Path) -> std::path::PathBuf {
    path.with_file_name("autopr-working-labels.json")
}
fn load_record(file: &Path) -> BTreeSet<u64> {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}
fn save_record(file: &Path, record: &BTreeSet<u64>) -> Result<()> {
    let dir = file
        .parent()
        .context("working-label record has no directory")?;
    std::fs::create_dir_all(dir)?;
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    use std::io::Write;
    staged.write_all(&serde_json::to_vec(record)?)?;
    staged.as_file().sync_all()?;
    staged.persist(file).map_err(|error| error.error)?;
    Ok(())
}
static RECORD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn update_record(path: &Path, change: impl FnOnce(&mut BTreeSet<u64>)) -> Result<()> {
    let _guard = RECORD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let file = record_path(path);
    let mut record = load_record(&file);
    change(&mut record);
    save_record(&file, &record)
}

/// The GitHub side of the label, injectable for tests.
#[async_trait::async_trait]
pub(super) trait Github: Sync {
    async fn issues(&self) -> Option<gh_budget::OpenIssues>;
    /// Create the label; one that already exists is success.
    async fn ensure_label(&self) -> Result<()>;
    async fn add(&self, issue: u64) -> Result<()>;
    async fn remove(&self, issue: u64) -> Result<()>;
}

/// `gh label create` failing only because the label exists is success.
pub(super) fn label_create_ok(ok: bool, stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    ok || stderr.contains("already exists") || stderr.contains("already_exists")
}

struct Production<'a> {
    root: &'a Path,
    repository: &'a str,
}
static LABEL_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[async_trait::async_trait]
impl Github for Production<'_> {
    async fn issues(&self) -> Option<gh_budget::OpenIssues> {
        gh_budget::OpenIssues::read(self.root, self.repository).await
    }
    async fn ensure_label(&self) -> Result<()> {
        if LABEL_READY.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let (ok, _, error) = run(
            &gh_bin(),
            &[
                "label",
                "create",
                WORKING_LABEL,
                "--repo",
                self.repository,
                "--color",
                WORKING_LABEL_COLOR,
                "--description",
                WORKING_LABEL_DESCRIPTION,
            ],
            self.root,
        )
        .await?;
        anyhow::ensure!(
            label_create_ok(ok, &error),
            "creating `{WORKING_LABEL}` failed: {}",
            truncate(&error, 300)
        );
        LABEL_READY.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    async fn add(&self, issue: u64) -> Result<()> {
        let (ok, _, error) = run(
            &gh_bin(),
            &[
                "issue",
                "edit",
                &issue.to_string(),
                "--repo",
                self.repository,
                "--add-label",
                WORKING_LABEL,
            ],
            self.root,
        )
        .await?;
        anyhow::ensure!(
            ok,
            "adding `{WORKING_LABEL}` to #{issue} failed: {}",
            truncate(&error, 300)
        );
        Ok(())
    }
    async fn remove(&self, issue: u64) -> Result<()> {
        let (ok, _, error) = run(
            &gh_bin(),
            &[
                "issue",
                "edit",
                &issue.to_string(),
                "--repo",
                self.repository,
                "--remove-label",
                WORKING_LABEL,
            ],
            self.root,
        )
        .await?;
        anyhow::ensure!(
            ok,
            "removing `{WORKING_LABEL}` from #{issue} failed: {}",
            truncate(&error, 300)
        );
        Ok(())
    }
}

/// GitHub writes per pass; the rest wait for the next one.
const PER_PASS: usize = 10;
/// Minimum time between sweeps.
const INTERVAL_MS: i64 = 4 * 60 * 1000;
static LAST_PASS: std::sync::Mutex<i64> = std::sync::Mutex::new(i64::MIN);

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Pass {
    pub added: Vec<u64>,
    pub removed: Vec<u64>,
}

/// Bring the label in line with the store: on every open issue autoship is
/// working, on no other. Idempotent; a pass with nothing to change writes
/// nothing.
pub(super) async fn pass_with(path: &Path, repository: &str, github: &impl Github) -> Result<Pass> {
    pass_protecting(path, repository, 0, github).await
}

/// [`pass_with`], never removing the label from `protect`: the issue this
/// process is running right now, whose workflow may not be registered yet.
async fn pass_protecting(
    path: &Path,
    repository: &str,
    protect: u64,
    github: &impl Github,
) -> Result<Pass> {
    let mut pass = Pass::default();
    let (active, unknown) = issue_workflows(path, repository)?;
    // Without the listing nothing is decided.
    let Some(issues) = github.issues().await else {
        return Ok(pass);
    };
    let record = {
        let _guard = RECORD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        load_record(&record_path(path))
    };
    let shown = |n: u64| {
        issues
            .get(n)
            .is_some_and(|row| labelled(row, WORKING_LABEL))
    };
    let open = |n: u64| issues.is_open(n);
    let working = |n: u64| active.contains(&n) && open(n);
    // Shown on an issue autoship no longer works, or recorded on one that closed.
    let remove: BTreeSet<u64> = issues
        .numbers()
        .filter(|n| shown(*n))
        .chain(record.iter().copied().filter(|n| !open(*n)))
        .filter(|n| !working(*n) && !unknown.contains(n) && *n != protect)
        .collect();
    let add: Vec<u64> = active
        .iter()
        .copied()
        .filter(|n| open(*n) && !shown(*n) && !unknown.contains(n))
        .collect();
    let mut budget = PER_PASS;
    for issue in remove {
        if budget == 0 {
            break;
        }
        budget -= 1;
        match github.remove(issue).await {
            Ok(()) => {
                update_record(path, |r| {
                    r.remove(&issue);
                })?;
                info!(
                    issue,
                    "`{WORKING_LABEL}` removed: autoship is no longer working this issue"
                );
                pass.removed.push(issue);
            }
            Err(error) => warn!(issue, "`{WORKING_LABEL}` removal deferred: {error:#}"),
        }
    }
    for issue in add.into_iter().take(budget) {
        match mark_with(path, issue, github).await {
            Ok(()) => {
                info!(
                    issue,
                    "`{WORKING_LABEL}` added: autoship is working this issue"
                );
                pass.added.push(issue);
            }
            Err(error) => warn!(issue, "`{WORKING_LABEL}` add deferred: {error:#}"),
        }
    }
    // Recorded, open, unlabelled and idle: nothing is left to undo.
    update_record(path, |r| {
        r.retain(|n| !(open(*n) && !shown(*n) && !active.contains(n) && !pass.added.contains(n)))
    })?;
    Ok(pass)
}

/// Label an issue autoship just selected, before any work starts. Best
/// effort: the sweep repairs a failure either way.
pub(super) async fn mark(root: &Path, repository: &str, issue: u64) {
    if let Err(error) = mark_with(&workflow::path(), issue, &Production { root, repository }).await
    {
        warn!(
            issue,
            "`{WORKING_LABEL}` not added yet; the sweep retries: {error:#}"
        );
    }
}

pub(super) async fn mark_with(path: &Path, issue: u64, github: &impl Github) -> Result<()> {
    github.ensure_label().await?;
    update_record(path, |r| {
        r.insert(issue);
    })?;
    github.add(issue).await
}

/// Run from the worker's sweep tick, at most every [`INTERVAL_MS`].
pub(super) async fn sweep(root: &Path, path: &Path) -> Result<Pass> {
    let now = chrono::Utc::now().timestamp_millis();
    {
        let mut last = LAST_PASS.lock().unwrap_or_else(|e| e.into_inner());
        if now.saturating_sub(*last) < INTERVAL_MS {
            return Ok(Pass::default());
        }
        *last = now;
    }
    let repository = workflow::canonical_repository(root).await?;
    let current = CURRENT_ISSUE.load(std::sync::atomic::Ordering::Relaxed);
    pass_protecting(
        path,
        &repository,
        current,
        &Production {
            root,
            repository: &repository,
        },
    )
    .await
}

#[cfg(test)]
#[path = "self_improve_agent_claims_tests.rs"]
mod tests;
