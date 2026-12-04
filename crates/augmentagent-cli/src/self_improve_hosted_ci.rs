//! Controller-owned hosted CI evidence. Local storage and VM admission are not
//! prerequisites for publication or reading GitHub's merge decision.
use super::*;
use serde::Deserialize;
use serde_json::Value;

const READER: &str = include_str!("../../../scripts/autoship-hosted-ci.py");
const CONTRACT: &str = include_str!("../../../scripts/ci-contract.json");
const RUNNER: &[u8] = include_bytes!("../../../scripts/ci-contract.py");
const APT_INSTALLER: &[u8] = include_bytes!("../../../scripts/ci-apt-install.py");
const PINNED_TOOLS: &[u8] = include_bytes!("../../../scripts/ci-pinned-tools.py");

#[derive(Debug)]
pub(super) struct AwaitingHostedCi;
impl std::fmt::Display for AwaitingHostedCi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("publication permitted; exact pushed-head GitHub Actions verification pending")
    }
}
impl std::error::Error for AwaitingHostedCi {}

#[derive(Debug, Deserialize)]
pub(super) struct Evidence {
    pub state: String,
    #[serde(default)]
    pub head: String,
    #[serde(default)]
    pub failures: Vec<Value>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub receipts: Vec<Value>,
    /// Ratebudget: immutable reads the reader made (see `Cache` in the
    /// reader). Kept in the [`EvidenceStore`] for later observations.
    #[serde(default)]
    pub cache_updates: serde_json::Map<String, Value>,
    /// #2909: a run of this commit is unfinished, so its verdict can still
    /// change without a new run.
    #[serde(default)]
    pub active: bool,
    /// #2929: the PR base this was read at, the requests the reader made,
    /// and whether it returned a held verdict instead of reading again.
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub calls: u64,
    #[serde(default)]
    pub reused: bool,
}

impl Evidence {
    /// Evidence that was not read: deferred, never a verdict.
    pub(super) fn deferred(reason: &str) -> Self {
        Self { state: "unknown".into(), head: String::new(), failures: Vec::new(),
            reason: reason.into(), receipts: Vec::new(), cache_updates: Default::default(), active: false,
            base: String::new(), calls: 0, reused: false }
    }
}

/// Ratebudget: answers to reads that cannot change, handed back to the
/// reader on every observation. Keys bind the repository and an exact commit
/// SHA, git blob or completed run attempt, so an entry never goes stale; the
/// bounds only limit memory and disk. The reader still compares every policy
/// hash.
///
/// #2929: the answers are also kept on disk in the worker's state directory
/// (`autopr-hosted-ci-cache.json`). A deploy restarts the worker several
/// times an hour and each restart used to pay the whole first read again.
/// Nothing invalidates an entry but its age and the size bounds; a missing,
/// corrupt or other-version file is an empty cache. Only a worker tick
/// writes the file; a one-shot command keeps its answers in memory.
pub(super) struct EvidenceStore {
    path: Option<PathBuf>,
    /// Key to (when stored, answer).
    entries: std::collections::HashMap<String, (i64, Value)>,
    /// Unfinished PR verdicts standing inside their backoff, per `gh`
    /// binary, repository and PR. Memory only.
    held: std::collections::HashMap<(String, String, u64), HeldPr>,
}

struct HeldPr {
    head: String,
    base: String,
    result: Value,
    delay: std::time::Duration,
    retry_at: std::time::Instant,
}

const STORE_VERSION: u64 = 1;
const STORE_BOUND: usize = 8_192;
const STORE_MAX_BYTES: usize = 8 * 1024 * 1024;
const STORE_MAX_AGE_MS: i64 = 14 * 24 * 60 * 60 * 1_000;
const STORE_FILE_ENV: &str = "AUGMENTAGENT_AUTOPR_HOSTED_CI_CACHE_FILE";
/// #2929: an unfinished PR verdict stands this long after a read, doubling
/// while nothing about it changes. Inside the wait only the PR's identity
/// (head and base) is read; a moved head or base is read in full at once.
const PR_BACKOFF_START: std::time::Duration = std::time::Duration::from_secs(30);
/// The wait stops doubling at this many times its first step (240 s).
const PR_BACKOFF_CAP_STEPS: u32 = 8;
/// Seconds for the first step; `0` reads every PR in full every time.
const PR_BACKOFF_ENV: &str = "AUGMENTAGENT_AUTOPR_PR_EVIDENCE_BACKOFF_SECS";

fn pr_backoff() -> std::time::Duration {
    match std::env::var(PR_BACKOFF_ENV).ok().and_then(|v| v.trim().parse().ok()) {
        Some(seconds) => std::time::Duration::from_secs(seconds),
        // Scripted fixtures change a PR's checks between two reads made
        // back to back; unit tests opt in to the wait explicitly.
        None if cfg!(test) => std::time::Duration::ZERO,
        None => PR_BACKOFF_START,
    }
}
const HELD_BOUND: usize = 1_024;

impl EvidenceStore {
    pub(super) fn open(path: Option<PathBuf>, now_ms: i64) -> Self {
        let mut store = Self { path, entries: Default::default(), held: Default::default() };
        let stored = store.path.as_ref().and_then(|path| std::fs::read(path).ok())
            .filter(|bytes| bytes.len() <= 2 * STORE_MAX_BYTES)
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .filter(|file| file["version"] == STORE_VERSION);
        if let Some(Value::Object(entries)) = stored.map(|mut file| file["entries"].take()) {
            store.entries = entries.into_iter().filter_map(|(key, row)| {
                let at = row.get(0)?.as_i64()?;
                Some((key, (at, row.get(1)?.clone())))
            }).collect();
        }
        store.prune(now_ms);
        store
    }
    fn snapshot(&self) -> serde_json::Map<String, Value> {
        self.entries.iter().map(|(key, (_, value))| (key.clone(), value.clone())).collect()
    }
    fn drop_oldest(&mut self, keep: usize) {
        let mut ages = self.entries.iter().map(|(key, (at, _))| (*at, key.clone())).collect::<Vec<_>>();
        ages.sort_unstable_by(|a, b| b.cmp(a));
        for (_, key) in ages.into_iter().skip(keep) {
            self.entries.remove(&key);
        }
    }
    fn prune(&mut self, now_ms: i64) {
        self.entries.retain(|_, (at, _)| *at <= now_ms && now_ms - *at < STORE_MAX_AGE_MS);
        if self.entries.len() > STORE_BOUND {
            self.drop_oldest(STORE_BOUND * 3 / 4);
        }
    }
    fn remember(&mut self, updates: &serde_json::Map<String, Value>, now_ms: i64, persist: bool) {
        if updates.is_empty() { return; }
        self.entries.extend(updates.iter().map(|(key, value)| (key.clone(), (now_ms, value.clone()))));
        self.prune(now_ms);
        if persist { self.save(); }
    }
    fn save(&mut self) {
        let Some(path) = self.path.clone() else { return };
        let body = loop {
            let entries = self.entries.iter().map(|(key, (at, value))| (key.clone(), serde_json::json!([at, value])))
                .collect::<serde_json::Map<_, _>>();
            let body = serde_json::json!({"version": STORE_VERSION, "entries": entries}).to_string();
            if body.len() <= STORE_MAX_BYTES || self.entries.is_empty() { break body; }
            self.drop_oldest(self.entries.len() * 3 / 4);
        };
        if let Err(error) = write_private(&path, body.as_bytes()) {
            warn!("hosted CI evidence cache not saved: {error:#}");
        }
    }
    fn held(&self, gh: &str, repository: &str, pr: u64, now: std::time::Instant) -> Option<Value> {
        let held = self.held.get(&(gh.to_owned(), repository.to_owned(), pr)).filter(|held| now < held.retry_at)?;
        Some(serde_json::json!({"head": held.head, "base": held.base, "result": held.result}))
    }
    /// Keep an unfinished PR verdict for its backoff; a green or unknown one
    /// is never kept, so the next question is always answered by a read.
    fn note_pr(&mut self, reading: &Reading<'_>, pr: u64, evidence: &Evidence, mut result: Value) {
        if evidence.reused { return; }
        let (now, start) = (reading.now, reading.backoff);
        let key = (reading.gh.to_owned(), reading.repository.to_owned(), pr);
        if start.is_zero() || !matches!(evidence.state.as_str(), "pending" | "failed") || evidence.base.is_empty() {
            self.held.remove(&key);
            return;
        }
        if let Some(fields) = result.as_object_mut() {
            fields.remove("cache_updates");
            fields.remove("calls");
        }
        let delay = match self.held.get(&key) {
            Some(held) if held.result == result => (held.delay * 2).min(start * PR_BACKOFF_CAP_STEPS),
            _ => start,
        };
        if self.held.len() >= HELD_BOUND { self.held.clear(); }
        self.held.insert(key, HeldPr { head: evidence.head.clone(), base: evidence.base.clone(), result, delay, retry_at: now + delay });
    }
}

fn write_private(path: &Path, body: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
    let staged = path.with_extension("tmp");
    let _ = std::fs::remove_file(&staged);
    let written = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&staged)
        .and_then(|mut file| file.write_all(body))
        .and_then(|()| std::fs::rename(&staged, path));
    if written.is_err() { let _ = std::fs::remove_file(&staged); }
    Ok(written?)
}

fn store_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var(STORE_FILE_ENV) {
        if !path.trim().is_empty() { return Some(PathBuf::from(path)); }
    }
    // Unit tests never write into the developer's state directory.
    if cfg!(test) { return None; }
    augmentagent_channel_core::state_dir::state_dir().map(|dir| dir.join("autopr-hosted-ci-cache.json"))
}

fn worker_store() -> &'static std::sync::Mutex<EvidenceStore> {
    static STORE: std::sync::OnceLock<std::sync::Mutex<EvidenceStore>> = std::sync::OnceLock::new();
    STORE.get_or_init(|| std::sync::Mutex::new(EvidenceStore::open(store_path(), chrono::Utc::now().timestamp_millis())))
}

/// One evidence read: where it goes, what it may spend, and what it keeps.
struct Reading<'a> {
    gh: &'a str,
    /// Canonical name: cache keys and identity checks.
    repository: &'a str,
    /// The name requests are addressed to.
    api: &'a str,
    remaining: Option<u64>,
    /// The controller's checkout: policy files at a commit it has (or can
    /// fetch) are read from git instead of the contents API.
    root: Option<&'a Path>,
    store: &'a std::sync::Mutex<EvidenceStore>,
    now: std::time::Instant,
    /// First step of the PR backoff; zero never holds a verdict.
    backoff: std::time::Duration,
    /// Whether new answers may be written to the state directory.
    persist: bool,
}

/// An optional observation (CI repair diagnosis, integration wait): stands
/// down inside the merge reserve and reports deferred evidence instead.
pub(super) async fn observe_optional(root: &Path, pr: u64) -> Result<Evidence> {
    let remaining = gh_budget::remaining(root).await;
    match gh_budget::unless_reserved(remaining, "hosted CI diagnosis", || observe(root, Some(pr), None)).await {
        Some(evidence) => evidence,
        None => Ok(Evidence::deferred(gh_budget::RESERVED)),
    }
}

/// This is a publication preflight, never a passing CI receipt. No candidate
/// process or local build is launched. The merge gate observes hosted evidence.
pub(super) async fn preflight(
    root: &Path,
    audit: &Arc<augmentagent_channel_core::AuditLogger>,
) -> Result<()> {
    audit.dispatch_allowed()?;
    let tree = shared_ci::git(root, &["write-tree"]).await?;
    let tree = tree.trim();
    if let Err(error)=policy_check(root,tree).await {
        if let Some(dependency)=inherited_policy_drift(root,tree,"HEAD").await? {
            audit.record_controller(serde_json::json!({"kind":"hosted_ci_main_reconciliation_required",
                "index_tree":tree,"main":dependency.main,"shipping_authority":false}))?;
            return Err(dependency.into());
        }
        if main_outpaces_controller(root).await {
            return Err(error.context(CONTROLLER_ROLLOUT_PENDING));
        }
        return Err(error);
    }
    audit.record_controller(
        serde_json::json!({"kind":"hosted_ci_pending_publication", "index_tree":tree.trim(),
        "backend":"github-actions", "shipping_authority":false}),
    )?;
    Err(AwaitingHostedCi.into())
}

/// #2572: origin/main itself fails this controller's reviewed CI policy, so
/// no candidate can pass until the controller (the autoship pin) is rolled.
/// `infra_failure_reason` reads this as a bounded wait, never a repair round.
pub(super) const CONTROLLER_ROLLOUT_PENDING: &str =
    "controller rollout pending: origin/main no longer matches this controller's reviewed CI policy; move the autoship pin";

async fn main_outpaces_controller(root: &Path) -> bool {
    match shared_ci::git(root, &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"]).await {
        Ok(main) => policy_check(root, main.trim()).await.is_err(),
        Err(_) => false,
    }
}

#[derive(Debug, Clone)]
pub(super) struct MainPolicyReconciliation {
    pub main: String,
}
impl std::fmt::Display for MainPolicyReconciliation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "retained candidate requires reviewed-main reconciliation to {}",
            self.main
        )
    }
}
impl std::error::Error for MainPolicyReconciliation {}

async fn policy_check(root: &Path, tree: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    let contract: Value = serde_json::from_str(CONTRACT)?;
    let workflows = contract["workflows"]
        .as_object()
        .context("invalid workflow inventory")?;
    let actual = shared_ci::git(
        root,
        &["ls-tree", "-r", "--name-only", tree, ".github/workflows"],
    )
    .await?;
    let expected: std::collections::BTreeSet<_> = workflows.keys().map(String::as_str).collect();
    let actual: std::collections::BTreeSet<_> = actual.lines().collect();
    // The inventory is compared against the contract compiled into the running
    // controller, so once `main`'s set of workflows and the deployed binary
    // disagree every candidate on top of `main` is refused here, whatever it
    // changed. A branch whose `.github/workflows` and `scripts/ci-contract.json`
    // match `main` byte for byte is never the cause: the remedy is rolling out
    // a controller built from the reviewed `main`, not editing the candidate.
    anyhow::ensure!(
        actual == expected,
        "hosted CI workflow inventory changed; reviewed controller rollout required"
    );
    for (path, row) in workflows {
        let bytes = shared_ci::git(root, &["show", &format!("{tree}:{path}")]).await?;
        anyhow::ensure!(
            row["sha256"] == format!("{:x}", Sha256::digest(bytes.as_bytes())),
            "hosted CI workflow changed; reviewed controller rollout required: {path}"
        );
    }
    for (path, expected) in [
        ("scripts/ci-contract.py", RUNNER),
        ("scripts/ci-contract.json", CONTRACT.as_bytes()),
        ("scripts/ci-apt-install.py", APT_INSTALLER),
        ("scripts/ci-pinned-tools.py", PINNED_TOOLS),
    ] {
        let bytes = shared_ci::git(root, &["show", &format!("{tree}:{path}")]).await?;
        anyhow::ensure!(
            bytes.as_bytes() == expected,
            "hosted CI command policy changed; reviewed controller rollout required: {path}"
        );
    }
    Ok(())
}

/// A dependency only: never authorizes publication or accepts candidate pins.
/// Compare immutable Git objects, including inventory and modes, against the
/// actual merge base. Main must independently match the controller's pins.
pub(super) async fn inherited_policy_drift(
    root: &Path,
    tree: &str,
    head: &str,
) -> Result<Option<MainPolicyReconciliation>> {
    let main = match shared_ci::git(
        root,
        &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
    )
    .await
    {
        Ok(main) => main.trim().to_owned(),
        Err(_) => return Ok(None),
    };
    if policy_check(root, &main).await.is_err() {
        return Ok(None);
    }
    let base = match shared_ci::git(root, &["merge-base", &main, head]).await {
        Ok(base) => base.trim().to_owned(),
        Err(_) => return Ok(None),
    };
    let entries = |revision: &str| {
        vec![
            "ls-tree".to_owned(),
            "-r".into(),
            revision.to_owned(),
            "--".into(),
            ".github/workflows".into(),
            "scripts/ci-contract.py".into(),
            "scripts/ci-contract.json".into(),
            "scripts/ci-apt-install.py".into(),
            "scripts/ci-pinned-tools.py".into(),
        ]
    };
    let candidate = entries(tree);
    let baseline = entries(&base);
    let candidate = shared_ci::git(
        root,
        &candidate.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await?;
    let baseline = shared_ci::git(
        root,
        &baseline.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await?;
    Ok(
        (candidate == baseline && policy_check(root, tree).await.is_err())
            .then_some(MainPolicyReconciliation { main }),
    )
}

pub(super) async fn observe(root: &Path, pr: Option<u64>, head: Option<&str>) -> Result<Evidence> {
    let repository = workflow::canonical_repository(root).await?;
    let api = gh_budget::api_repository(&repository);
    let remaining = gh_budget::remaining(root).await;
    observe_in(&Reading { gh: &gh_bin(), repository: &repository, api: &api, remaining, root: Some(root),
        store: worker_store(), now: std::time::Instant::now(), backoff: pr_backoff(), persist: gh_budget::in_tick() }, pr, head).await
}

async fn observe_with(
    root: &Path,
    gh: &str,
    repository: &str,
    pr: Option<u64>,
    head: Option<&str>,
) -> Result<Evidence> {
    let api = gh_budget::api_repository(repository);
    observe_in(&Reading { gh, repository, api: &api, remaining: None, root: Some(root),
        store: worker_store(), now: std::time::Instant::now(), backoff: pr_backoff(), persist: gh_budget::in_tick() }, pr, head).await
}

/// Every hosted CI evidence read goes through here: the worker's request
/// budget, the immutable-read cache and the PR backoff all apply to each.
async fn observe_in(reading: &Reading<'_>, pr: Option<u64>, head: Option<&str>) -> Result<Evidence> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;
    let Reading { gh, repository, .. } = *reading;
    if let Some(why) = gh_budget::evidence_refusal(reading.remaining) {
        warn!(pr = ?pr, "{why}");
        return Ok(Evidence::deferred(&why));
    }
    let (cache, held) = {
        let store = reading.store.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (store.snapshot(), pr.and_then(|pr| store.held(gh, repository, pr, reading.now)))
    };
    let private = tempfile::tempdir()?;
    let request = serde_json::json!({"gh":gh,"repository":repository,"api_repository":reading.api,
        "aliases":repository_identity::repository_aliases(repository),"pr":pr,"head":head,
        "git_dir":reading.root.and_then(|root| std::path::absolute(root).ok()),
        "cache":cache,"held":held,
        "contract":serde_json::from_str::<Value>(CONTRACT)?,
        "policy_files":{"scripts/ci-contract.py":format!("{:x}",Sha256::digest(RUNNER)),
            "scripts/ci-apt-install.py":format!("{:x}",Sha256::digest(APT_INSTALLER)),
            "scripts/ci-pinned-tools.py":format!("{:x}",Sha256::digest(PINNED_TOOLS)),
            "scripts/ci-contract.json":format!("{:x}",Sha256::digest(CONTRACT.as_bytes()))}});
    let mut child = Command::new("/usr/bin/python3")
        .args(["-I", "-c", READER])
        .current_dir(private.path())
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().context("hosted CI input unavailable")?;
    input.write_all(&serde_json::to_vec(&request)?).await?;
    drop(input);
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(240),
        child.wait_with_output(),
    )
    .await??;
    anyhow::ensure!(
        output.status.success(),
        "GitHub CI evidence reader unavailable"
    );
    let result: Value = serde_json::from_slice(&output.stdout).context("invalid hosted CI evidence")?;
    let evidence = Evidence::deserialize(&result).context("invalid hosted CI evidence")?;
    gh_budget::spent(evidence.calls);
    let mut store = reading.store.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    store.remember(&evidence.cache_updates, chrono::Utc::now().timestamp_millis(), reading.persist);
    if let Some(pr) = pr {
        store.note_pr(reading, pr, &evidence, result);
    }
    drop(store);
    Ok(evidence)
}

pub(super) fn job_diagnostics(log: &str) -> String {
    let mut previous_step=None;
    let mut output=String::new();
    for line in log.split_inclusive('\n') {
        let columns=line.splitn(3,'\t').collect::<Vec<_>>();
        let line=if columns.len()==3 {
            let step=columns[1];
            if previous_step!=Some(step) {
                output.push_str(&format!("Step: {step}\n"));
                previous_step=Some(step);
            }
            columns[2].trim_start_matches('\u{feff}')
        }else {line.trim_start_matches('\u{feff}')};
        let diagnostic=match line.split_once(' ') {
            Some((timestamp, diagnostic))
                if chrono::DateTime::parse_from_rfc3339(timestamp).is_ok() =>
            {
                diagnostic
            }
            _ => line,
        };
        output.push_str(diagnostic);
    }
    output
}

/// #2442: failure evidence kept from the middle of a log the transport cuts.
/// Cargo keeps running later test binaries after one fails, so a panic and
/// its `failures:` block can sit far from both ends of a long failed step.
/// Keep those lines, bounded, so classification and repair still see them.
const EVIDENCE_BUDGET:usize=32*1024;
const EVIDENCE_LINE:usize=2048;
const EVIDENCE_SIGNS:&[&str]=&["panicked at"," ... FAILED","test result: FAILED","FAILED (","AssertionError",
    "error[E","could not compile","error: test failed"];
#[derive(Default)]
struct MiddleEvidence {
    line:Vec<u8>,
    in_failures:bool,
    after_panic:u8,
    after_error:u8,
    kept:String,
    omitted:bool,
}
impl MiddleEvidence {
    fn feed(&mut self,bytes:&[u8]) {
        for &byte in bytes {
            if byte==b'\n' {
                self.end_line();
            }else if self.line.len()<EVIDENCE_LINE {
                self.line.push(byte);
            }
        }
    }
    fn end_line(&mut self) {
        let raw=std::mem::take(&mut self.line);
        // An overlong line was cut at a byte budget: drop a split scalar.
        let text=match std::str::from_utf8(&raw) {
            Ok(text)=>text,
            Err(error)=>std::str::from_utf8(&raw[..error.valid_up_to()]).unwrap_or_default(),
        };
        let content=log_content(text).trim_end();
        let panic=content.contains("panicked at");
        // PR #2449: a compiler error's location is the `-->` line after its
        // header; keep it so the excerpt still attributes the error.
        let error=content.contains("error[E");
        let keep=if content.ends_with("failures:") {
            self.in_failures=true;
            true
        }else if self.in_failures && content.starts_with("test result:") {
            self.in_failures=false;
            true
        }else {
            panic || self.after_panic>0
                || self.after_error>0 && content.contains("--> ")
                || EVIDENCE_SIGNS.iter().any(|sign|content.contains(sign))
                || self.in_failures && (content.starts_with("    ")||content.starts_with("---- "))
        };
        self.after_panic=if panic {3} else {self.after_panic.saturating_sub(1)};
        self.after_error=if error {2} else {self.after_error.saturating_sub(1)};
        if !keep {return;}
        if self.kept.len()+text.len()+1>EVIDENCE_BUDGET {
            self.omitted=true;
            return;
        }
        self.kept.push_str(text);
        self.kept.push('\n');
    }
}
/// The message part of a `gh run view --log-failed` line: after the job and
/// step columns and the RFC 3339 timestamp, when present.
fn log_content(line:&str)->&str {
    let line=line.splitn(3,'\t').nth(2).unwrap_or(line).trim_start_matches('\u{feff}');
    match line.split_once(' ') {
        Some((timestamp,content)) if chrono::DateTime::parse_from_rfc3339(timestamp).is_ok()=>content,
        _=>line,
    }
}

// GitHub CLI resolves step boundaries from the verified job's own metadata.
// Keep transport bounded as well as the eventual public excerpt.
pub(super) async fn capture_log(mut reader:impl tokio::io::AsyncRead+Unpin)->Result<String> {
    use tokio::io::AsyncReadExt;
    const HALF:usize=64*1024;
    let mut head=Vec::new();
    let mut tail=Vec::new();
    let mut dropped=false;
    let mut evidence=MiddleEvidence::default();
    let mut chunk=[0u8;8192];
    loop {
        let n=reader.read(&mut chunk).await?;
        if n==0 {break;}
        let first=(HALF-head.len()).min(n);
        head.extend_from_slice(&chunk[..first]);
        tail.extend_from_slice(&chunk[first..n]);
        if tail.len()>HALF {
            evidence.feed(&tail[..tail.len()-HALF]);
            tail.drain(..tail.len()-HALF);
            dropped=true;
        }
    }
    if !dropped {
        head.extend_from_slice(&tail);
        return Ok(String::from_utf8_lossy(&head).into_owned());
    }
    // Only discarded boundaries may split a valid UTF-8 scalar. Do not add
    // replacement characters to otherwise valid source logs at those cuts.
    if let Err(error)=std::str::from_utf8(&head) {
        if error.error_len().is_none() {head.truncate(error.valid_up_to());}
    }
    let start=tail.iter().take_while(|byte|(**byte&0xc0)==0x80).count().min(3);
    let kept=if evidence.kept.is_empty() {String::new()} else {
        format!("[failure evidence kept from the truncated middle]\n{}{}",evidence.kept,
            if evidence.omitted {"[further failure evidence omitted; see job URL]\n"} else {""})
    };
    Ok(format!("{}\n[failed-step log truncated in transport; see job URL]\n{kept}{}",
        String::from_utf8_lossy(&head),String::from_utf8_lossy(&tail[start..])))
}

pub(super) async fn failed_step_logs(root:&Path,gh:&str,repository:&str,job:u64)->Result<String> {
    let mut child=Command::new(gh)
        .args(["run","view","--repo",repository,"--job",&job.to_string(),"--log-failed"])
        .current_dir(root).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .kill_on_drop(true).process_group(0).spawn()?;
    let _group=CommandGroup(child.id().context("log reader has no process id")?);
    let stdout=child.stdout.take().context("log reader stdout unavailable")?;
    let stderr=child.stderr.take().context("log reader stderr unavailable")?;
    let (status,logs,_)=tokio::time::timeout(std::time::Duration::from_secs(120),async {
        tokio::try_join!(async {Ok::<_,anyhow::Error>(child.wait().await?)},capture_log(stdout),capture_log(stderr))
    }).await??;
    anyhow::ensure!(status.success() && !logs.trim().is_empty(),"failed-step diagnostics unavailable");
    Ok(logs)
}

// Preserve both ends of an oversized failed step, never a whole-job success
// prelude. The marker counts towards the same byte budget as the evidence.
pub(super) fn diagnostic_excerpt(text:&str,budget:usize)->String {
    if text.len()<=budget {return text.to_owned();}
    const MARKER:&str="\n[diagnostics truncated; see job URL]\n";
    if budget<MARKER.len() {
        let mut end=budget;
        while !text.is_char_boundary(end) {end-=1;}
        return text[..end].to_owned();
    }
    let half=(budget-MARKER.len())/2;
    let mut end=half;
    while !text.is_char_boundary(end) {end-=1;}
    let mut start=text.len()-(budget-MARKER.len()-half);
    while !text.is_char_boundary(start) {start+=1;}
    format!("{}{MARKER}{}",&text[..end],&text[start..])
}

fn public_diagnostics(text:&str)->String {
    let mut output=String::new();
    let mut withheld=false;
    for line in text.split_inclusive('\n') {
        if augmentagent_channel_core::public_report::validate("",line).is_err() {
            if !withheld {output.push_str("[diagnostic line withheld by public-report privacy check]\n");}
            withheld=true;
        }else {
            output.push_str(line);
            withheld=false;
        }
    }
    output
}

async fn failed_main_diagnostics(root:&Path,gh:&str,repository:&str,head:&str,failures:&[Value])->RedMain {
    const BUDGET:usize=2500;
    const MAX_JOBS:usize=8;
    let mut diagnostics=String::from("GitHub Actions on main failed:\n");
    let shown=failures.len().min(MAX_JOBS);
    for (index,failure) in failures.iter().take(MAX_JOBS).enumerate() {
        let budget=(BUDGET-diagnostics.len()-80)/(shown-index);
        let job=failure["job"].as_u64();
        let header=format!("Check: {} | job {} | {}\n",failure["name"].as_str().unwrap_or("unknown"),
            job.map(|n|n.to_string()).unwrap_or_else(||"unknown".into()),failure["url"].as_str().unwrap_or("URL unavailable"));
        let logs=match job {
            Some(job)=>failed_step_logs(root,gh,repository,job).await.ok(),
            None=>None,
        };
        let text=logs.map(|s|public_diagnostics(&job_diagnostics(&s))).filter(|s|!s.trim().is_empty())
            .unwrap_or_else(||"Failed-step diagnostics unavailable; failure remains confirmed.\n".into());
        let header=diagnostic_excerpt(&header,budget/2);
        let excerpt=diagnostic_excerpt(&text,budget-header.len()-1);
        diagnostics.push_str(&header);
        diagnostics.push_str(&excerpt);
        diagnostics.push('\n');
    }
    if failures.len()>shown {
        diagnostics.push_str(&format!("{} additional failed jobs omitted; inspect Actions.\n",failures.len()-shown));
    }
    RedMain {failing:failing_tests(&diagnostics),packages:failing_packages(&diagnostics),gate_err:Some(diagnostics),sha:head.to_owned()}
}

/// How auto-ship reads `main` from GitHub's evidence, newest commit first.
#[derive(Debug, PartialEq)]
enum MainVerdict {
    /// `main`'s newest completed CI run passed (the head's, or, while the
    /// head's run is still pending, the newest ancestor's that completed).
    Green { observed: String },
    /// The head's own CI failed.
    Red,
    /// Nothing usable yet: the head is pending and no recent ancestor
    /// completed green (a red ancestor may already be fixed at the head).
    Pending(String),
    /// #3260: main's CI policy is newer than this controller's reviewed
    /// policy, so no main commit can be read until the autoship pin moves.
    RolloutPending(String),
}

/// #3260: the observation state for a main commit the reader refused
/// because its CI policy no longer matches this controller's reviewed policy.
const ROLLOUT_PENDING_STATE: &str = "rollout-pending";

/// #3260: an answer repeated from inside a backoff window, not a new read.
/// The caller logs a new read once and stays quiet for its repeats.
#[derive(Debug)]
pub(super) struct HeldMainRead(String);
impl std::fmt::Display for HeldMainRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for HeldMainRead {}

/// `observations` are `(sha, state)` newest first, starting at the head and
/// stopping at the first completed run. `main` moves every 10–40 minutes and
/// its Linux CI takes ~20, so demanding the exact head's verdict left the
/// loop yielding on almost every tick (2026-11-04). A pending head inherits
/// its newest green ancestor: the PR's own exact-head CI still catches
/// anything the newer commits broke.
fn decide_main(observations: &[(String, String)]) -> MainVerdict {
    let Some((head, head_state)) = observations.first() else {
        return MainVerdict::Pending("main head unavailable".into());
    };
    match head_state.as_str() {
        "passed" => return MainVerdict::Green { observed: head.clone() },
        "failed" => return MainVerdict::Red,
        // #3260: no ancestor's verdict stands in for a head this controller
        // cannot read; only a pin move changes the answer.
        ROLLOUT_PENDING_STATE => return MainVerdict::RolloutPending(format!(
            "main head {head}: {CONTROLLER_ROLLOUT_PENDING}")),
        _ => {}
    }
    for (sha, state) in &observations[1..] {
        match state.as_str() {
            "passed" => return MainVerdict::Green { observed: sha.clone() },
            "failed" => {
                return MainVerdict::Pending(format!(
                    "head {head} pending and newest completed main commit {sha} failed; waiting for the head"
                ))
            }
            _ => {}
        }
    }
    MainVerdict::Pending(format!("head {head} {head_state}; no recently completed main commit"))
}

/// #3260: what one main commit's evidence says, as a `decide_main` state.
/// The reader answers `unknown` with no head whenever it refuses a commit; the
/// reason is kept so the yield names it, and a refusal because the commit's
/// CI policy is newer than this controller's is its own state.
fn observed_state(evidence: &Evidence, sha: &str) -> String {
    if evidence.head == sha {
        return evidence.state.clone();
    }
    if evidence.reason.contains("reviewed controller rollout required") {
        return ROLLOUT_PENDING_STATE.into();
    }
    match evidence.reason.trim() {
        "" => "unknown".into(),
        reason => format!("unknown: {reason}"),
    }
}

/// How many first-parent main commits to look back while the head is pending.
const MAIN_LOOKBACK: usize = 8;

/// #2909: what the worker remembers about `main` between ticks. A tick
/// comes every ~30 s; while the head's CI was pending each one re-read the
/// head and every recent commit from scratch (~200 REST calls a minute).
///
/// This lives in the worker, not in the reader: the reader is a stateless
/// child that never persists a result, while the worker already owns the
/// tick clock, the immutable-read cache and the request budget.
#[derive(Default)]
struct MainWatch {
    /// The answer that stands until `retry_at`; no GitHub call is made.
    held: Option<Held>,
    retry_at: Option<std::time::Instant>,
    delay: std::time::Duration,
    /// Head and run state at the last read. A change restarts the backoff.
    seen: String,
    /// First-parent commits below a head: fixed for that head.
    lineage: Option<(String, Vec<String>)>,
    /// Older commits whose runs are all finished (or absent), with when they
    /// were read. Only the head and commits with a live run are polled.
    settled: std::collections::HashMap<String, (String, std::time::Instant)>,
}

enum Held {
    /// The head is pending and a recent ancestor passed.
    InheritedGreen,
    Pending(String),
    /// #3260: main's CI policy is past this controller's; see
    /// [`MAIN_ROLLOUT_BACKOFF_START`].
    RolloutPending(String),
}

static MAIN_WATCH: tokio::sync::Mutex<Option<MainWatch>> = tokio::sync::Mutex::const_new(None);

/// First wait after a read that found the head's CI unfinished; doubled on
/// every further read that finds the same head in the same state.
const MAIN_BACKOFF_START: std::time::Duration = std::time::Duration::from_secs(30);
const MAIN_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(240);
/// #3260: while main's CI policy is past this controller's, only a pin move
/// (which restarts the worker on a new build) can change the answer. Ask
/// GitHub again after 15 minutes, doubling to an hour, instead of every 30 s.
const MAIN_ROLLOUT_BACKOFF_START: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const MAIN_ROLLOUT_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// A settled older commit is read again after this long: a re-run can still
/// turn it green, but it is not worth a read on every poll of the head.
const MAIN_SETTLED_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

impl MainWatch {
    fn hold(&mut self, held: Held, seen: String, now: std::time::Instant) {
        let (start, cap) = match held {
            Held::RolloutPending(_) => (MAIN_ROLLOUT_BACKOFF_START, MAIN_ROLLOUT_BACKOFF_CAP),
            _ => (MAIN_BACKOFF_START, MAIN_BACKOFF_CAP),
        };
        self.delay = if self.seen == seen && !self.delay.is_zero() {
            (self.delay * 2).clamp(start, cap)
        } else {
            start
        };
        self.seen = seen;
        self.held = Some(held);
        self.retry_at = Some(now + self.delay);
    }
    fn release(&mut self) {
        self.held = None;
        self.retry_at = None;
        self.delay = std::time::Duration::ZERO;
        self.seen.clear();
    }
}

pub(super) async fn main_status(root: &Path) -> Result<Option<RedMain>> {
    let mut watch = MAIN_WATCH.lock().await;
    let watch = watch.get_or_insert_with(Default::default);
    let now = std::time::Instant::now();
    // Inside a backoff window nothing is asked, not even the identity.
    if let Some(answer) = held_answer(watch, now) {
        return answer;
    }
    let repository = workflow::canonical_repository(root).await?;
    let remaining = gh_budget::remaining(root).await;
    main_status_with(root, &gh_bin(), &repository, remaining, now, watch).await
}

fn held_answer(watch: &MainWatch, now: std::time::Instant) -> Option<Result<Option<RedMain>>> {
    let wait = watch.retry_at?.checked_duration_since(now).filter(|wait| !wait.is_zero())?;
    // #3260: a repeat is marked, so the caller logs each read once.
    Some(match watch.held.as_ref()? {
        Held::InheritedGreen => Ok(None),
        Held::Pending(why) => Err(HeldMainRead(format!(
            "GitHub main CI pending or unavailable: {why}; next read in {}s", wait.as_secs())).into()),
        Held::RolloutPending(why) => Err(HeldMainRead(format!(
            "{why}; next read in {}s", wait.as_secs())).into()),
    })
}

async fn main_status_with(
    root: &Path,
    gh: &str,
    repository: &str,
    remaining: Option<u64>,
    now: std::time::Instant,
    watch: &mut MainWatch,
) -> Result<Option<RedMain>> {
    if let Some(answer) = held_answer(watch, now) {
        return answer;
    }
    // #2909: never spend the last of a budget everything else shares.
    if gh_budget::below_floor(remaining, gh_budget::main_ci_floor()) {
        bail!("GitHub main CI pending or unavailable: GitHub REST budget low ({} left, floor {}); main read deferred",
            remaining.unwrap_or_default(), gh_budget::main_ci_floor());
    }
    let api = gh_budget::api_repository(repository);
    let (ok, raw, _) = run(
        gh,
        &["api", &format!("repos/{api}/branches/main")],
        root,
    )
    .await?;
    anyhow::ensure!(ok, "GitHub main source unavailable");
    let branch: Value = serde_json::from_str(&raw)?;
    let head = branch["commit"]["sha"]
        .as_str()
        .context("main head unavailable")?;
    let evidence = observe_with(root, gh, repository, None, Some(head)).await?;
    let mut observations = vec![(head.to_owned(), observed_state(&evidence, head))];
    if !matches!(observations[0].1.as_str(), "passed" | "failed" | ROLLOUT_PENDING_STATE) {
        if watch.lineage.as_ref().is_none_or(|(of, _)| of != head) {
            let (ok, raw, _) = run(
                gh,
                &["api", &format!("repos/{api}/commits?sha={head}&per_page={}", MAIN_LOOKBACK + 1)],
                root,
            )
            .await?;
            let commits: Value = if ok { serde_json::from_str(&raw).unwrap_or(Value::Null) } else { Value::Null };
            watch.lineage = commits.as_array().map(|commits| {
                (head.to_owned(), commits.iter().filter_map(|c| c["sha"].as_str()).skip(1).map(str::to_owned).collect())
            });
            if let Some((_, older)) = &watch.lineage {
                watch.settled.retain(|sha, _| older.contains(sha));
            }
        }
        for sha in watch.lineage.iter().flat_map(|(_, older)| older) {
            let known = watch.settled.get(sha)
                .filter(|(_, at)| now.saturating_duration_since(*at) < MAIN_SETTLED_TTL)
                .map(|(state, _)| state.clone());
            let state = match known {
                Some(state) => state,
                None => {
                    let older = observe_with(root, gh, repository, None, Some(sha)).await;
                    let (state, settled) = match older {
                        // A spent quota says nothing about the commit.
                        Ok(e) if e.head == *sha => (e.state, !e.active),
                        Ok(e) => (observed_state(&e, sha), !e.reason.to_ascii_lowercase().contains("rate limit")),
                        Err(_) => ("unknown".into(), false),
                    };
                    if settled {
                        watch.settled.insert(sha.clone(), (state.clone(), now));
                    }
                    state
                }
            };
            let done = matches!(state.as_str(), "passed" | "failed");
            observations.push((sha.to_owned(), state));
            if done { break; }
        }
    }
    // The head and what its runs (and its ancestors') currently say.
    let seen = serde_json::json!([observations, evidence.active, evidence.receipts]).to_string();
    match decide_main(&observations) {
        MainVerdict::Green { observed } => {
            if observed != head {
                info!(head, observed, "main head CI pending; newest completed main commit passed");
                watch.hold(Held::InheritedGreen, seen, now);
            } else {
                watch.release();
            }
            return Ok(None);
        }
        MainVerdict::Pending(why) => {
            watch.hold(Held::Pending(why.clone()), seen, now);
            bail!("GitHub main CI pending or unavailable: {why}")
        }
        MainVerdict::Red => watch.release(),
        MainVerdict::RolloutPending(why) => {
            watch.hold(Held::RolloutPending(why.clone()), seen, now);
            bail!("{why}; next read in {}s", watch.delay.as_secs())
        }
    }
    match evidence.state.as_str() {
        "failed" if evidence.head == head => {
            Ok(Some(failed_main_diagnostics(root,gh,repository,head,&evidence.failures).await))
        }
        _ => bail!("GitHub main CI pending or unavailable: {} {}", evidence.state, evidence.reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnostic_privacy_withholds_sensitive_lines_without_losing_failure() {
        let path=format!("{}{}","/home/","invented-runner/work/project");
        let address=format!("{}@{}","invented-private-fixture","gmail.com");
        let raw=format!("Step: npm audit\nRun python3 {path}/scripts/check.py\ncontact: {address}\nSeverity: moderate\nGHSA-example\nProcess completed with exit code 1.\n");
        assert!(augmentagent_channel_core::public_report::validate("",&raw).is_err());
        let public=public_diagnostics(&raw);
        assert!(!public.contains(&path) && !public.contains(&address));
        assert!(public.contains("withheld") && public.contains("GHSA-example") && public.contains("exit code 1"));
        augmentagent_channel_core::public_report::validate("",&public).unwrap();
    }
    #[tokio::test]
    async fn diagnostic_transport_and_public_excerpts_are_bounded_and_unicode_safe() {
        let small=format!("{}é🦀finish","a".repeat(65535));
        assert_eq!(capture_log(small.as_bytes()).await.unwrap(),small);
        let large=format!("begin{}finish","é🦀".repeat(100_000));
        let captured=capture_log(large.as_bytes()).await.unwrap();
        assert!(captured.starts_with("begin") && captured.ends_with("finish"));
        assert!(captured.contains("truncated in transport") && !captured.contains('\u{fffd}'));
        assert!(captured.len()<=128*1024+80);
        // #2442: evidence lines from the dropped middle stay bounded, even
        // when every line is a failure or a single line never ends.
        let flood="test noisy::case ... FAILED\n".repeat(100_000);
        let captured=capture_log(flood.as_bytes()).await.unwrap();
        assert!(captured.contains("failure evidence kept") && captured.contains("further failure evidence omitted"));
        assert!(captured.len()<=128*1024+EVIDENCE_BUDGET+200,"{}",captured.len());
        let endless=format!("{}panicked at {}","x".repeat(200_000),"é".repeat(100_000));
        let captured=capture_log(endless.as_bytes()).await.unwrap();
        assert!(captured.len()<=128*1024+80 && !captured.contains('\u{fffd}'));
        for budget in 0..=2500 {
            let excerpt=diagnostic_excerpt(&large,budget);
            assert!(excerpt.len()<=budget,"budget {budget} exceeded");
            assert!(!excerpt.contains('\u{fffd}'));
        }
        for count in [0,1,8,100] {
            let failures=(0..count).map(|n|serde_json::json!({"name":format!("check-{n}"),"job":n+1,"url":format!("https://github.com/o/r/actions/runs/1/job/{}",n+1)})).collect::<Vec<_>>();
            let root=tempfile::tempdir().unwrap();
            let red=failed_main_diagnostics(root.path(),"/bin/false","o/r","abc1234def5678",&failures).await;
            let diagnostics=red.gate_err.unwrap();
            assert!(diagnostics.len()<=2500);
            if count>8 {assert!(diagnostics.contains("92 additional failed jobs omitted"));}
            if count>0 {assert!(diagnostics.contains("diagnostics unavailable"));}
        }
    }

    #[tokio::test]
    #[ignore="read-only replay requires authenticated GitHub access to the recorded failed job"]
    async fn real_red_main_audit_job_reaches_public_issue_with_failure_evidence() {
        let root=tempfile::tempdir().unwrap();
        let (ok,metadata,_)=run("gh",&["api","repos/nolanmak/Jarvis/actions/jobs/131607900507"],root.path()).await.unwrap();
        assert!(ok);
        let job:Value=serde_json::from_str(&metadata).unwrap();
        let head="05e52daf0b1fb3bd1f3157cf61c18cf193ffb55c";
        assert_eq!(job["head_sha"],head);assert_eq!(job["conclusion"],"failure");
        let failures=[serde_json::json!({"name":job["name"],"job":job["id"],"url":job["html_url"]})];
        let red=failed_main_diagnostics(root.path(),"gh","nolanmak/Jarvis",head,&failures).await;
        let body=red_main_body(&red,"");
        for text in ["GHSA-4m76-xfj5-7975","Severity: moderate","exit code 1","job/131607900507",head] {assert!(body.contains(text),"missing actual {text}: {body}");}
        assert!(!body.contains("does not build"));
        assert!(red.gate_err.as_ref().unwrap().len()<=2500);
        augmentagent_channel_core::public_report::validate(&red_main_title(&red),&body).unwrap();
    }
    #[tokio::test]
    async fn red_main_publication_retains_failed_step_instead_of_success_or_cleanup() {
        use std::os::unix::fs::PermissionsExt;
        let root=tempfile::tempdir().unwrap();
        let gh=root.path().join("gh");
        let audit="node-release\tnpm audit\t2026-11-13T00:53:58Z # npm audit report\nnode-release\tnpm audit\t2026-11-13T00:53:58Z hono <=4.13.15\nnode-release\tnpm audit\t2026-11-13T00:53:58Z Severity: moderate\nnode-release\tnpm audit\t2026-11-13T00:53:58Z https://github.com/advisories/GHSA-4m76-xfj5-7975\nnode-release\tnpm audit\t2026-11-13T00:53:58Z ##[error]Process completed with exit code 1.\n";
        std::fs::write(root.path().join("failed"),audit).unwrap();
        std::fs::write(root.path().join("whole"),format!("{}{}{}","2026-11-13T00:53:50Z ok successful node test\n".repeat(200),audit,"2026-11-13T00:54:00Z post cleanup cache saved\n".repeat(200))).unwrap();
        augmentagent_test_support::write_executable(&gh,"#!/bin/sh\ncase \"$*\" in\n *--log-failed*) cat failed;;\n *) cat whole;;\nesac\n").unwrap();
        std::fs::set_permissions(&gh,std::fs::Permissions::from_mode(0o700)).unwrap();
        let failures=vec![serde_json::json!({"name":"node-release","job":123,"url":"https://github.com/o/r/actions/runs/1/job/123"})];
        let red=failed_main_diagnostics(root.path(),gh.to_str().unwrap(),"o/r","abc1234def5678",&failures).await;
        let body=red_main_body(&red,"");
        assert!(body.contains("GHSA-4m76-xfj5-7975"),"actual failed audit was lost: {body}");
        assert!(body.contains("exit code 1") && body.contains("node-release") && body.contains("job/123") && body.contains("abc1234def5678"));
        assert!(!body.contains("successful node test") && !body.contains("post cleanup"));
        assert!(!red_main_title(&red).contains("does not build"));
        assert!(red.gate_err.unwrap().len()<=2500);
    }

    #[tokio::test]
    async fn red_main_publication_carries_multiple_failures_and_unavailable_evidence() {
        use std::os::unix::fs::PermissionsExt;
        let root=tempfile::tempdir().unwrap();let gh=root.path().join("gh");
        augmentagent_test_support::write_executable(&gh,"#!/bin/sh\ncase \"$*\" in\n *--job\\ 123*) printf 'node-release\\tnpm audit\\t2026-11-13T00:53:58Z Severity: moderate; GHSA-example\\n';;\n *--job\\ 124*) printf 'cli\\tcargo test\\t2026-11-13T00:53:58Z error[E0308]: mismatched types\\ncli\\tcargo test\\t2026-11-13T00:53:58Z failures:\\ncli\\tcargo test\\t2026-11-13T00:53:58Z     widget::tests::rounding\\ncli\\tcargo test\\t2026-11-13T00:53:58Z error: test failed, to rerun pass `-p augmentagent-cli`\\n';;\n *) exit 1;;\nesac\n").unwrap();
        std::fs::set_permissions(&gh,std::fs::Permissions::from_mode(0o700)).unwrap();
        let failures=[("node-release",123),("cli",124),("privacy",125)].map(|(name,job)|serde_json::json!({"name":name,"job":job,"url":format!("https://github.com/o/r/actions/runs/1/job/{job}")}));
        let red=failed_main_diagnostics(root.path(),gh.to_str().unwrap(),"o/r","abc1234def5678",&failures).await;
        let body=red_main_body(&red,"");
        for text in ["node-release","job/123","GHSA-example","job/124","error[E0308]","widget::tests::rounding","-p augmentagent-cli","job/125","diagnostics unavailable"] {
            assert!(body.contains(text),"lost {text}: {body}");
        }
        assert_eq!(red.failing,vec!["widget::tests::rounding"]);
        assert!(red.gate_err.unwrap().len()<=2500);
        augmentagent_channel_core::public_report::validate(&red_main_title(&red_fixture_for_diagnostics()),&body).unwrap();
    }

    fn red_fixture_for_diagnostics()->RedMain {
        RedMain {sha:"abc1234def5678".into(),failing:vec![],packages:vec![],gate_err:None}
    }

    #[test]
    fn red_main_diagnostic_wording_reuses_legacy_issue_for_exact_head() {
        let red=red_fixture_for_diagnostics();
        let legacy=serde_json::json!([{"number":2054,"title":"main is red at abc1234: workspace does not build","body":format!("{RED_MAIN_MARKER}\n`{}`",red.sha),"labels":[{"name":GAVE_UP_LABEL}]}]);
        let changed=RedMain {failing:vec!["widget::tests::rounding".into()],..red_fixture_for_diagnostics()};
        assert_eq!(red_main_repair_lookup(&legacy,&changed),Some((2054,true)),"new diagnostic identity duplicated a same-head repair");
        let wrong=serde_json::json!([{"number":2054,"title":"main is red at abc1234: workspace does not build","body":format!("{RED_MAIN_MARKER}\n`abc1234different`"),"labels":[]}]);
        assert_eq!(red_main_repair_lookup(&wrong,&changed),None);
    }
    /// Ratebudget regression: the second observation of an unchanged PR head
    /// makes no policy-content or changed-path reads; the cache hit avoids
    /// them. Mutable identity (PR, run inventory) is still read fresh.
    #[tokio::test]
    async fn second_observation_reuses_immutable_policy_reads() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let gh = dir.path().join("gh");
        let repo = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let head = "e".repeat(40);
        let base = "f".repeat(40);
        let script = format!(r#"#!/usr/bin/env python3
import base64, json, sys
args = sys.argv[1:]
open({log:?}, 'a').write(' '.join(args) + '\n')
if args[0] == 'pr':
    print(json.dumps([{{'name': 'rust', 'state': 'PENDING'}}])); sys.exit(8)
endpoint = args[1]
if '/contents/' in endpoint:
    path = endpoint.split('/contents/', 1)[1].split('?', 1)[0]
    print(json.dumps({{'type': 'file', 'encoding': 'base64', 'content': base64.b64encode(open({repo:?} + '/' + path, 'rb').read()).decode()}}))
elif '/files' in endpoint:
    print(json.dumps([{{'filename': 'src/a.rs'}}]))
elif '/actions/runs?' in endpoint:
    print(json.dumps({{'total_count': 0, 'workflow_runs': []}}))
elif '/pulls/' in endpoint:
    print(json.dumps({{'head': {{'sha': {head:?}}}, 'base': {{'sha': {base:?}, 'ref': 'main', 'repo': {{'full_name': 'ratebudget/fixture'}}}}, 'state': 'open', 'changed_files': 1}}))
else:
    sys.exit(1)
"#, log = log.to_str().unwrap());
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        // #2929: the second read comes after the first one's backoff, so it
        // is a full read and not the held verdict.
        let store = std::sync::Mutex::new(EvidenceStore::open(None, 0));
        let start = std::time::Instant::now();
        let observe_at = |seconds: u64| {
            let (gh, store) = (gh.to_str().unwrap(), &store);
            async move {
                observe_in(&Reading { gh, repository: "ratebudget/fixture", api: "ratebudget/fixture", remaining: None, root: None,
                    store, now: start + std::time::Duration::from_secs(seconds), backoff: PR_BACKOFF_START, persist: true }, Some(7), None).await
            }
        };
        let first = observe_at(0).await.unwrap();
        assert_eq!(first.state, "pending", "{}", first.reason);
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(calls.contains("/contents/"), "{calls}");
        std::fs::write(&log, "").unwrap();
        let second = observe_at(31).await.unwrap();
        assert_eq!(second.state, "pending", "{}", second.reason);
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(!calls.contains("/contents/") && !calls.contains("/files"), "cache hit still read: {calls}");
        assert!(calls.contains("/actions/runs?") && calls.contains("pulls/7"), "{calls}");
    }

    #[test]
    fn hosted_policy_covers_linux_missing_checks_reruns_and_exact_identity() {
        let result = std::process::Command::new("/usr/bin/python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/tests/autoship_hosted_ci_test.py"
            ))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let stderr = String::from_utf8_lossy(&result.stderr);
        let count = stderr.lines().find_map(|line| {
            line.strip_prefix("Ran ")?.split_whitespace().next()?.parse::<usize>().ok()
        }).expect("hosted policy suite did not report a test count");
        assert!(count >= 37, "hosted policy coverage unexpectedly shrank: {stderr}");
    }
    #[test]
    fn timestamped_job_logs_retain_failed_test_and_package_identity() {
        let logs = "2026-11-04T17:51:05.3266114Z failures:\n\
2026-11-04T17:51:05.3266217Z     self_improve::progress_tests::approved_ready_pr_preserves_review_but_never_replays_uncertain_merge\n\
2026-11-04T17:51:05.3266548Z     self_improve::progress_tests::background_queue_consumes_approved_command_without_rebuilding\n\
2026-11-04T17:51:05.3267112Z \n\
2026-11-04T17:51:05.3267686Z error: test failed, to rerun pass `-p augmentagent-cli --bin augmentagent`\n";
        let diagnostics = job_diagnostics(logs);
        assert_eq!(failing_tests(&diagnostics), vec![
            "self_improve::progress_tests::approved_ready_pr_preserves_review_but_never_replays_uncertain_merge",
            "self_improve::progress_tests::background_queue_consumes_approved_command_without_rebuilding"
        ]);
        assert_eq!(failing_packages(&diagnostics), vec!["augmentagent-cli"]);
        assert_eq!(job_diagnostics("plain diagnostic\n"), "plain diagnostic\n");
    }

    /// #2909: a scripted `gh` for main observations. Every invocation is
    /// logged; main's head is whatever `head` holds; no commit has a run.
    fn pending_main_gh(dir: &Path) -> (String, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let log = dir.join("calls.log");
        let gh = dir.join("gh");
        let repo = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let script = format!(r#"#!/usr/bin/env python3
import base64, json, pathlib, sys
args = sys.argv[1:]
open({log:?}, 'a').write(' '.join(args) + '\n')
here = pathlib.Path({log:?}).parent
endpoint = args[1]
if endpoint.endswith('/branches/main'):
    print(json.dumps({{'commit': {{'sha': (here / 'head').read_text().strip()}}}}))
elif '/commits?sha=' in endpoint:
    print((here / 'lineage').read_text())
elif '/commits/' in endpoint:
    print(json.dumps({{'files': [{{'filename': 'src/a.rs'}}]}}))
elif '/compare/' in endpoint:
    print(json.dumps({{'status': 'ahead', 'behind_by': 0}}))
elif '/contents/' in endpoint:
    path = endpoint.split('/contents/', 1)[1].split('?', 1)[0]
    body = open({repo:?} + '/' + path, 'rb').read()
    # `policy-drift`: main changed its CI contract after this controller.
    if (here / 'policy-drift').exists() and path == 'scripts/ci-contract.json':
        body += b'\n'
    print(json.dumps({{'type': 'file', 'encoding': 'base64', 'content': base64.b64encode(body).decode()}}))
elif '/actions/runs?' in endpoint:
    print(json.dumps({{'total_count': 0, 'workflow_runs': []}}))
else:
    sys.exit(1)
"#, log = log.to_str().unwrap());
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        (gh.to_str().unwrap().to_owned(), log)
    }

    fn main_lineage(dir: &Path, head: char, older: &str) {
        let shas = std::iter::once(head).chain(older.chars()).map(|c| serde_json::json!({"sha": c.to_string().repeat(40)})).collect::<Vec<_>>();
        std::fs::write(dir.join("head"), head.to_string().repeat(40)).unwrap();
        std::fs::write(dir.join("lineage"), serde_json::to_string(&shas).unwrap()).unwrap();
    }

    fn drain_calls(log: &Path) -> Vec<String> {
        let calls = std::fs::read_to_string(log).unwrap_or_default().lines().map(str::to_owned).collect();
        std::fs::write(log, "").unwrap();
        calls
    }

    /// #2909: with main's head pending and no completed ancestor, the worker
    /// ticked every 30 s and re-read every recent commit each time. Twenty
    /// ticks (ten minutes) must cost a bounded number of GitHub calls: the
    /// head is re-read on a doubling backoff and settled ancestors once.
    #[tokio::test]
    async fn a_pending_main_head_costs_a_bounded_number_of_github_calls() {
        let dir = tempfile::tempdir().unwrap();
        let (gh, log) = pending_main_gh(dir.path());
        main_lineage(dir.path(), '1', "23456789");
        let mut watch = MainWatch::default();
        let start = std::time::Instant::now();
        let tick = std::time::Duration::from_secs(30);
        let mut per_tick = Vec::new();
        for n in 0..20u32 {
            let error = main_status_with(dir.path(), &gh, "quota/fixture", Some(5_000), start + tick * n, &mut watch)
                .await.err().expect("a pending head with no completed ancestor yields");
            assert!(format!("{error:#}").contains("pending"), "{error:#}");
            per_tick.push(drain_calls(&log));
        }
        let counts = per_tick.iter().map(Vec::len).collect::<Vec<_>>();
        eprintln!("GitHub calls per tick: {counts:?} (total {})", counts.iter().sum::<usize>());
        // Reads happen at 0 s, then after 30, 60, 120 and 240 s of waiting.
        let read = counts.iter().enumerate().filter(|(_, calls)| **calls > 0).map(|(n, _)| n).collect::<Vec<_>>();
        assert_eq!(read, vec![0, 1, 3, 7, 15], "backoff doubles from 30 s to the cap: {counts:?}");
        // After the first read only the head is polled: no ancestor is
        // compared or has its run inventory read again.
        for calls in &per_tick[1..] {
            assert!(calls.len() <= 4, "a head re-read stays small: {calls:?}");
            assert!(calls.iter().all(|c| !c.contains("/compare/") && !c.contains("commits?sha=")), "{calls:?}");
            assert!(calls.iter().filter(|c| c.contains("/actions/runs?")).all(|c| c.contains(&"1".repeat(40))), "{calls:?}");
        }
        // The first read also fills the immutable cache (policy bytes and
        // changed paths per commit). The nineteen ticks after it used to
        // cost 45 calls each (855); now four head re-reads share 16.
        assert!(counts[1..].iter().sum::<usize>() <= 16, "ten pending minutes cost {counts:?}");
    }

    /// #2909: a new head (or a change in its runs) restarts the backoff at
    /// its first step, and the capped wait never exceeds a few minutes.
    #[tokio::test]
    async fn main_backoff_resets_when_the_head_moves_and_stops_at_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let (gh, log) = pending_main_gh(dir.path());
        main_lineage(dir.path(), 'a', "bc");
        let mut watch = MainWatch::default();
        let start = std::time::Instant::now();
        let at = |seconds: u64| start + std::time::Duration::from_secs(seconds);
        let mut reads = Vec::new();
        for second in (0..1_500).step_by(30) {
            if second == 900 { main_lineage(dir.path(), 'd', "abc"); }
            let _ = main_status_with(dir.path(), &gh, "quota/fixture", None, at(second), &mut watch).await.err().unwrap();
            if !drain_calls(&log).is_empty() { reads.push(second); }
        }
        // 30, 60, 120, 240, 240 … then the head moves (seen at the next
        // read, 930 s) and the wait starts again from 30 s.
        assert_eq!(reads, vec![0, 30, 90, 210, 450, 690, 930, 960, 1020, 1140, 1380], "{reads:?}");
    }

    /// #2909: inside the reserved budget the main read is not made at all.
    #[tokio::test]
    async fn a_low_github_budget_defers_the_main_read_without_spending_it() {
        let dir = tempfile::tempdir().unwrap();
        let (gh, log) = pending_main_gh(dir.path());
        main_lineage(dir.path(), 'e', "f");
        let mut watch = MainWatch::default();
        let now = std::time::Instant::now();
        let error = main_status_with(dir.path(), &gh, "quota/fixture", Some(gh_budget::DEFAULT_MAIN_CI_FLOOR - 1), now, &mut watch).await.err().unwrap();
        assert!(format!("{error:#}").contains("budget"), "{error:#}");
        assert_eq!(drain_calls(&log), Vec::<String>::new(), "a low budget spends nothing");
        // An unknown budget never blocks, and a low one left no backoff behind.
        let error = main_status_with(dir.path(), &gh, "quota/fixture", None, now, &mut watch).await.err().unwrap();
        assert!(format!("{error:#}").contains("pending"), "{error:#}");
        assert!(!drain_calls(&log).is_empty());
    }

    /// #2929: a scripted `gh` for open PRs whose CI is still running. PR `n`
    /// has its own head; every PR shares one base and this checkout's policy
    /// files. Every invocation is logged.
    fn open_prs_gh(dir: &Path) -> (String, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let log = dir.join("calls.log");
        let gh = dir.join("gh");
        let repo = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let script = format!(r#"#!/usr/bin/env python3
import base64, glob, hashlib, json, os, sys
args = sys.argv[1:]
open({log:?}, 'a').write(' '.join(args) + '\n')
repo = {repo:?}
def head(n): return '%040x' % (0xa00 + n)
base = 'b' * 40
def blob(path):
    data = open(os.path.join(repo, path), 'rb').read()
    return hashlib.sha1(b'blob %d\0' % len(data) + data).hexdigest(), data
if args[0] == 'pr':
    print(json.dumps([{{'name': 'rust', 'state': 'PENDING'}}])); sys.exit(8)
endpoint = args[1]
rest = endpoint.split('/', 3)[3]
if rest.startswith('git/trees/'):
    paths = [os.path.relpath(p, repo) for p in glob.glob(repo + '/.github/workflows/*') + glob.glob(repo + '/scripts/ci-*')]
    print(json.dumps({{'truncated': False, 'tree': [{{'path': p, 'type': 'blob', 'sha': blob(p)[0]}} for p in paths]}}))
elif rest.startswith('contents/'):
    path = rest.split('contents/', 1)[1].split('?', 1)[0]
    sha, data = blob(path)
    print(json.dumps({{'type': 'file', 'encoding': 'base64', 'sha': sha, 'content': base64.b64encode(data).decode()}}))
elif rest.startswith('actions/runs?'):
    sha = rest.split('head_sha=', 1)[1].split('&', 1)[0]
    n = int(sha, 16) - 0xa00
    print(json.dumps({{'total_count': 1, 'workflow_runs': [{{'id': n * 10, 'run_attempt': 1, 'status': 'in_progress', 'head_sha': sha,
        'head_branch': 'work', 'event': 'pull_request', 'path': '.github/workflows/rust.yml',
        'repository': {{'full_name': 'Quota/PRs'}}, 'pull_requests': [{{'number': n}}]}}]}}))
elif rest.startswith('actions/runs/'):
    run = int(rest.split('/')[2])
    print(json.dumps({{'total_count': 1, 'jobs': [{{'id': run + 1, 'run_id': run, 'run_attempt': 1, 'head_sha': head(run // 10),
        'name': 'rust', 'status': 'in_progress', 'conclusion': None}}]}}))
elif rest.startswith('pulls/') and '/files' in rest:
    print(json.dumps([{{'filename': 'src/a.rs'}}]))
elif rest.startswith('pulls/'):
    n = int(rest.split('/')[1])
    print(json.dumps({{'head': {{'sha': head(n)}}, 'base': {{'sha': base, 'ref': 'main', 'repo': {{'full_name': 'Quota/PRs'}}}}, 'state': 'open', 'changed_files': 1}}))
else:
    sys.exit(1)
"#, log = log.to_str().unwrap());
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        (gh.to_str().unwrap().to_owned(), log)
    }

    fn reading<'a>(gh: &'a str, store: &'a std::sync::Mutex<EvidenceStore>, now: std::time::Instant) -> Reading<'a> {
        Reading { gh, repository: "quota/prs", api: "quota/prs", remaining: None, root: None, store, now, backoff: PR_BACKOFF_START, persist: true }
    }

    /// #2929: six open PRs with unchanged heads and CI still running, read
    /// on eight ticks 30 s apart. It used to cost 169 calls on the first
    /// tick (133 of them policy files, re-read for every commit) and 30 on
    /// every tick after.
    #[tokio::test]
    async fn open_prs_with_unchanged_heads_cost_a_bounded_number_of_calls_per_tick() {
        let dir = tempfile::tempdir().unwrap();
        let (gh, log) = open_prs_gh(dir.path());
        let store = std::sync::Mutex::new(EvidenceStore::open(None, 0));
        let start = std::time::Instant::now();
        let mut per_tick = Vec::new();
        for tick in 0..8u32 {
            for pr in 1..=6u64 {
                let now = start + std::time::Duration::from_secs(30) * tick;
                let evidence = observe_in(&reading(&gh, &store, now), Some(pr), None).await.unwrap();
                assert_eq!(evidence.state, "pending", "{}", evidence.reason);
                assert_eq!(evidence.head, format!("{:040x}", 0xa00 + pr));
            }
            per_tick.push(drain_calls(&log));
        }
        let counts = per_tick.iter().map(Vec::len).collect::<Vec<_>>();
        eprintln!("GitHub calls per tick for six open PRs: {counts:?} (total {})", counts.iter().sum::<usize>());
        let contents = per_tick[0].iter().filter(|c| c.contains("/contents/")).count();
        eprintln!("policy file reads on the first tick: {contents}");
        assert!(contents <= 25, "policy files are read once, not once per commit: {contents}");
        // A full read is five requests a PR (identity twice, run inventory,
        // one unfinished run's jobs, required checks). It happens after 30,
        // 60 and 120 s of waiting; in between a PR costs its identity read.
        assert_eq!(&counts[1..], &[30, 6, 30, 6, 6, 6, 30], "{counts:?}");
        for calls in [&per_tick[2], &per_tick[4]] {
            assert!(calls.iter().all(|c| c.starts_with("api repos/quota/prs/pulls/") && !c.contains("/files")), "{calls:?}");
        }
    }

    /// #2929: a deploy restarts the worker several times an hour. With the
    /// cache on disk a restart re-reads only what can have changed.
    #[tokio::test]
    async fn a_restart_with_a_warm_disk_cache_does_not_repeat_the_first_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (gh, log) = open_prs_gh(dir.path());
        let file = dir.path().join("state").join("cache.json");
        let now_ms = || chrono::Utc::now().timestamp_millis();
        let observe_all = |store: std::sync::Mutex<EvidenceStore>| {
            let (gh, log) = (gh.clone(), log.clone());
            async move {
                for pr in 1..=3u64 {
                    let evidence = observe_in(&reading(&gh, &store, std::time::Instant::now()), Some(pr), None).await.unwrap();
                    assert_eq!(evidence.state, "pending", "{}", evidence.reason);
                }
                drain_calls(&log)
            }
        };
        let cold = observe_all(std::sync::Mutex::new(EvidenceStore::open(Some(file.clone()), now_ms()))).await;
        assert!(cold.iter().any(|c| c.contains("/contents/")) && cold.iter().any(|c| c.contains("/git/trees/")), "{cold:?}");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        // The restarted worker has no memory, only the file.
        let warm = observe_all(std::sync::Mutex::new(EvidenceStore::open(Some(file.clone()), now_ms()))).await;
        eprintln!("GitHub calls for three open PRs: {} cold, {} after a restart", cold.len(), warm.len());
        assert!(warm.iter().all(|c| !c.contains("/contents/") && !c.contains("/git/trees/") && !c.contains("/files")),
            "a restart repeated an immutable read: {warm:?}");
        assert_eq!(warm.len(), 15, "five requests a PR: {warm:?}");
        // A one-shot command (outside a worker tick) reads without writing.
        let quiet = dir.path().join("untouched").join("cache.json");
        let one_shot = std::sync::Mutex::new(EvidenceStore::open(Some(quiet.clone()), now_ms()));
        let evidence = observe_in(&Reading { persist: false, ..reading(&gh, &one_shot, std::time::Instant::now()) }, Some(1), None).await.unwrap();
        assert_eq!(evidence.state, "pending");
        assert!(!quiet.parent().unwrap().exists(), "a one-shot command leaves no state behind");
        drain_calls(&log);
        // Without the file the restart pays the first read again.
        std::fs::remove_file(&file).unwrap();
        let lost = observe_all(std::sync::Mutex::new(EvidenceStore::open(Some(file), now_ms()))).await;
        assert_eq!(lost.len(), cold.len());
    }

    /// The stale-PR sweep and every worker restart are new processes with no
    /// answers of their own, and each used to download every policy file
    /// again for every PR head (about 60 contents reads per five minutes).
    /// A commit the controller's checkout has is read from git: a cold
    /// process and a second head with the same files make no contents or
    /// tree reads. The bytes are still hashed against the compiled policy on
    /// every observation, and a commit git cannot supply is read as before.
    #[tokio::test]
    async fn policy_files_at_a_local_commit_cost_no_contents_reads() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkout");
        let (stale, main) = retained_policy_fixture(&root).await;
        policy_git(&root, &["checkout", "-q", "-f", "-B", "work", &main]).await;
        std::fs::write(root.join("product"), "one").unwrap();
        let first = commit_policy_fixture(&root, "first head").await;
        std::fs::write(root.join("product"), "two").unwrap();
        let second = commit_policy_fixture(&root, "second head").await;
        let absent = "c".repeat(40);
        let heads = serde_json::json!({"1": first, "2": second, "3": stale, "4": absent}).to_string();
        let log = dir.path().join("calls.log");
        let gh = dir.path().join("gh");
        let repo = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let script = format!(r#"#!/usr/bin/env python3
import base64, glob, hashlib, json, os, sys
args = sys.argv[1:]
open({log:?}, 'a').write(' '.join(args) + '\n')
repo, heads, base = {repo:?}, json.loads({heads:?}), {main:?}
def blob(path):
    data = open(os.path.join(repo, path), 'rb').read()
    return hashlib.sha1(b'blob %d\0' % len(data) + data).hexdigest(), data
if args[0] == 'pr':
    print(json.dumps([{{'name': 'rust', 'state': 'PENDING'}}])); sys.exit(8)
rest = args[1].split('/', 3)[3]
if rest.startswith('git/trees/'):
    paths = [os.path.relpath(p, repo) for p in glob.glob(repo + '/.github/workflows/*') + glob.glob(repo + '/scripts/ci-*')]
    print(json.dumps({{'truncated': False, 'tree': [{{'path': p, 'type': 'blob', 'sha': blob(p)[0]}} for p in paths]}}))
elif rest.startswith('contents/'):
    sha, data = blob(rest.split('contents/', 1)[1].split('?', 1)[0])
    print(json.dumps({{'type': 'file', 'encoding': 'base64', 'sha': sha, 'content': base64.b64encode(data).decode()}}))
elif rest.startswith('actions/runs?'):
    print(json.dumps({{'total_count': 0, 'workflow_runs': []}}))
elif rest.startswith('pulls/') and '/files' in rest:
    print(json.dumps([{{'filename': 'src/a.rs'}}]))
elif rest.startswith('pulls/'):
    head = heads[rest.split('/')[1]]
    print(json.dumps({{'head': {{'sha': head}}, 'base': {{'sha': base, 'ref': 'main', 'repo': {{'full_name': 'local/policy'}}}}, 'state': 'open', 'changed_files': 1}}))
else:
    sys.exit(1)
"#, log = log.to_str().unwrap());
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let gh = gh.to_str().unwrap();
        // Every observation is a separate process: a fresh store, no disk.
        let observe_as_new_process = |pr: u64| {
            let (root, log) = (root.clone(), log.clone());
            async move {
                let store = std::sync::Mutex::new(EvidenceStore::open(None, 0));
                let reading = Reading { gh, repository: "local/policy", api: "local/policy", remaining: None,
                    root: Some(&root), store: &store, now: std::time::Instant::now(), backoff: PR_BACKOFF_START, persist: false };
                let evidence = observe_in(&reading, Some(pr), None).await.unwrap();
                (evidence, drain_calls(&log))
            }
        };
        for pr in [1, 2] {
            let (evidence, calls) = observe_as_new_process(pr).await;
            assert_eq!(evidence.state, "pending", "{}", evidence.reason);
            assert!(calls.iter().all(|c| !c.contains("/contents/") && !c.contains("/git/trees/")),
                "PR {pr}: a policy file at a local commit was downloaded: {calls:?}");
            assert!(calls.iter().any(|c| c.contains("/actions/runs?")), "mutable state is still read: {calls:?}");
        }
        // A local read certifies nothing: drifted policy still refuses.
        let (evidence, calls) = observe_as_new_process(3).await;
        assert_eq!(evidence.state, "unknown");
        assert!(evidence.reason.contains("CI policy changed"), "{}", evidence.reason);
        assert!(calls.iter().all(|c| !c.contains("/contents/")), "{calls:?}");
        // A head this checkout cannot fetch falls back to the API, for that
        // commit only; the local base costs nothing.
        let (evidence, calls) = observe_as_new_process(4).await;
        assert_eq!(evidence.state, "pending", "{}", evidence.reason);
        let contents = calls.iter().filter(|c| c.contains("/contents/")).collect::<Vec<_>>();
        assert!(!contents.is_empty() && contents.iter().all(|c| c.ends_with(&format!("?ref={absent}"))), "{calls:?}");
    }

    /// #2929: the disk cache is bounded in age and size, and anything
    /// unreadable is an empty cache, never an error.
    #[test]
    fn the_disk_cache_is_bounded_in_age_and_size_and_tolerates_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cache.json");
        let t0 = 1_800_000_000_000_i64;
        let one = |key: &str| std::iter::once((key.to_owned(), serde_json::json!("digest"))).collect::<serde_json::Map<_, _>>();
        let mut store = EvidenceStore::open(Some(file.clone()), t0);
        store.remember(&one("contents:o/r:old"), t0, true);
        store.remember(&one("contents:o/r:new"), t0 + STORE_MAX_AGE_MS - 1, true);
        assert_eq!(EvidenceStore::open(Some(file.clone()), t0 + STORE_MAX_AGE_MS - 1).snapshot().len(), 2);
        let aged = EvidenceStore::open(Some(file.clone()), t0 + STORE_MAX_AGE_MS);
        assert_eq!(aged.snapshot().keys().collect::<Vec<_>>(), vec!["contents:o/r:new"], "entries end with their age");
        // Past the entry bound the oldest quarter goes, never everything.
        let many = (0..=STORE_BOUND).map(|n| (format!("blob:o/r:{n}"), serde_json::json!(n))).collect::<serde_json::Map<_, _>>();
        let mut store = EvidenceStore::open(Some(file.clone()), t0);
        store.remember(&one("contents:o/r:oldest"), t0, true);
        store.remember(&many, t0 + 1, true);
        let kept = store.snapshot();
        assert_eq!(kept.len(), STORE_BOUND * 3 / 4);
        assert!(!kept.contains_key("contents:o/r:oldest"));
        assert!(std::fs::metadata(&file).unwrap().len() as usize <= STORE_MAX_BYTES);
        // One oversized answer cannot grow the file past its byte bound.
        store.remember(&std::iter::once(("files:o/r:huge".to_owned(), serde_json::json!("x".repeat(STORE_MAX_BYTES)))).collect(), t0 + 2, true);
        assert!(std::fs::metadata(&file).unwrap().len() as usize <= STORE_MAX_BYTES);
        for junk in [&b"{not json"[..], br#"{"version":99,"entries":{"k":[1,"v"]}}"#, br#"{"version":1,"entries":{"k":"v"}}"#] {
            std::fs::write(&file, junk).unwrap();
            assert!(EvidenceStore::open(Some(file.clone()), t0).snapshot().is_empty());
        }
    }

    /// #2929: a moved head is read in full at once, and a spent budget
    /// defers the read without a request.
    #[tokio::test]
    async fn a_held_pr_verdict_never_hides_a_moved_head() {
        let dir = tempfile::tempdir().unwrap();
        let (gh, log) = open_prs_gh(dir.path());
        let store = std::sync::Mutex::new(EvidenceStore::open(None, 0));
        let start = std::time::Instant::now();
        let at = |seconds: u64| start + std::time::Duration::from_secs(seconds);
        observe_in(&reading(&gh, &store, at(0)), Some(1), None).await.unwrap();
        observe_in(&reading(&gh, &store, at(30)), Some(1), None).await.unwrap();
        drain_calls(&log);
        let held = observe_in(&reading(&gh, &store, at(60)), Some(1), None).await.unwrap();
        assert!(held.reused && held.state == "pending");
        assert_eq!(drain_calls(&log).len(), 1);
        // The store believes another head: the reader sees the live one.
        store.lock().unwrap().held.get_mut(&(gh.clone(), "quota/prs".to_owned(), 1)).unwrap().head = "c".repeat(40);
        let fresh = observe_in(&reading(&gh, &store, at(61)), Some(1), None).await.unwrap();
        assert!(!fresh.reused);
        assert_eq!(fresh.head, format!("{:040x}", 0xa01));
        assert_eq!(drain_calls(&log).len(), 5);
        let low = Reading { remaining: Some(gh_budget::DEFAULT_EVIDENCE_FLOOR - 1), ..reading(&gh, &store, at(400)) };
        let deferred = observe_in(&low, Some(1), None).await.unwrap();
        assert_eq!(deferred.state, "unknown");
        assert!(deferred.reason.contains("budget low"), "{}", deferred.reason);
        assert_eq!(drain_calls(&log), Vec::<String>::new());
    }

    fn obs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn a_pending_main_head_inherits_its_newest_green_ancestor() {
        assert_eq!(decide_main(&obs(&[("h", "passed")])), MainVerdict::Green { observed: "h".into() });
        assert_eq!(decide_main(&obs(&[("h", "failed")])), MainVerdict::Red);
        assert_eq!(
            decide_main(&obs(&[("h", "pending"), ("p1", "unknown"), ("p2", "passed")])),
            MainVerdict::Green { observed: "p2".into() }
        );
    }

    #[test]
    fn a_pending_head_over_a_red_ancestor_or_no_evidence_keeps_waiting() {
        assert!(matches!(decide_main(&obs(&[("h", "pending"), ("p1", "failed"), ("p2", "passed")])),
            MainVerdict::Pending(why) if why.contains("p1") && why.contains("failed")));
        assert!(matches!(decide_main(&obs(&[("h", "pending"), ("p1", "pending")])), MainVerdict::Pending(_)));
        assert!(matches!(decide_main(&[]), MainVerdict::Pending(_)));
    }

    /// #3260: a main whose CI policy is newer than this controller's reviewed
    /// policy reads as `unknown` at every commit. That is a rollout wait with
    /// one cure (move the pin), not "main CI unavailable".
    #[test]
    fn a_controller_policy_mismatch_is_rollout_pending_not_unknown() {
        let stale = ROLLOUT_PENDING_STATE;
        assert!(matches!(decide_main(&obs(&[("h", stale), ("p1", stale), ("p2", stale)])),
            MainVerdict::RolloutPending(why) if why.contains("controller rollout pending") && why.contains('h')));
        // An older green commit from before the policy change cannot vouch
        // for a head this controller cannot read.
        assert!(matches!(decide_main(&obs(&[("h", stale), ("p1", "passed")])), MainVerdict::RolloutPending(_)));
        // Any other unknown names its cause instead of a bare "unknown".
        assert!(matches!(decide_main(&obs(&[("h", "unknown: main source moved")])),
            MainVerdict::Pending(why) if why.contains("main source moved") && why.contains("no recently completed main commit")));
    }

    /// #3260: the worker logged "GitHub main CI unavailable ... unknown; no
    /// recently completed main commit" every 30 s for nine hours while main
    /// was green: main had moved its CI policy past the pinned controller.
    /// The read must name the rollout, and wait far longer than 30 s before
    /// asking GitHub again, because only a pin move can change the answer.
    #[tokio::test]
    async fn main_past_the_controller_policy_names_the_rollout_and_backs_off() {
        let dir = tempfile::tempdir().unwrap();
        let (gh, log) = pending_main_gh(dir.path());
        // Its own repository: the worker-wide immutable-read cache must not
        // answer with another test's (undrifted) policy digests.
        main_lineage(dir.path(), '1', "23456789");
        std::fs::write(dir.path().join("policy-drift"), "").unwrap();
        let mut watch = MainWatch::default();
        let start = std::time::Instant::now();
        let error = main_status_with(dir.path(), &gh, "rollout/fixture", Some(5_000), start, &mut watch)
            .await.err().expect("a controller behind main's CI policy cannot read main");
        let text = format!("{error:#}");
        assert!(text.contains(CONTROLLER_ROLLOUT_PENDING), "{text}");
        assert!(!text.contains("no recently completed main commit"), "{text}");
        assert_eq!(super::super::infra_failure_reason(&text), Some("controller CI policy rollout pending"), "{text}");
        assert!(error.downcast_ref::<HeldMainRead>().is_none(), "a fresh read is logged: {text}");
        drain_calls(&log);
        // Ten minutes of 30 s ticks: the same named answer, no GitHub call,
        // and each one marked as held so the caller does not re-log it.
        for n in 1..20u32 {
            let error = main_status_with(dir.path(), &gh, "rollout/fixture", Some(5_000), start + std::time::Duration::from_secs(30) * n, &mut watch)
                .await.err().unwrap();
            assert!(format!("{error:#}").contains("controller rollout pending"), "{error:#}");
            assert!(error.downcast_ref::<HeldMainRead>().is_some(), "{error:#}");
        }
        assert_eq!(drain_calls(&log), Vec::<String>::new(), "no re-poll inside the rollout backoff");
    }

    async fn policy_git(root: &Path, args: &[&str]) -> String {
        let (ok, stdout, stderr) = run("git", args, root).await.unwrap();
        assert!(ok, "{args:?}: {stderr}");
        stdout.trim().into()
    }
    async fn commit_policy_fixture(root: &Path, message: &str) -> String {
        policy_git(root, &["add", "-A"]).await;
        policy_git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                message,
            ],
        )
        .await;
        policy_git(root, &["rev-parse", "HEAD"]).await
    }
    async fn retained_policy_fixture(root: &Path) -> (String, String) {
        use sha2::{Digest, Sha256};
        std::fs::create_dir(root).unwrap();
        policy_git(root, &["init", "-q", "-b", "main"]).await;
        let contract: Value = serde_json::from_str(CONTRACT).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for path in contract["workflows"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .chain([
                "scripts/ci-contract.py",
                "scripts/ci-contract.json",
                "scripts/ci-apt-install.py",
                "scripts/ci-pinned-tools.py",
            ])
        {
            let destination = root.join(path);
            std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
            std::fs::copy(source.join(path), destination).unwrap();
        }
        let path = ".github/workflows/apple-notes.yml";
        let current = std::fs::read(root.join(path)).unwrap();
        let mut legacy = current.clone();
        legacy.extend_from_slice(b"\n# previous reviewed policy\n");
        std::fs::write(root.join(path), &legacy).unwrap();
        let mut older = contract.clone();
        older["workflows"][path]["sha256"] = format!("{:x}", Sha256::digest(&legacy)).into();
        std::fs::write(
            root.join("scripts/ci-contract.json"),
            serde_json::to_vec_pretty(&older).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("product"), "before").unwrap();
        let old = commit_policy_fixture(root, "older reviewed base").await;
        std::fs::write(root.join(path), current).unwrap();
        std::fs::write(root.join("scripts/ci-contract.json"), CONTRACT).unwrap();
        let main = commit_policy_fixture(root, "current reviewed policy").await;
        policy_git(root, &["update-ref", "refs/remotes/origin/main", &main]).await;
        policy_git(root, &["checkout", "-q", "-b", "candidate", &old]).await;
        std::fs::write(root.join("product"), "preserved fix").unwrap();
        policy_git(root, &["add", "product"]).await;
        (old, main)
    }
    #[tokio::test]
    async fn inherited_policy_drift_requests_reconciliation_without_blessing_stale_ci() {
        let directory = augmentagent_test_support::canonical_tempdir("hosted-ci-policy-").unwrap();
        let root = directory.path().join("repo");
        let (old, main) = retained_policy_fixture(&root).await;
        let audit = test_resource_audit(directory.path());
        let before = policy_git(&root, &["write-tree"]).await;
        let error = preflight(&root, &audit).await.unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("retained candidate requires reviewed-main reconciliation"),
            "wrong custody for inherited policy: {error:#}"
        );
        assert!(
            error.downcast_ref::<AwaitingHostedCi>().is_none(),
            "stale policy must not grant publication/verification"
        );
        assert_eq!(policy_git(&root, &["write-tree"]).await, before);
        assert_eq!(policy_git(&root, &["rev-parse", "HEAD"]).await, old);
        assert_eq!(policy_git(&root, &["rev-parse", "origin/main"]).await, main);
        assert_eq!(
            std::fs::read_to_string(root.join("product")).unwrap(),
            "preserved fix"
        );
    }

    /// #2572: #2566 added `.github/workflows/security.yml` to main while the
    /// pinned worker still carried the older contract. Every candidate that
    /// contained main then failed preflight with "workflow inventory changed",
    /// and the gate spent repair rounds pushing empty commits for a failure
    /// no candidate can fix. Main failing this controller's own policy is a
    /// controller-rollout wait: bounded infrastructure, never a code repair,
    /// and still never a passing gate.
    #[tokio::test]
    async fn main_ahead_of_the_controller_policy_is_a_rollout_wait_not_a_repair() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        retained_policy_fixture(&root).await;
        policy_git(&root, &["checkout", "-q", "-f", "main"]).await;
        let workflow = root.join(".github/workflows/security-scan-fixture.yml");
        std::fs::write(&workflow, "name: security\non: [pull_request]\n").unwrap();
        let main = commit_policy_fixture(&root, "main adds a workflow the controller has not reviewed").await;
        policy_git(&root, &["update-ref", "refs/remotes/origin/main", &main]).await;
        policy_git(&root, &["checkout", "-q", "-b", "merged-candidate", &main]).await;
        std::fs::write(root.join("product"), "fix merged with current main").unwrap();
        policy_git(&root, &["add", "product"]).await;
        let audit = test_resource_audit(directory.path());
        let error = preflight(&root, &audit).await.unwrap_err();
        let text = format!("{error:#}");
        assert!(error.downcast_ref::<AwaitingHostedCi>().is_none(), "stale controller must not grant verification: {text}");
        assert!(error.downcast_ref::<MainPolicyReconciliation>().is_none(), "merging main cannot cure it: {text}");
        assert_eq!(super::super::infra_failure_reason(&text), Some("controller CI policy rollout pending"),
            "a controller behind main is a bounded wait: {text}");
        assert!(!super::super::gate_repair_wanted(0, 3, &text, false), "no repair round for a controller rollout: {text}");
    }

    #[tokio::test]
    async fn candidate_policy_edits_cannot_masquerade_as_inherited_drift() {
        use sha2::{Digest, Sha256};
        let directory = augmentagent_test_support::canonical_tempdir("hosted-ci-policy-").unwrap();
        let root = directory.path().join("repo");
        retained_policy_fixture(&root).await;
        let path = ".github/workflows/apple-notes.yml";
        let mut bytes = std::fs::read(root.join(path)).unwrap();
        bytes.extend_from_slice(b"# candidate edit\n");
        std::fs::write(root.join(path), &bytes).unwrap();
        let mut contract: Value =
            serde_json::from_slice(&std::fs::read(root.join("scripts/ci-contract.json")).unwrap())
                .unwrap();
        contract["workflows"][path]["sha256"] = format!("{:x}", Sha256::digest(&bytes)).into();
        std::fs::write(
            root.join("scripts/ci-contract.json"),
            serde_json::to_vec_pretty(&contract).unwrap(),
        )
        .unwrap();
        policy_git(&root, &["add", path, "scripts/ci-contract.json"]).await;
        let audit = test_resource_audit(directory.path());
        let error = preflight(&root, &audit).await.unwrap_err();
        assert!(
            error.downcast_ref::<MainPolicyReconciliation>().is_none(),
            "candidate edits must not be called inherited policy"
        );
        assert!(error.downcast_ref::<AwaitingHostedCi>().is_none());
        // #2572: main still matches the controller, so the candidate's own
        // edit is code the builder must answer for, never a rollout wait.
        assert_eq!(super::super::infra_failure_reason(&format!("{error:#}")), None);
    }
    #[tokio::test]
    async fn unreviewed_main_policy_cannot_supply_reconciliation_authority() {
        let directory = augmentagent_test_support::canonical_tempdir("hosted-ci-policy-").unwrap();
        let root = directory.path().join("repo");
        let (old, _) = retained_policy_fixture(&root).await;
        let path = ".github/workflows/apple-notes.yml";
        let original = std::fs::read(root.join(path)).unwrap();
        let mut bytes = original.clone();
        bytes.extend_from_slice(b"# not in deployed controller\n");
        std::fs::write(root.join(path), bytes).unwrap();
        policy_git(&root, &["add", path]).await;
        let tree = policy_git(&root, &["write-tree"]).await;
        let future = policy_git(
            &root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit-tree",
                &tree,
                "-p",
                &old,
                "-m",
                "future policy",
            ],
        )
        .await;
        policy_git(&root, &["update-ref", "refs/remotes/origin/main", &future]).await;
        std::fs::write(root.join(path), original).unwrap();
        policy_git(&root, &["add", path]).await;
        let audit = test_resource_audit(directory.path());
        let error = preflight(&root, &audit).await.unwrap_err();
        assert!(error.downcast_ref::<MainPolicyReconciliation>().is_none());
        assert!(error.downcast_ref::<AwaitingHostedCi>().is_none());
    }

    #[tokio::test]
    async fn legacy_parked_policy_drift_gets_a_same_day_reconciliation_without_state_edits() {
        use crate::autoship_workflow::{Binding, NextAction, Stage, WorkflowStore};
        let directory = augmentagent_test_support::canonical_tempdir("hosted-ci-policy-").unwrap();
        let root = directory.path().join("repo");
        retained_policy_fixture(&root).await;
        let head = commit_policy_fixture(&root, "preserved candidate").await;
        let path = directory.path().join("workflow.db");
        let mut store = WorkflowStore::open(&path).unwrap();
        let id = "owner/repo#7";
        store
            .register(
                id,
                "candidate",
                Binding {
                    head: head.clone(),
                    contract: "contract".into(),
                    evidence_hash: "evidence".into(),
                },
                1,
            )
            .unwrap();
        let lease = store
            .claim(id, "previous-worker", 2, 1000)
            .unwrap()
            .unwrap();
        store
            .attach_pr_in_repo(&lease, "owner/repo", 42, 3)
            .unwrap();
        let mut checkpoint = store.snapshot(id).unwrap().unwrap().checkpoint;
        checkpoint.stage = Stage::Reconcile;
        checkpoint.next = NextAction {
            reason: "draft_parked".into(),
            action: "resume".into(),
            eligible_at_ms: 4,
        };
        store.checkpoint(&lease, &checkpoint, 4).unwrap();
        store.release(&lease, 5).unwrap();
        let candidate = adoption::AdoptedPr {
            repository: "owner/repo".into(),
            pr: 42,
            source_issue: Some(7),
            branch: "candidate".into(),
            head,
            base: "main".into(),
            author: "owner".into(),
            title: "ordinary fix".into(),
            body: "source issue".into(),
            dependency: adoption::Dependency::Main,
        };
        let candidates = [candidate];
        let before = store.snapshot(id).unwrap().unwrap();
        let mut ledger = AttemptLedger::default();
        ledger.mark(1, 7);
        let retries = adoption::policy_reconciliation_retries(&root, &path, &candidates, 10)
            .await
            .unwrap();
        assert_eq!(
            adoption::select_linked_with_retries(
                &candidates,
                &ledger,
                1,
                &Default::default(),
                None,
                0,
                &retries
            )
            .map(|p| p.0),
            Some(42),
            "inherited CI policy must not wait for the next UTC day"
        );
        assert_eq!(
            store.snapshot(id).unwrap().unwrap(),
            before,
            "eligibility observation must not edit workflow state or accounting"
        );
        store
            .set_owner_pause(id, "github:owner", 0, true, 11)
            .unwrap();
        assert!(
            adoption::policy_reconciliation_retries(&root, &path, &candidates, 12)
                .await
                .unwrap()
                .is_empty()
        );
        store
            .set_owner_pause(id, "github:owner", 1, false, 13)
            .unwrap();
        let lease = store
            .claim_productive(id, "resuming-worker", 20, 1000)
            .unwrap()
            .unwrap();
        let mut checkpoint = store.snapshot(id).unwrap().unwrap().checkpoint;
        checkpoint.next = NextAction {
            reason: "resume_started".into(),
            action: "reconcile_main".into(),
            eligible_at_ms: 20,
        };
        store.checkpoint(&lease, &checkpoint, 21).unwrap();
        store.release(&lease, 22).unwrap();
        assert!(
            adoption::policy_reconciliation_retries(&root, &path, &candidates, 23)
                .await
                .unwrap()
                .is_empty(),
            "unchanged policy after a started attempt must not buy another same-day retry"
        );
    }

    #[tokio::test]
    async fn prepublication_requires_a_checkout_without_claiming_a_passing_gate() {
        let directory = augmentagent_test_support::canonical_tempdir("hosted-ci-preflight-").unwrap();
        let audit = test_resource_audit(directory.path());
        let error = preflight(directory.path(), &audit).await.unwrap_err();
        assert!(error.downcast_ref::<AwaitingHostedCi>().is_none());
    }
}
