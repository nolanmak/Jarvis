//! Recover uncertain GitHub creation before attempting another publication.
use super::*;
use crate::autoship_workflow::OperationKind;
#[path = "self_improve_publication_checkout.rs"]
mod checkout;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Published {
    pub number: u64,
    pub url: String,
}

#[async_trait::async_trait]
trait Github: Send {
    async fn call(&mut self, args: &[&str]) -> Result<String>;
    async fn authorize_new_merge(&mut self,_repository:&str,_pr:u64)->Result<()> {
        anyhow::bail!("new merge routing context unavailable")
    }
}
struct Transport<'a> {
    root:&'a Path,
    guard:&'a workflow::WorkflowGuard,
    issue:u64,
    automatic:bool,
}
#[async_trait::async_trait]
impl Github for Transport<'_> {
    async fn call(&mut self, args: &[&str]) -> Result<String> {
        if args.starts_with(&["pr", "create"]) {
            self.guard.validate_binding(self.guard.binding()).await?;
            if self.automatic && !manual_routing::issue_allowed(self.root,self.guard.repository(),self.issue).await {
                return Err(manual_routing::Hold.into());
            }
            // Binding/routing reads may outlive an owner control change.
            self.guard.validate_note_dispatch()?;
        }
        let (ok, out, err) = run(&gh_bin(), args, self.root).await?;
        anyhow::ensure!(ok, "GitHub publication call failed: {err}");
        Ok(out)
    }
}

async fn find(github: &mut impl Github, branch: &str, head: &str) -> Result<Option<Published>> {
    let mut limit = 100usize;
    let rows: Vec<serde_json::Value> = loop {
        let raw = github
            .call(&[
                "pr",
                "list",
                "--head",
                branch,
                "--state",
                "all",
                "--limit",
                &limit.to_string(),
                "--json",
                "number,url,headRefOid,headRefName,baseRefName,isCrossRepository,state",
            ])
            .await?;
        let page: Vec<serde_json::Value> = serde_json::from_str(&raw)?;
        if page.len() < limit {
            break page;
        }
        anyhow::ensure!(limit < 12800, "publication history exceeds bounded reconciliation; refusing creation from incomplete history");
        limit *= 2;
    };
    let mut found = None;
    for row in rows {
        if row["headRefName"] != branch || row["isCrossRepository"] != false {
            continue;
        }
        let base=row["baseRefName"].as_str().filter(|base|!base.is_empty()).context("missing publication base identity")?;
        if base!="main" { continue; }
        let state = row["state"].as_str().context("missing PR state")?;
        anyhow::ensure!(
            state != "CLOSED",
            "prior publication was closed; reconcile that PR before creating another"
        );
        if state == "OPEN" {
            anyhow::ensure!(
                row["headRefOid"] == head,
                "open PR head changed; reconcile before publication"
            );
        } else if state != "MERGED" || row["headRefOid"] != head {
            continue;
        }
        let number = row["number"].as_u64().context("missing PR number")?;
        let url = row["url"].as_str().context("missing PR URL")?.to_owned();
        anyhow::ensure!(found.is_none(), "ambiguous publication identity");
        found = Some(Published { number, url });
    }
    Ok(found)
}

async fn create_or_reconcile(
    github: &mut impl Github,
    branch: &str,
    head: &str,
    args: &[&str],
) -> Result<Published> {
    if let Some(found) = find(github, branch, head).await? {
        return Ok(found);
    }
    // Neither an error nor a successful CLI response establishes remote state.
    // Always query GitHub after the request, including a lost response.
    let result = github.call(args).await;
    // GitHub creation and list visibility are not atomic. Never re-create while
    // observing a successful or lost response; retry only the read.
    let mut lookup_error = None;
    for attempt in 0..3 {
        match find(github,branch,head).await {
            Ok(Some(found))=>return Ok(found),
            Ok(None)=>(),
            Err(error)=>lookup_error=Some(error),
        }
        if attempt < 2 { tokio::time::sleep(std::time::Duration::from_millis(100*(attempt+1))).await; }
    }
    if let Some(error)=lookup_error { return Err(error.context("publication not observed; intent retained for retry")); }
    match result {
        Err(error) => Err(error.context("publication not observed; intent retained for retry")),
        Ok(_) => anyhow::bail!("publication response not confirmed; intent retained for retry"),
    }
}

#[derive(serde::Serialize,serde::Deserialize)]
struct PendingPublication {
    repository:String,worktree:PathBuf,issue:u64,branch:String,head:String,
    contract:String,environment:String,args:Vec<String>,
    #[serde(default="default_automatic_publication")]
    automatic:bool,
}
// Older retained requests never acquire a manual-routing bypass on upgrade.
fn default_automatic_publication()->bool {true}

struct GitPushRead<'a> {root:&'a Path,accessible:std::collections::BTreeSet<String>}
impl<'a> GitPushRead<'a> {
    fn new(root:&'a Path)->Self {Self {root,accessible:std::collections::BTreeSet::new()}}
    async fn head_at(&mut self,destination:&str,reference:&str)->Result<Option<String>> {
        let repository=repository_identity::Policy::from_env()?.origin(destination)?.context("network Push identity unavailable")?.to_ascii_lowercase();
        let head=self.query(destination,reference).await?;
        if head.is_some() {self.accessible.insert(repository);return Ok(head);}
        // A 404 may hide an inaccessible private repository. A successful Git
        // ref read, not generic repository metadata, establishes data access.
        if !self.accessible.contains(&repository) {
            anyhow::ensure!(reference!="refs/heads/main" && self.query(destination,"refs/heads/main").await?.is_some(),
                "Git-data access unavailable; ref absence is not established");
            self.accessible.insert(repository);
        }
        Ok(None)
    }
    async fn query(&self,destination:&str,reference:&str)->Result<Option<String>> {
        let repository=repository_identity::Policy::from_env()?.origin(destination)?.context("network Push identity unavailable")?;
        let (owner,repository)=repository.split_once('/').context("network Push identity malformed")?;
        let reference=reference.strip_prefix("refs/").context("Push reference malformed")?;
        // Observe the verified destination through its authoritative GitHub
        // identity. Reusing a resolved URL as a Git input could apply URL
        // rewrites a second time and read a different transport destination.
        let mut endpoint=reqwest::Url::parse("https://api.github.com/")?;
        endpoint.path_segments_mut().map_err(|_|anyhow::anyhow!("Push endpoint unavailable"))?
            .extend(["repos",owner,repository,"git","ref"]).extend(reference.split('/'));
        let (ok,raw,_)=run(&gh_bin(),&["api",endpoint.as_str(),"--include","--jq",".object.sha"],self.root).await?;
        observed_push_head(ok,&raw)
    }
}
// HTTP decoding only. A 404 becomes ref absence only after head_at proves
// Git-data access; transport/rate-limit failures stop the bounded batch.
fn observed_push_head(ok:bool,raw:&str)->Result<Option<String>> {
    anyhow::ensure!(raw.len()<=32768,"Push observation response exceeds bound");
    let (headers,body)=raw.split_once("\r\n\r\n").or_else(||raw.split_once("\n\n"))
        .context("Push observation response malformed")?;
    let mut lines=headers.lines();
    let status=lines.next().context("Push observation status missing")?;
    let mut status=status.split_whitespace();
    anyhow::ensure!(matches!(status.next(),Some("HTTP/1.0"|"HTTP/1.1"|"HTTP/2.0"|"HTTP/2")),"Push observation protocol malformed");
    let code=status.next().context("Push observation code missing")?;
    anyhow::ensure!(!lines.any(|line|line.starts_with("HTTP/")),"Push observation status ambiguous");
    if code=="404" {return Ok(None);}
    anyhow::ensure!(ok && code=="200","Push destination observation unavailable");
    let head=body.trim();
    anyhow::ensure!(matches!(head.len(),40|64) && head.bytes().all(|byte|byte.is_ascii_hexdigit()),"Push observation head malformed");
    Ok(Some(head.to_owned()))
}
pub(super) async fn read_bound_push_head(root:&Path,destination:&str,reference:&str)->Result<Option<String>> {
    GitPushRead::new(root).head_at(destination,reference).await
}
fn verified_push_destination<'a>(repository:&str,destinations:&'a [String])->Option<&'a str> {
    let [destination]=destinations else {return None};
    let policy=repository_identity::Policy::from_env().ok()?;
    let identity=policy.origin(destination).ok().flatten()?;
    (identity==policy.canonical(repository).ok()?).then_some(destination.as_str())
}

/// The fresh pipeline calls this before its linked-PR dedup return.
pub(super) async fn claimed_after_reconcile(repo:&Path,issue:u64,dry_run:bool)->Result<bool> {
    // Only observe already-dispatched pushes here. This early dedup boundary
    // does not gain authority to create another PR for a different workflow.
    if !dry_run && crate::autoship_workflow::WorkflowStore::open_read_only(&workflow::path())?.is_some() {
        let repository=workflow::canonical_repository(repo).await?;
        let mut store=crate::autoship_workflow::WorkflowStore::open(&workflow::path())?;
        observe_pushes(repo,&repository,&mut store).await?;
    }
    // #2408: own-PR continuations are routed to the PR lane before this, so
    // the fresh issue pipeline never builds for an issue with an open PR.
    has_open_agent_pr(repo,issue).await
}

/// This lane spends no model calls and runs independently of builder capacity.
pub(super) async fn reconcile_pending(repo:&Path,dry_run:bool)->Result<()> {
    if dry_run { return Ok(()); }
    let repository=workflow::canonical_repository(repo).await?;
    let mut store=crate::autoship_workflow::WorkflowStore::open(&workflow::path())?;
    observe_pushes(repo,&repository,&mut store).await?;
    for (id,raw) in store.pending_publications(&repository)? {
        if let Err(error)=reconcile_one(repo,&repository,&mut store,&id,&raw).await {
            warn!(workflow=%id,"pending publication reconciliation deferred: {error:#}");
        }
    }
    Ok(())
}
async fn observe_pushes(repo:&Path,repository:&str,store:&mut crate::autoship_workflow::WorkflowStore)->Result<()> {
    observe_pushes_with(repo,repository,store,&mut GitPushRead::new(repo)).await
}
#[async_trait::async_trait]
trait PushReader {
    async fn read(&mut self,destination:&str,reference:&str)->Result<Option<String>>;
}
#[async_trait::async_trait]
impl PushReader for GitPushRead<'_> {
    async fn read(&mut self,destination:&str,reference:&str)->Result<Option<String>> {self.head_at(destination,reference).await}
}
async fn observe_pushes_with(repo:&Path,repository:&str,store:&mut crate::autoship_workflow::WorkflowStore,reader:&mut impl PushReader)->Result<()> {
    let pending=store.pending_push_observations(repository,chrono::Utc::now().timestamp_millis(),32)?;
    for pending in pending {
        let destinations=[pending.destination().to_owned()];
        let Some(destination)=verified_push_destination(repository,&destinations) else {continue};
        let reference=pending.reference();
        let (valid,_,_)=run("git",&["check-ref-format",&reference],repo).await?;
        if !valid {continue;}
        let head=match reader.read(destination,&reference).await {Ok(Some(head))=>head,Ok(None)=>continue,Err(_)=>{store.defer_push_observation_after(&pending)?;break}};
        if head!=pending.head() {continue;}
        if store.observe_idle_push(&pending,&head,chrono::Utc::now().timestamp_millis())? {
            info!(workflow=%pending.workflow(),"observed prior Push without dispatching or claiming a work turn");
        }
    }
    Ok(())
}
async fn reconcile_one(repo:&Path,repository:&str,store:&mut crate::autoship_workflow::WorkflowStore,id:&str,raw:&str)->Result<()> {
        let request:PendingPublication=serde_json::from_str(&raw)?;
        anyhow::ensure!(request.repository==repository && id==crate::autoship_workflow::workflow_id(&repository,request.issue)?,"publication identity mismatch");
        let Some(snapshot)=store.snapshot(&id)? else {return Ok(())};
        let now=chrono::Utc::now().timestamp_millis();
        if snapshot.lease_until_ms>now || snapshot.checkpoint.next.eligible_at_ms>now {return Ok(());}
        if !checkout::recover(repo,&workflow::path(),store,id,&request).await? {return Ok(());}
        let acquired=workflow::WorkflowGuard::acquire(workflow::Start {
            repo_root:repo,worktree:&request.worktree,repository:&repository,source_issue:Some(request.issue),pr:snapshot.pr,
            branch:&request.branch,contract:&request.contract,environment:&request.environment,
        }).await;
        let mut guard=match acquired {Ok(Some(guard))=>guard,Ok(None)=>return Ok(()),Err(error)=>{
            warn!(workflow=%id,"pending publication lease/evidence unavailable: {error:#}");return Ok(());
        }};
        if guard.binding().head != request.head {
            guard.forget_publication()?;
            guard.transition(crate::autoship_workflow::Stage::Reconcile,"pending_publication_candidate_changed","reverify_candidate",now).await?;
            guard.finish()?;return Ok(());
        }
        let pending_push=guard.pending_operations()?.iter().any(|operation|operation.kind==OperationKind::Push);
        if pending_push && !store.retryable_bound_push(&id)? {guard.finish()?;return Ok(());}
        // #2279 — a retained request whose push failed before any dispatch
        // (destination, identity, transport) has no Push intent and stays at
        // `publish / publishing_revision / push`. Push the exact retained head
        // now; the compare-and-swap push observes an already-landed head
        // without dispatching again. A finished push (creation uncertain) is
        // never repeated.
        let push_unfinished=snapshot.checkpoint.stage==crate::autoship_workflow::Stage::Publish
            && snapshot.checkpoint.next.reason=="publishing_revision" && snapshot.checkpoint.next.action=="push"
            && !store.pushed_head(&id,&request.head)?;
        if pending_push || push_unfinished {
            if let Err(error)=guard.push_fresh(repo,&request.branch,request.automatic).await {
                if error.downcast_ref::<manual_routing::Hold>().is_some() || linked_claims::report(&error).is_some() {
                    guard.finish()?;return Ok(());
                }
                guard.transition(crate::autoship_workflow::Stage::Publish,"publishing_revision","push",now+60_000).await?;
                guard.finish()?;
                return Err(error.context("retained publication push deferred; candidate and intent preserved"));
            }
        }
        let result=publish(&guard,&request.worktree,&request.branch,&request.head,request.issue,
            &request.args.iter().map(String::as_str).collect::<Vec<_>>(),request.automatic).await;
        match result {
            Ok(pr)=> {
                let verdict=store.current_reviews(&id)?.into_iter().filter(|review|review.approved)
                    .find_map(|review|serde_json::from_str::<RecordedVerdict>(&review.evidence).ok());
                opened_prs::record(request.issue,pr.number,&request.head,verdict);
                info!(pr=pr.number,"reconciled pending publication without rebuilding");
            }
            Err(error)=> {
                if linked_claims::report(&error).is_some() {guard.finish()?;return Ok(());}
                if error.downcast_ref::<manual_routing::Hold>().is_some() {
                    guard.transition(crate::autoship_workflow::Stage::Held,"automatic_pr_routing_held","retry_automatic_pr_routing",now+300_000).await?;
                    guard.finish()?;return Ok(());
                }
                guard.transition(crate::autoship_workflow::Stage::Publish,"remote_publication_unconfirmed","await_publication_reconcile",now+60_000).await?;
                warn!(workflow=%id,"publication reconciliation deferred: {error:#}");
            }
        }
        guard.finish()?;
    Ok(())
}
pub(super) async fn pending_issue(repo:&Path,issue:u64)->Result<bool> {
    let Some(store)=crate::autoship_workflow::WorkflowStore::open_read_only(&workflow::path())? else {return Ok(false)};
    if !store.has_any_pending_publications()? {return Ok(false);}
    let repository=workflow::canonical_repository(repo).await?;
    store.has_pending_publication(&crate::autoship_workflow::workflow_id(&repository,issue)?)
}

fn response_pr(repository:&str,response:&str)->Option<u64> {
    response.trim().strip_prefix(&format!("https://github.com/{repository}/pull/"))?
        .parse::<u64>().ok().filter(|number|*number>0)
}
async fn direct_publication(github:&mut impl Github,number:u64,branch:&str,head:&str)->Result<Published> {
    let row:serde_json::Value=serde_json::from_str(&github.call(&["pr","view",&number.to_string(),
        "--json","number,url,state,headRefName,headRefOid,baseRefName,isCrossRepository"]).await?)?;
    anyhow::ensure!(row["number"].as_u64()==Some(number) && row["headRefName"]==branch
        && row["headRefOid"]==head && row["baseRefName"]=="main" && row["isCrossRepository"]==false,
        "known publication identity changed; reconcile without creating another PR");
    // A closed known PR remains the one workflow publication. Source lifecycle
    // owns retirement; visibility or closure never licenses a replacement.
    anyhow::ensure!(["OPEN","CLOSED","MERGED"].iter().any(|state|row["state"]==*state),"unknown publication state");
    Ok(Published {number,url:row["url"].as_str().context("missing publication URL")?.into()})
}
async fn creation_facts(github:&mut impl Github,repository:&str,issue:u64,branch:&str,head:&str,args:&[&str])->Result<()> {
    anyhow::ensure!(args.starts_with(&["pr","create"])
        && args.windows(2).filter(|pair|pair[0]=="--head").map(|pair|pair[1]).collect::<Vec<_>>()==vec![branch]
        && args.windows(2).filter(|pair|pair[0]=="--base").map(|pair|pair[1]).collect::<Vec<_>>()==vec!["main"]
        && !args.iter().any(|arg|matches!(*arg,"--repo"|"-R")),"publication must retain the exact head/base identity");
    let source:serde_json::Value=serde_json::from_str(&github.call(&["issue","view",&issue.to_string(),"--json","state"]).await?)?;
    anyhow::ensure!(source["state"]=="OPEN","source issue is closed; reconcile existing publication only");
    let remote:serde_json::Value=serde_json::from_str(&github.call(&["api",&format!("repos/{repository}/git/ref/heads/{branch}")]).await?)?;
    anyhow::ensure!(remote["object"]["sha"]==head,"remote publication branch changed; reverify before creating");
    Ok(())
}

/// Durable publication intent for the exact checkpointed candidate. Saved
/// before the first remote effect, so a candidate that was built and verified
/// but could not be pushed (#2279) is retried by free reconciliation instead
/// of waiting for the picker or being rebuilt from scope.
fn retain_publication(guard:&workflow::WorkflowGuard,worktree:&Path,branch:&str,head:&str,issue:u64,args:&[&str],automatic:bool)->Result<()> {
    anyhow::ensure!(
        head == guard.binding().head,
        "publication head is not the checkpointed candidate"
    );
    let (repository,retained,contract,environment)=guard.publication_inputs();
    anyhow::ensure!(retained==worktree,"publication worktree differs from workflow");
    guard.save_publication(&serde_json::to_string(&PendingPublication {repository:repository.into(),worktree:worktree.into(),issue,
        branch:branch.into(),head:head.into(),contract:contract.into(),environment:environment.into(),automatic,args:args.iter().map(|v|(*v).into()).collect()})?)
}

/// #2279 — the fresh pipeline's push: record the complete publication request
/// first, then push. A failed push leaves a retained intent that
/// `reconcile_pending` pushes and publishes once the cause is fixed, without
/// another build, scope or model call.
pub(super) async fn push_retained(
    guard:&mut workflow::WorkflowGuard,repo:&Path,worktree:&Path,branch:&str,head:&str,issue:u64,args:&[&str],automatic:bool,
)->Result<String> {
    guard.checkpoint_publication_candidate(head).await?;
    retain_publication(guard,worktree,branch,head,issue,args,automatic)?;
    guard.push_fresh(repo,branch,automatic).await
}

pub(super) async fn publish(
    guard: &workflow::WorkflowGuard,
    worktree: &Path,
    branch: &str,
    head: &str,
    issue:u64,
    args: &[&str],
    automatic:bool,
) -> Result<Published> {
    retain_publication(guard,worktree,branch,head,issue,args,automatic)?;
    let repository=guard.publication_inputs().0;
    let operation = guard.intent(OperationKind::CreatePr)?;
    guard.validate_binding(guard.binding()).await?;
    // Direct identity survives the crash window after observe_remote commits
    // but before the pending index is removed. Do not regress to list-only
    // visibility after a completed operation (including a lost create reply).
    let known=guard.publication_dispatch(&operation)?.and_then(|(_,_,number)|number)
        .or_else(||operation.receipt.as_deref().and_then(|receipt|receipt.strip_prefix("github-pr:"))
            .and_then(|number|number.parse::<u64>().ok()).filter(|number|*number>0));
    let result = if let Some(number)=known {
        direct_publication(&mut Transport {root:worktree,guard,issue,automatic},number,branch,head).await?
    } else if operation.receipt.is_some() {
        // A completed identity can never create another PR, even if it was
        // subsequently closed or its head changed.
        find(&mut Transport {root:worktree,guard,issue,automatic}, branch, head)
            .await?
            .context("published workflow needs PR reconciliation; refusing duplicate creation")?
    } else {
        let mut github=Transport {root:worktree,guard,issue,automatic};
        if let Some(found)=find(&mut github,branch,head).await? {
            found
        } else {
            creation_facts(&mut github,repository,issue,branch,head,args).await?;
            guard.require_fresh_issue(worktree).await?;
            // GitHub rejects a second OPEN PR for the same repository/head/base.
            // Full open/closed/merged history above guards already-known terminal
            // publications. Retry the identical identity after bounded backoff;
            // do not claim clientMutationId supplies server idempotency.
            guard.reserve_publication_dispatch(&operation)?;
            let response=github.call(args).await;
            if let Ok(raw)=&response {
                if let Some(number)=response_pr(repository,raw) {
                    guard.record_publication_identity(&operation,number)?;
                    let found=direct_publication(&mut github,number,branch,head).await?;
                    guard.observe_remote(&operation,&format!("github-pr:{}",found.number),Some(found.number))?;
                    guard.forget_publication()?;
                    return Ok(found);
                }
            }
            let mut found=None;
            for attempt in 0..3 {
                if let Ok(Some(value))=find(&mut github,branch,head).await {found=Some(value);break;}
                if attempt<2 {tokio::time::sleep(std::time::Duration::from_millis(100*(attempt+1))).await;}
            }
            match found {
                Some(found)=>found,
                None=>return Err(response.err().unwrap_or_else(||anyhow::anyhow!("publication response not yet visible"))
                    .context("publication intent retained; free same-identity reconciliation will retry")),
            }
        }
    };
    guard.observe_remote(
        &operation,
        &format!("github-pr:{}", result.number),
        Some(result.number),
    )?;
    guard.forget_publication()?;
    Ok(result)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(super) struct MergeMutationReceipt {
    pub expected_head: String,
    pub pr_number: u64,
    pub pr_node_id: String,
    pub merge_commit: String,
    pub merged_by: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_mutation_id: String,
    /// Present only for independently read immutable commit proof. This is
    /// local operation attribution, never a fabricated server mutation echo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_marker_operation: Option<String>,
    #[serde(default)]
    pub merged_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_message: Option<String>,
}
struct MergeTransport<'a> {
    root:&'a Path,
    routing:Option<MergeRouting>,
}
#[async_trait::async_trait]
impl Github for MergeTransport<'_> {
    async fn call(&mut self, args: &[&str]) -> Result<String> {
        let (ok, out, error) = run(&gh_bin(), args, self.root).await?;
        merge_transport_output(ok, out, &error, args.starts_with(&["api", "graphql"]))
    }
    async fn authorize_new_merge(&mut self,repository:&str,pr:u64)->Result<()> {
        let routing=self.routing.context("observation-only merge transport cannot dispatch")?;
        if routing.automatic && !manual_routing::allowed(self.root,repository,pr,routing.source_issue).await {
            return Err(manual_routing::Hold.into());
        }
        Ok(())
    }
}
fn merge_transport_output(ok: bool, out: String, error: &str, graphql: bool) -> Result<String> {
    // gh exits nonzero for GraphQL errors while still returning the original
    // JSON response. Preserve that evidence; exit status alone is not proof
    // that a mutation failed before execution.
    let response = graphql && serde_json::from_str::<serde_json::Value>(&out).ok()
        .is_some_and(|value| value.is_object() && (value.get("data").is_some() || value.get("errors").is_some()));
    anyhow::ensure!(ok || response, "GitHub merge transport: {error}");
    Ok(out)
}

/// Queue/auto-merge protocols may ignore supplied commit messages. Receipt
/// markers require the direct mergePullRequest commitBody contract.
async fn require_direct_merge_protocol(github: &mut impl Github, repository: &str) -> Result<()> {
    let (owner,name) = repository.split_once('/').context("invalid merge repository")?;
    let query = "query AutoshipDirectMergePolicy($owner:String!,$repo:String!){repository(owner:$owner,name:$repo){mergeQueue(branch:\"main\"){id}}}";
    let raw = github.call(&["api","graphql","-f",&format!("query={query}"),"-f",&format!("owner={owner}"),"-f",&format!("repo={name}")])
        .await.context("merge-dependency:direct-merge-protocol: policy unavailable")?;
    let policy:serde_json::Value = serde_json::from_str(&raw).context("merge-dependency:direct-merge-protocol: invalid policy")?;
    anyhow::ensure!(policy.get("errors").is_none_or(|errors|errors.is_null() || errors.as_array().is_some_and(|errors|errors.is_empty()))
        && policy.pointer("/data/repository").is_some_and(|repo|repo.is_object() && repo.get("mergeQueue").is_some_and(serde_json::Value::is_null)),
        "merge-dependency:direct-merge-protocol: merge queue must be explicitly absent; no queued or automatic merge fallback");
    Ok(())
}

/// How main's protection keeps a merged head current with main.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Integration {
    /// GitHub atomically rejects an out-of-date head, admins included.
    Strict,
    /// #2800: required checks bind everyone (admins included), but the
    /// up-to-date rule is off. Autoship enforces it: the exact head must
    /// contain current main, read immediately before the mutation, and a
    /// behind head takes the update-branch path first. Main can still move
    /// in the moment between that read and GitHub's merge; strict
    /// protection is the only thing that closes that window.
    AppEnforced,
}

/// A head-only CAS cannot bind main. Prefer GitHub atomically rejecting
/// out-of-date branches, admins included, during the mutation. When that
/// rule is off but required checks still bind admins, autoship requires the
/// head to contain current main itself (`require_head_contains_main`).
/// Anything weaker refuses.
async fn require_strict_integration(github: &mut impl Github, repository: &str) -> Result<Integration> {
    let rules = github
        .call(&["api", &format!("repos/{repository}/rules/branches/main")])
        .await;
    if let Ok(raw) = rules {
        if let Ok(rows) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) {
            for rule in rows
                .iter()
                .filter(|rule| rule["type"] == "required_status_checks")
            {
                let strict = rule
                    .pointer("/parameters/strict_required_status_checks_policy")
                    .and_then(|v| v.as_bool())
                    == Some(true);
                let checks = rule
                    .pointer("/parameters/required_status_checks")
                    .and_then(|v| v.as_array())
                    .is_some_and(|v| !v.is_empty());
                if !strict || !checks {
                    continue;
                }
                let Some(id) = rule["ruleset_id"].as_u64() else {
                    continue;
                };
                let Ok(raw) = github
                    .call(&["api", &format!("repos/{repository}/rulesets/{id}")])
                    .await
                else {
                    continue;
                };
                let Ok(policy) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    continue;
                };
                if policy["enforcement"] == "active"
                    && policy["bypass_actors"]
                        .as_array()
                        .is_some_and(|v| v.is_empty())
                {
                    return Ok(Integration::Strict);
                }
            }
        }
    }
    if let Ok(raw) = github
        .call(&[
            "api",
            &format!("repos/{repository}/branches/main/protection"),
        ])
        .await
    {
        if let Ok(policy) = serde_json::from_str::<serde_json::Value>(&raw) {
            let strict = policy
                .pointer("/required_status_checks/strict")
                .and_then(|v| v.as_bool())
                == Some(true);
            let admins = policy
                .pointer("/enforce_admins/enabled")
                .and_then(|v| v.as_bool())
                == Some(true);
            let checks = [
                "/required_status_checks/contexts",
                "/required_status_checks/checks",
            ]
            .iter()
            .any(|path| {
                policy
                    .pointer(path)
                    .and_then(|v| v.as_array())
                    .is_some_and(|v| !v.is_empty())
            });
            if admins && checks {
                return Ok(if strict { Integration::Strict } else { Integration::AppEnforced });
            }
        }
    }
    anyhow::bail!("merge-dependency:strict-integration-protection: main requires strict up-to-date required checks without actor bypass")
}

/// #2800: without strict protection, refuse unless the exact head already
/// contains current main. GitHub's compare of `main...head` reports how many
/// main commits the head lacks; anything but zero (or an unreadable answer)
/// refuses, and the sweep merges main in before trying again.
async fn require_head_contains_main(github: &mut impl Github, repository: &str, head: &str) -> Result<()> {
    let raw = github
        .call(&["api", &format!("repos/{repository}/compare/main...{head}")])
        .await
        .context("merge-dependency:behind-main: main ancestry unavailable")?;
    anyhow::ensure!(
        super::finalize::compare_contains_base(&raw) == Some(true),
        "merge-dependency:behind-main: head {head} does not contain current main; update-branch first"
    );
    Ok(())
}

pub(super) fn accepted_merge_receipt(raw: &str, node: &str, pr: u64, head: &str, operation_id: &str) -> Result<MergeMutationReceipt> {
    let response: serde_json::Value = serde_json::from_str(raw)?;
    anyhow::ensure!(
        response.get("errors").is_none_or(
            |errors| errors.is_null() || errors.as_array().is_some_and(|v| v.is_empty())
        ),
        "GitHub merge mutation returned errors"
    );
    let mutation = &response["data"]["mergePullRequest"];
    let result = &mutation["pullRequest"];
    anyhow::ensure!(
        mutation["clientMutationId"].as_str() == Some(operation_id)
            && result["id"].as_str() == Some(node)
            && result["number"].as_u64() == Some(pr)
            && result["state"] == "MERGED"
            && result["headRefOid"].as_str() == Some(head),
        "GitHub merge response does not prove the requested mutation"
    );
    let commit = result["mergeCommit"]["oid"]
        .as_str()
        .context("merge response lacks commit")?;
    anyhow::ensure!(
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid merge commit identity"
    );
    let actor = result["mergedBy"]["login"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("merge response lacks actor")?;
    let merged_at = result["mergedAt"].as_str().context("merge response lacks remote completion time")?;
    chrono::DateTime::parse_from_rfc3339(merged_at).context("invalid remote merge time")?;
    Ok(MergeMutationReceipt {
        expected_head: head.into(),
        pr_number: pr,
        pr_node_id: node.into(),
        merge_commit: commit.into(),
        merged_by: actor.into(),
        client_mutation_id: operation_id.into(),
        commit_marker_operation: None,
        merged_at: merged_at.into(),
        merge_message: result["mergeCommit"]["message"].as_str().map(str::to_owned),
    })
}

/// A dispatched merge GitHub provably did not perform: the exact PR (node,
/// number, base repository) is still open with `merged == false`, and either
/// its head moved past the dispatched `expectedHeadOid` or the journaled
/// response is GitHub's refusal. A lost response at the same head stays
/// ambiguous and returns `None`.
pub(super) fn remote_open_unmerged_proof(
    record: &crate::autoship_workflow::MergeDispatchRecord,
    remote: &serde_json::Value,
    journal: Option<&str>,
) -> Option<crate::autoship_workflow::MergeReleaseProof> {
    use sha2::{Digest, Sha256};
    let observed = remote["head"]["sha"].as_str()?;
    let identity = record.state == "dispatched"
        && remote["state"].as_str() == Some("open")
        && remote["merged"].as_bool() == Some(false)
        && remote["number"].as_u64() == Some(record.pr)
        && remote["node_id"].as_str() == Some(record.node.as_str())
        && remote["base"]["repo"]["full_name"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(&record.repository))
        && matches!(observed.len(), 40 | 64) && observed.bytes().all(|b| b.is_ascii_hexdigit());
    if !identity { return None; }
    let refused = journal.filter(|raw| crate::autoship_workflow::merge_response_refused(raw));
    let moved = observed != record.operation.binding.head;
    if !moved && refused.is_none() { return None; }
    Some(crate::autoship_workflow::MergeReleaseProof::RemoteOpenUnmerged {
        node: record.node.clone(),
        pr: record.pr,
        observed_head: observed.into(),
        response_sha256: refused.map(|raw| format!("{:x}", Sha256::digest(raw.as_bytes()))),
    })
}

pub(super) fn marker_merge_receipt(
    record: &crate::autoship_workflow::MergeDispatchRecord,
    remote: &serde_json::Value,
    commit: &serde_json::Value,
) -> Result<MergeMutationReceipt> {
    let head = record.operation.binding.head.as_str();
    anyhow::ensure!(remote["merged"] == true && remote["number"].as_u64() == Some(record.pr)
        && remote["node_id"].as_str() == Some(record.node.as_str())
        && remote["head"]["sha"].as_str() == Some(head)
        && remote["base"]["repo"]["full_name"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(&record.repository)),
        "remote PR does not prove the dispatched identity");
    let sha = remote["merge_commit_sha"].as_str().context("remote merge commit missing")?;
    anyhow::ensure!(matches!(sha.len(),40|64) && sha.bytes().all(|c|c.is_ascii_hexdigit())
        && commit["sha"].as_str() == Some(sha),"immutable commit identity differs");
    let merged_at = remote["merged_at"].as_str().context("remote merge time missing")?;
    anyhow::ensure!(chrono::DateTime::parse_from_rfc3339(merged_at)?.timestamp_millis() >= 0,"invalid remote merge time");
    let receipt = MergeMutationReceipt {
        expected_head:head.into(),pr_number:record.pr,pr_node_id:record.node.clone(),merge_commit:sha.into(),
        merged_by:remote["merged_by"]["login"].as_str().filter(|s|!s.trim().is_empty()).context("remote merge actor missing")?.into(),
        merged_at:merged_at.into(),
        merge_message:Some(commit["message"].as_str().context("immutable commit message missing")?.into()),
        client_mutation_id:String::new(),commit_marker_operation:Some(record.operation.id.clone()),
    };
    anyhow::ensure!(serde_json::to_vec(&receipt)?.len() <= 16 * 1024,"immutable merge proof exceeds bound");
    Ok(receipt)
}

async fn recover_dispatched_merge(
    github: &mut impl Github,
    record: &crate::autoship_workflow::MergeDispatchRecord,
    store: &mut crate::autoship_workflow::WorkflowStore,
) -> Result<Option<MergeMutationReceipt>> {
    let repository = record.repository.as_str();
    let pr = record.pr;
    let operation = &record.operation;
    let operation_id = operation.id.as_str();
    let head = operation.binding.head.as_str();
    if let Some((raw, node)) = store.merge_response(operation, repository, pr)? {
        anyhow::ensure!(!crate::autoship_workflow::merge_request_not_executed(&raw),
            "merge request rejected before execution; release non-execution proof separately");
        if let Ok(receipt) = accepted_merge_receipt(&raw, &node, pr, head, operation_id) {
            let proof = serde_json::to_value(&receipt)?;
            if store.validate_merge_receipt_marker(operation_id,&proof).is_ok() {
                store.confirm_merge_dispatch(operation, &proof, chrono::Utc::now().timestamp_millis())?;
                return Ok(Some(receipt));
            }
        }
    }
    // A durable dispatch can never be replayed. Read the authoritative PR
    // and immutable merge commit; missing/contradictory proof stays pending.
    let raw = github.call(&["api", &format!("repos/{repository}/pulls/{pr}")]).await?;
    let remote: serde_json::Value = serde_json::from_str(&raw)?;
    let journal = store.merge_response(operation, repository, pr)?.map(|(raw, _)| raw);
    if let Some(proof) = remote_open_unmerged_proof(record, &remote, journal.as_deref()) {
        store.resolve_merge_without_debit(operation, "not-merged", "autoship", &proof,
            chrono::Utc::now().timestamp_millis())?;
        warn!(operation=%operation_id, pr, "merge dispatch provably not performed; allowance slot released");
        return Ok(None);
    }
    anyhow::ensure!(remote["merged"] == true
        && remote["number"].as_u64() == Some(pr)
        && remote["node_id"].as_str() == Some(record.node.as_str())
        && remote["head"]["sha"].as_str() == Some(head)
        && remote["base"]["repo"]["full_name"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(repository)),
        "merge-reconciliation-required: remote PR does not prove the dispatched identity");
    let sha = remote["merge_commit_sha"].as_str().context("remote merge commit missing")?;
    anyhow::ensure!(matches!(sha.len(),40|64) && sha.bytes().all(|c|c.is_ascii_hexdigit()), "invalid remote merge commit");
    let raw = github.call(&["api", &format!("repos/{repository}/git/commits/{sha}")]).await?;
    let commit: serde_json::Value = serde_json::from_str(&raw)?;
    let receipt = marker_merge_receipt(record,&remote,&commit)?;
    let proof = serde_json::to_value(&receipt)?;
    if store.validate_merge_receipt_marker(operation_id,&proof).is_ok() {
        store.confirm_merge_dispatch(operation, &proof, chrono::Utc::now().timestamp_millis())?;
        Ok(Some(receipt))
    } else {
        store.validate_external_merge(operation,&proof)?;
        store.resolve_merge_without_debit(operation,"manual","autoship",
            &crate::autoship_workflow::MergeReleaseProof::ExternalMarkedMerge { receipt:proof },
            chrono::Utc::now().timestamp_millis())?;
        Ok(None)
    }
}

async fn reconcile_merge_records(github: &mut impl Github, store: &mut crate::autoship_workflow::WorkflowStore, repository: &str) -> Result<usize> {
    reconcile_merge_records_selected(github, store, repository, None).await
}

async fn reconcile_merge_records_selected(github: &mut impl Github, store: &mut crate::autoship_workflow::WorkflowStore, repository: &str, selected: Option<&str>) -> Result<usize> {
    use sha2::{Digest, Sha256};
    let mut confirmed = 0;
    // The ledger, not the open-PR inventory, owns uncertain dispatch recovery.
    // Dispatch capacity bounds this set; accounting recovery spends no model calls.
    for record in store.pending_merge_dispatches(repository)?.into_iter().filter(|record| selected.is_none_or(|id| record.operation.workflow == id)) {
        let reconcile = async {
            if let Some((raw,_)) = store.merge_response(&record.operation,&record.repository,record.pr)? {
                if crate::autoship_workflow::merge_request_not_executed(&raw) {
                    store.resolve_merge_without_debit(&record.operation,"not-merged","autoship",
                        &crate::autoship_workflow::MergeReleaseProof::RequestNotExecuted {
                            response_sha256:format!("{:x}",Sha256::digest(raw.as_bytes()))
                        },chrono::Utc::now().timestamp_millis())?;
                    return Ok::<bool,anyhow::Error>(false);
                }
            }
            Ok(recover_dispatched_merge(github, &record, store).await?.is_some())
        };
        match tokio::time::timeout(std::time::Duration::from_secs(30), reconcile).await {
            Ok(Ok(true)) => confirmed += 1,
            Ok(Ok(false)) => (),
            Ok(Err(error)) => warn!(operation=%record.operation.id, "merge dispatch remains unresolved: {error:#}"),
            Err(_) => warn!(operation=%record.operation.id, "merge dispatch reconciliation timed out; capacity retained"),
        }
    }
    store.reconcile_confirmed_workflows_for(repository, selected, chrono::Utc::now().timestamp_millis())?;
    Ok(confirmed)
}

pub(super) async fn reconcile_merge_dispatches(root: &Path, dry_run: bool) -> Result<usize> {
    if dry_run || !workflow::path().exists() { return Ok(0); }
    let repository = workflow::canonical_repository(root).await?;
    let mut store = crate::autoship_workflow::WorkflowStore::open(&workflow::path())?;
    reconcile_merge_records(&mut MergeTransport {root,routing:None}, &mut store, &repository).await
}

/// Recover only this command's durable dispatches. No mutation or open-PR
/// inventory is needed, and unrelated workflows retain their prior state.
pub(super) async fn reconcile_command_merge(root: &Path, repository: &str, id: &str) -> Result<usize> {
    // The command already authenticated and checked this canonical repository.
    // Each proof read below remains bounded by the shared recovery deadline.
    let mut store = crate::autoship_workflow::WorkflowStore::open(&workflow::path())?;
    reconcile_merge_records_selected(&mut MergeTransport {root,routing:None}, &mut store, repository, Some(id)).await
}

async fn merge_mutation(
    github: &mut impl Github,
    repository: &str,
    pr: u64,
    head: &str,
    operation: &crate::autoship_workflow::Operation,
    lease: &crate::autoship_workflow::Lease,
    store: &mut crate::autoship_workflow::WorkflowStore,
    cap: u32,
) -> Result<Option<MergeMutationReceipt>> {
    let operation_id = operation.id.as_str();
    let dispatch = store.merge_dispatch(operation_id)?;
    if let Some(record) = &dispatch {
        anyhow::ensure!(record.repository.eq_ignore_ascii_case(repository) && record.pr == pr
            && record.operation.workflow == operation.workflow && record.operation.kind == operation.kind
            && record.operation.binding == operation.binding && operation.binding.head == head,
            "merge recovery differs from stored dispatch identity");
    }
    if let Some(receipt) = store.confirmed_merge_receipt(operation_id)? {
        return Ok(Some(serde_json::from_value(receipt)?));
    }
    if let Some((raw, node)) = store.merge_response(operation, repository, pr)? {
        if crate::autoship_workflow::merge_request_not_executed(&raw) {
            store.release_rejected_merge(lease,operation,chrono::Utc::now().timestamp_millis())?;
            anyhow::bail!("merge-request-rejected-before-execution: capacity released; original response retained");
        }
        if let Some(record) = dispatch.as_ref().filter(|record|record.state == "dispatched") {
            return recover_dispatched_merge(github,record,store).await;
        }
        let receipt = accepted_merge_receipt(&raw, &node, pr, head, operation_id)?;
        store.confirm_merge_dispatch(operation, &serde_json::to_value(&receipt)?, chrono::Utc::now().timestamp_millis())?;
        return Ok(Some(receipt));
    }
    if let Some(record) = dispatch.filter(|record| record.state == "dispatched") {
        return recover_dispatched_merge(github, &record, store).await;
    }
    let raw = github
        .call(&[
            "pr",
            "view",
            &pr.to_string(),
            "--json",
            "id,number,state,headRefOid,baseRefName",
        ])
        .await?;
    let before: serde_json::Value = serde_json::from_str(&raw)?;
    anyhow::ensure!(
        before["number"].as_u64() == Some(pr)
            && before["headRefOid"].as_str() == Some(head)
            && before["baseRefName"] == "main",
        "merge candidate identity changed"
    );
    // An already-merged observation never establishes who performed it.
    if before["state"] == "MERGED" {
        return Ok(None);
    }
    anyhow::ensure!(before["state"] == "OPEN", "merge candidate is not open");
    let node = before["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing PR node identity")?;
    require_direct_merge_protocol(github, repository).await?;
    let integration = require_strict_integration(github, repository).await?;
    // Only a new dispatch needs current routing. Existing dispatched effects
    // above remain observation/recovery, even after an owner changes labels.
    if let Err(error)=github.authorize_new_merge(repository,pr).await {
        if error.downcast_ref::<manual_routing::Hold>().is_some() {
            store.cancel_unused_merge(lease,operation,chrono::Utc::now().timestamp_millis())?;
        }
        return Err(error);
    }
    // #2800: the last remote read before dispatch, to keep main's window short.
    if integration == Integration::AppEnforced {
        require_head_contains_main(github, repository, head).await?;
    }
    // The following synchronous transactions recheck owner controls and lease
    // after the last remote routing read, before reserving or dispatching.
    store.reserve_merge(lease, operation, repository, pr, node, chrono::Utc::now().timestamp_millis(), cap)?;
    let marker = store.dispatch_marked_merge(lease, operation, chrono::Utc::now().timestamp_millis(), cap)?;
    let query="mutation AutoshipMerge($id:ID!,$head:GitObjectID!,$request:String!,$body:String!){mergePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head,mergeMethod:SQUASH,clientMutationId:$request,commitBody:$body}){clientMutationId pullRequest{id number state headRefOid mergedAt mergeCommit{oid message} mergedBy{login}}}}";
    let raw = github
        .call(&[
            "api",
            "graphql",
            "-f",
            &format!("query={query}"),
            "-f",
            &format!("id={node}"),
            "-f",
            &format!("head={head}"),
            "-f",
            &format!("request={operation_id}"),
            "-f",
            &format!("body={marker}"),
        ])
        .await?;
    store.record_merge_response(operation, &raw, chrono::Utc::now().timestamp_millis())?;
    if crate::autoship_workflow::merge_request_not_executed(&raw) {
        store.release_rejected_merge(lease,operation,chrono::Utc::now().timestamp_millis())?;
        anyhow::bail!("merge-request-rejected-before-execution: capacity released; original response retained");
    }
    let receipt = accepted_merge_receipt(&raw, node, pr, head, operation_id)?;
    store.confirm_merge_dispatch(operation, &serde_json::to_value(&receipt)?, chrono::Utc::now().timestamp_millis())?;
    Ok(Some(receipt))
}

#[derive(Clone,Copy)]
pub(super) struct MergeRouting {
    pub automatic:bool,
    pub source_issue:Option<u64>,
}

pub(super) async fn merge_exact(
    root: &Path,
    repository: &str,
    pr: u64,
    head: &str,
    operation: &crate::autoship_workflow::Operation,
    lease: &crate::autoship_workflow::Lease,
    routing:MergeRouting,
) -> Result<Option<MergeMutationReceipt>> {
    anyhow::ensure!(
        operation.kind == OperationKind::MergePr && operation.binding.head == head,
        "merge intent is not bound to reviewed head"
    );
    let mut store = crate::autoship_workflow::WorkflowStore::open(&workflow::path())?;
    merge_mutation(
        &mut MergeTransport {root,routing:Some(routing)},
        repository,
        pr,
        head,
        operation,
        lease,
        &mut store,
        AutoPrLoop::cap_from(std::env::var("AUGMENTAGENT_AUTOPR_DAILY_CAP").ok().as_deref()),
    )
    .await
}

pub(super) async fn merged_exact(root: &Path, number: u64, head: &str) -> bool {
    let Ok((ok, raw, _)) = run(
        &gh_bin(),
        &[
            "pr",
            "view",
            &number.to_string(),
            "--json",
            "state,headRefOid",
        ],
        root,
    )
    .await
    else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    ok && value["state"] == "MERGED" && value["headRefOid"] == head
}

#[cfg(test)]
mod tests {
    #[test]
    fn legacy_publication_requests_do_not_gain_explicit_routing() {
        let raw=serde_json::json!({"repository":"owner/repo","worktree":"/synthetic/worktree","issue":7,
            "branch":"fixture","head":"a".repeat(40),"contract":"original request","environment":"fixture","args":[]});
        let automatic:super::PendingPublication=serde_json::from_value(raw.clone()).unwrap();
        assert!(automatic.automatic,"upgrade gave an old request a routing bypass");
        let mut explicit=raw;explicit["automatic"]=false.into();
        let explicit:super::PendingPublication=serde_json::from_value(explicit).unwrap();
        assert!(!serde_json::from_str::<super::PendingPublication>(&serde_json::to_string(&explicit).unwrap()).unwrap().automatic);
    }

    #[tokio::test]
    async fn failed_first_push_read_does_not_starve_later_effect_or_fan_out() {
        use crate::autoship_workflow::{WorkflowStore,Binding,ResourceCharge};
        struct Reader {calls:Vec<String>}
        #[async_trait::async_trait]
        impl super::PushReader for Reader {
            async fn read(&mut self,_:&str,reference:&str)->anyhow::Result<Option<String>> {
                self.calls.push(reference.into());
                if reference=="refs/heads/first" {anyhow::bail!("HTTP 503 fixture");}
                Ok(Some("a".repeat(40)))
            }
        }
        let root=tempfile::tempdir().unwrap();let mut store=WorkflowStore::open(&root.path().join("workflow.db")).unwrap();
        let binding=Binding {head:"a".repeat(40),contract:"contract".into(),evidence_hash:"evidence".into()};
        let mut snapshots=Vec::new();
        for (issue,branch) in [(1,"first"),(2,"second")] {
            let id=format!("owner/repo#{issue}");store.register(&id,branch,binding.clone(),1).unwrap();
            let lease=store.claim(&id,"original",2,100).unwrap().unwrap();
            store.charge(&lease,"original-work",ResourceCharge {model_calls:4,tokens:123,wall_ms:700},3).unwrap();
            store.begin_bound_push(&lease,&binding,"https://github.com/owner/repo.git",&format!("refs/heads/{branch}"),issue+4).unwrap();
            store.release(&lease,10).unwrap();snapshots.push((id.clone(),store.snapshot(&id).unwrap()));
        }
        let mut reader=Reader {calls:Vec::new()};
        super::observe_pushes_with(root.path(),"owner/repo",&mut store,&mut reader).await.unwrap();
        assert_eq!(reader.calls,vec!["refs/heads/first"],"outage must stop this batch");
        super::observe_pushes_with(root.path(),"owner/repo",&mut store,&mut reader).await.unwrap();
        assert!(store.pending_operations("owner/repo#2").unwrap().is_empty(),"failed first read permanently starved the later observable effect");
        assert_eq!(store.pending_operations("owner/repo#1").unwrap().len(),1,"failed read fabricated a receipt");
        for (id,before) in snapshots {assert_eq!(store.snapshot(&id).unwrap(),before,"observation claimed work or changed original charges");}
    }

    #[test]
    fn push_observation_distinguishes_absent_refs_from_service_failures() {
        let head="a".repeat(40);
        for separator in ["\n","\r\n"] {
            let raw=format!("HTTP/2.0 200 OK{separator}Content-Type: application/json{separator}{separator}{head}\n");
            assert_eq!(super::observed_push_head(true,&raw).unwrap(),Some(head.clone()));
        }
        assert_eq!(super::observed_push_head(false,"HTTP/2.0 404 Not Found\nContent-Type: application/json\n\n{}").unwrap(),None);
        for (ok,raw) in [
            (false,format!("HTTP/2.0 200 OK\n\n{head}")),
            (false,"HTTP/2.0 429 Too Many Requests\n\n{}".into()),
            (false,"HTTP/2.0 503 Unavailable\n\n{}".into()),
            (false,"transport failed".into()),
            (true,format!("HTTP/2.0 200 OK\nHTTP/2.0 404 Not Found\n\n{head}")),
            (true,format!("UNKNOWN 200 OK\n\n{head}")),
            (true,"HTTP/2.0 200 OK\n\nnot-a-head".into()),
        ] {assert!(super::observed_push_head(ok,&raw).is_err());}
    }

    #[test]
    fn push_destination_binds_the_protected_network_repository_without_using_fetch_identity() {
        for url in ["https://github.com/owner/repo.git","git@github.com:owner/repo.git","ssh://git@github.com/owner/repo.git"] {
            assert_eq!(super::verified_push_destination("OWNER/REPO",&[url.into()]),Some(url));
        }
        for url in ["https://github.com/owner/other.git","https://example.org/owner/repo.git","https://token@github.com/owner/repo.git","http://github.com/owner/repo.git","/tmp/repo.git","file:///tmp/repo.git","owner/repo","https://github.com/owner/repo.git?x"] { // pii-ok: synthetic rejected credential URL; no real credential.
            assert!(super::verified_push_destination("owner/repo",&[url.into()]).is_none(),"unsupported/unbound destination accepted");
        }
        assert!(super::verified_push_destination("owner/repo",&[]).is_none());
        assert!(super::verified_push_destination("owner/repo",&["https://github.com/owner/repo.git".into(),"https://github.com/owner/other.git".into()]).is_none());
    }

    use super::*;
    use std::collections::VecDeque;

    // Scripted GitHub boundary, real production admission and durable store.
    async fn merge_test(github: &mut impl Github, repo: &str, pr: u64, head: &str, id: &str) -> Result<Option<MergeMutationReceipt>> {
        use crate::autoship_workflow::{WorkflowStore, Binding, OperationKind};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("workflow.db");
        let mut store = WorkflowStore::open(&path)?;
        let workflow = format!("{repo}#{pr}");
        let binding = Binding { head: head.into(), contract: "contract".into(), evidence_hash: "evidence".into() };
        let now = chrono::Utc::now().timestamp_millis();
        store.register(&workflow, "fixture", binding.clone(), now)?;
        let lease = store.claim(&workflow, "fixture", now, 60_000)?.unwrap();
        store.attach_pr(&lease, pr, now)?;
        let mut operation = store.begin_operation(&lease, OperationKind::MergePr, &binding, now)?;
        // Stable fixture identity permits malformed echo tests below.
        rusqlite::Connection::open(&path)?.execute("UPDATE operation SET id=?1 WHERE id=?2", rusqlite::params![id,operation.id])?;
        operation.id = id.into();
        merge_mutation(github, repo, pr, head, &operation, &lease, &mut store, 5).await
    }

    struct MergeFake {
        replies: VecDeque<Result<String>>,
        calls: Vec<Vec<String>>,
    }
    #[async_trait::async_trait]
    impl Github for MergeFake {
        async fn authorize_new_merge(&mut self,_repository:&str,_pr:u64)->Result<()> {
            anyhow::ensure!(self.calls.iter().any(|call|call.get(1).is_some_and(|arg|
                arg.ends_with("/rules/branches/main") || arg.ends_with("/branches/main/protection"))),
                "read-only recovery must not request new merge authorization");
            Ok(())
        }
        async fn call(&mut self, args: &[&str]) -> Result<String> {
            self.calls
                .push(args.iter().map(|s| s.to_string()).collect());
            let raw = self.replies.pop_front().expect("unexpected merge request")?;
            if args.starts_with(&["api", "graphql"]) {
                let mut value: serde_json::Value = serde_json::from_str(&raw)?;
                let message = &mut value["data"]["mergePullRequest"]["pullRequest"]["mergeCommit"]["message"];
                if message.as_str() == Some("@echo-request-body") {
                    *message = args.iter().find_map(|arg| arg.strip_prefix("body=")).unwrap().into();
                    return Ok(value.to_string());
                }
            }
            Ok(raw)
        }
    }
    fn merge_before(state: &str) -> String {
        serde_json::json!({"id":"PR_fixture","number":12,"state":state,"headRefOid":"head","baseRefName":"main"}).to_string()
    }
    fn strict_rules() -> String {
        serde_json::json!([{"type":"required_status_checks","ruleset_id":1,"parameters":{"strict_required_status_checks_policy":true,"required_status_checks":[{"context":"tests"}]}}]).to_string()
    }
    fn mutation_response() -> serde_json::Value {
        serde_json::json!({"data":{"mergePullRequest":{"clientMutationId":"op-1","pullRequest":{"id":"PR_fixture","number":12,"state":"MERGED","headRefOid":"head","mergedAt":"2026-10-31T00:00:00Z","mergeCommit":{"oid":"a".repeat(40),"message":"@echo-request-body"},"mergedBy":{"login":"controller"}}}}})
    }
    fn mutation_fake(response: Result<String>) -> MergeFake {
        MergeFake {
            replies: VecDeque::from([
                Ok(merge_before("OPEN")),
                Ok(r#"{"data":{"repository":{"mergeQueue":null}}}"#.into()),
                Ok(strict_rules()),
                Ok(r#"{"enforcement":"active","bypass_actors":[]}"#.into()),
                response,
            ]),
            calls: vec![],
        }
    }
    #[test]
    fn failed_graphql_cli_preserves_original_response_for_reconciliation() {
        let raw=r#"{"errors":[{"message":"Unknown field","locations":[{"line":1,"column":1}]}]}"#;
        assert_eq!(merge_transport_output(false,raw.into(),"GraphQL error",true).unwrap(),raw);
        assert!(merge_transport_output(false,"".into(),"timeout",true).is_err());
        assert!(merge_transport_output(false,"bad JSON".into(),"failure",true).is_err());
        assert!(merge_transport_output(false,raw.into(),"non-GraphQL failure",false).is_err());
    }

    #[tokio::test]
    async fn direct_merge_protocol_requires_explicit_queue_absence() {
        for (response,allowed) in [
            (Ok(r#"{"data":{"repository":{"mergeQueue":null}}}"#.into()),true),
            (Ok(r#"{"data":{"repository":{"mergeQueue":{"id":"queue"}}}}"#.into()),false),
            (Ok(r#"{"data":{"repository":{}}}"#.into()),false),
            (Ok(r#"{"data":{"repository":{"mergeQueue":null}},"errors":[{"message":"partial response"}]}"#.into()),false),
            (Err(anyhow::anyhow!("unavailable")),false),
        ] {
            let mut github = MergeFake { replies:VecDeque::from([response]),calls:vec![] };
            assert_eq!(require_direct_merge_protocol(&mut github,"owner/repo").await.is_ok(),allowed);
            assert_eq!(github.calls.len(),1);
            assert!(github.calls[0].iter().any(|arg|arg.contains("query AutoshipDirectMergePolicy")));
            assert!(github.calls[0].iter().all(|arg|!arg.contains("mutation")));
        }
        let mut github = mutation_fake(Ok(mutation_response().to_string()));
        github.replies[1] = Ok(r#"{"data":{"repository":{"mergeQueue":{"id":"queue"}}}}"#.into());
        let error = merge_test(&mut github,"owner/repo",12,"head","op-1").await.unwrap_err();
        assert!(error.to_string().starts_with("merge-dependency:direct-merge-protocol"));
        assert_eq!(github.calls.len(),2,"stop after candidate identity and read-only queue policy");
    }

    #[tokio::test]
    async fn periodic_recovery_releases_proven_request_rejection_after_worker_exit() {
        use crate::autoship_workflow::{WorkflowStore, Binding};
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let mut store = WorkflowStore::open(&dir.path().join("workflow.db")).unwrap();
        let binding = Binding { head:"head".into(),contract:"contract".into(),evidence_hash:"proof".into() };
        store.register("owner/repo#12","fixture",binding.clone(),now).unwrap();
        let lease = store.claim("owner/repo#12","fixture",now,60_000).unwrap().unwrap();
        store.attach_pr(&lease,12,now).unwrap();
        let op = store.begin_operation(&lease,OperationKind::MergePr,&binding,now).unwrap();
        store.reserve_merge(&lease,&op,"owner/repo",12,"PR_fixture",now,5).unwrap();
        store.dispatch_marked_merge(&lease,&op,now,5).unwrap();
        store.record_merge_response(&op,r#"{"errors":[{"message":"Unknown field","locations":[{"line":1,"column":1}]}]}"#,now).unwrap();
        let mut github = MergeFake { replies:VecDeque::new(),calls:vec![] };
        assert_eq!(reconcile_merge_records(&mut github,&mut store,"owner/repo").await.unwrap(),0);
        assert_eq!(store.merge_allowance(now,5).unwrap().pending,1,"active worker retains its lease");
        store.release(&lease,now).unwrap();
        assert_eq!(reconcile_merge_records(&mut github,&mut store,"owner/repo").await.unwrap(),0);
        assert_eq!(store.merge_allowance(now,5).unwrap().pending,0);
        assert_eq!(store.merge_allowance(now,5).unwrap().confirmed,0);
        assert!(github.calls.is_empty());
    }

    // Regression (#2570): GitHub refused the merge with an execution error
    // ("4 of 4 required status checks are expected"), then the PR head moved
    // and it stayed open. The pending dispatch held a slot forever.
    #[tokio::test]
    async fn refused_merge_on_open_unmerged_pr_releases_its_pending_slot() {
        use crate::autoship_workflow::{WorkflowStore, Binding};
        let refused = r#"{"data":{"mergePullRequest":null},"errors":[{"type":"UNPROCESSABLE","path":["mergePullRequest"],"locations":[{"line":1,"column":83}],"message":"4 of 4 required status checks are expected."}]}"#;
        let dispatched = "4".repeat(40);
        let moved = "d".repeat(40);
        // (journal, remote state, remote merged, remote head, released?)
        for (name, journal, state, merged, remote_head, released) in [
            ("refused+moved", Some(refused), "open", false, moved.as_str(), true),
            ("refused+same-head", Some(refused), "open", false, dispatched.as_str(), true),
            ("lost-response+moved", None, "open", false, moved.as_str(), true),
            ("lost-response+same-head", None, "open", false, dispatched.as_str(), false),
            ("refused+merged", Some(refused), "closed", true, moved.as_str(), false),
            ("refused+closed-unmerged-unknown", Some(refused), "closed", false, dispatched.as_str(), false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let now = chrono::Utc::now().timestamp_millis();
            let mut store = WorkflowStore::open(&dir.path().join("workflow.db")).unwrap();
            let binding = Binding { head:dispatched.clone(),contract:"contract".into(),evidence_hash:"proof".into() };
            store.register("owner/repo#12","fixture",binding.clone(),now).unwrap();
            let lease = store.claim("owner/repo#12","fixture",now,60_000).unwrap().unwrap();
            store.attach_pr(&lease,12,now).unwrap();
            let op = store.begin_operation(&lease,OperationKind::MergePr,&binding,now).unwrap();
            store.reserve_merge(&lease,&op,"owner/repo",12,"PR_fixture",now,1).unwrap();
            store.dispatch_marked_merge(&lease,&op,now,1).unwrap();
            if let Some(raw) = journal { store.record_merge_response(&op,raw,now).unwrap(); }
            store.release(&lease,now).unwrap();
            let before = store.merge_allowance(now,1).unwrap();
            assert_eq!((before.pending,before.available),(1,0),"{name}: stuck state holds the only slot");
            let remote = serde_json::json!({"node_id":"PR_fixture","number":12,"state":state,"merged":merged,
                "head":{"sha":remote_head},"base":{"repo":{"full_name":"Owner/Repo"}},
                "merge_commit_sha":if merged {serde_json::Value::from("a".repeat(40))} else {serde_json::Value::Null},
                "merged_by":null,"merged_at":null});
            let mut github = MergeFake { replies:VecDeque::from([Ok(remote.to_string())]),calls:vec![] };
            assert_eq!(reconcile_merge_records(&mut github,&mut store,"owner/repo").await.unwrap(),0,"{name}: never a confirmed merge");
            let after = store.merge_allowance(now,1).unwrap();
            assert_eq!(after.confirmed,0,"{name}: refusal is never debited");
            if released {
                assert_eq!((after.pending,after.available),(0,1),"{name}: provable non-merge releases the slot");
                let record = store.merge_dispatch(&op.id).unwrap().unwrap();
                assert_eq!(record.state,"released");
                let decision: serde_json::Value = serde_json::from_str(record.resolution.as_deref().unwrap()).unwrap();
                assert_eq!(decision["classification"],"not-merged");
                assert_eq!(decision["proof"]["kind"],"remote_open_unmerged");
                // Idempotent: nothing pending, so no further reads or writes.
                let mut idle = MergeFake { replies:VecDeque::new(),calls:vec![] };
                assert_eq!(reconcile_merge_records(&mut idle,&mut store,"owner/repo").await.unwrap(),0);
                assert!(idle.calls.is_empty());
            } else {
                assert_eq!((after.pending,after.available),(1,0),"{name}: ambiguous dispatch keeps its slot");
            }
            assert!(github.calls.iter().all(|call| call.first().is_some_and(|v| v=="api") && call.get(1).is_some_and(|v|v.starts_with("repos/owner/repo/"))),
                "{name}: recovery stays read-only");
        }
    }

    #[test]
    fn open_unmerged_release_proof_cannot_be_forged_for_an_ambiguous_dispatch() {
        use crate::autoship_workflow::{WorkflowStore, Binding, MergeReleaseProof};
        let dispatched = "4".repeat(40);
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let mut store = WorkflowStore::open(&dir.path().join("workflow.db")).unwrap();
        let binding = Binding { head:dispatched.clone(),contract:"contract".into(),evidence_hash:"proof".into() };
        store.register("owner/repo#12","fixture",binding.clone(),now).unwrap();
        let lease = store.claim("owner/repo#12","fixture",now,60_000).unwrap().unwrap();
        store.attach_pr(&lease,12,now).unwrap();
        let op = store.begin_operation(&lease,OperationKind::MergePr,&binding,now).unwrap();
        store.reserve_merge(&lease,&op,"owner/repo",12,"PR_fixture",now,1).unwrap();
        store.dispatch_marked_merge(&lease,&op,now,1).unwrap();
        let accepted = mutation_response().to_string();
        store.record_merge_response(&op,&accepted,now).unwrap();
        store.release(&lease,now).unwrap();
        let digest = |raw:&str| { use sha2::{Digest,Sha256}; format!("{:x}",Sha256::digest(raw.as_bytes())) };
        for (classification, proof) in [
            // Same head with no refusal: a lost response may have merged.
            ("not-merged", MergeReleaseProof::RemoteOpenUnmerged { node:"PR_fixture".into(),pr:12,observed_head:dispatched.clone(),response_sha256:None }),
            // A journaled accepted (MERGED) response is not a refusal.
            ("not-merged", MergeReleaseProof::RemoteOpenUnmerged { node:"PR_fixture".into(),pr:12,observed_head:dispatched.clone(),response_sha256:Some(digest(&accepted)) }),
            ("not-merged", MergeReleaseProof::RemoteOpenUnmerged { node:"PR_fixture".into(),pr:12,observed_head:"d".repeat(40),response_sha256:None }),
            ("not-merged", MergeReleaseProof::RemoteOpenUnmerged { node:"OTHER".into(),pr:12,observed_head:"d".repeat(40),response_sha256:None }),
            ("manual", MergeReleaseProof::RemoteOpenUnmerged { node:"PR_fixture".into(),pr:12,observed_head:"d".repeat(40),response_sha256:None }),
        ] {
            assert!(store.resolve_merge_without_debit(&op,classification,"autoship",&proof,now).is_err(),"{proof:?}");
            assert_eq!(store.merge_allowance(now,1).unwrap().pending,1);
        }
    }

    #[tokio::test]
    async fn lost_merge_response_recovers_only_from_bound_immutable_marker() {
        use crate::autoship_workflow::{WorkflowStore, Binding};
        for scenario in ["valid", "wrong-marker", "wrong-head", "wrong-node", "wrong-commit", "manual", "manual-periodic", "manual-journal", "legacy"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("workflow.db");
            let now = chrono::Utc::now().timestamp_millis();
            let mut store = WorkflowStore::open(&path).unwrap();
            let binding = Binding { head:"head".into(), contract:"contract".into(), evidence_hash:"proof".into() };
            store.register("owner/repo#12", "fixture", binding.clone(), now).unwrap();
            let lease = store.claim("owner/repo#12", "fixture", now, 60_000).unwrap().unwrap();
            store.attach_pr(&lease, 12, now).unwrap();
            let op = store.begin_operation(&lease, OperationKind::MergePr, &binding, now).unwrap();
            store.reserve_merge(&lease, &op, "owner/repo", 12, "PR_fixture", now, 5).unwrap();
            let marker = if scenario == "legacy" { store.dispatch_merge(&lease,&op,now,5).unwrap(); "legacy-no-proof".into() }
                else { store.dispatch_marked_merge(&lease, &op, now, 5).unwrap() };
            if scenario.starts_with("manual") {
                if scenario == "manual-journal" {
                    let mut response = mutation_response();
                    response["data"]["mergePullRequest"]["clientMutationId"] = op.id.clone().into();
                    response["data"]["mergePullRequest"]["pullRequest"]["mergeCommit"]["message"] = "manual merge".into();
                    response["data"]["mergePullRequest"]["pullRequest"]["mergeCommit"]["oid"] = "a".repeat(40).into();
                    store.record_merge_response(&op,&response.to_string(),now).unwrap();
                }
                store.release(&lease,now).unwrap();
            }
            drop(store);
            let mut store = WorkflowStore::open(&path).unwrap();
            let mut remote = serde_json::json!({"node_id":"PR_fixture","number":12,"merged":true,"head":{"sha":"head"},
                "base":{"repo":{"full_name":"Owner/Repo"}},"merge_commit_sha":"a".repeat(40),"merged_by":{"login":"controller"},
                "merged_at":chrono::DateTime::from_timestamp_millis(now).unwrap().to_rfc3339()});
            let mut commit = serde_json::json!({"sha":"a".repeat(40),"message":marker});
            match scenario {
                "wrong-marker" | "manual" | "manual-periodic" | "manual-journal" => commit["message"] = "manually merged with same account and head".into(),
                "wrong-head" => remote["head"]["sha"] = "other".into(),
                "wrong-node" => remote["node_id"] = "OTHER".into(),
                "wrong-commit" => commit["sha"] = "b".repeat(40).into(),
                _ => (),
            }
            let mut github = MergeFake { replies:VecDeque::from([Ok(remote.to_string()),Ok(commit.to_string())]), calls:vec![] };
            if scenario == "valid" {
                let mut checkpoint = store.snapshot(&op.workflow).unwrap().unwrap().checkpoint;
                checkpoint.stage = crate::autoship_workflow::Stage::Merged;
                store.checkpoint(&lease, &checkpoint, now).unwrap();
                assert_eq!(reconcile_merge_records(&mut github,&mut store,"other/repo").await.unwrap(),0);
                assert!(github.calls.is_empty());
                assert_eq!(reconcile_merge_records(&mut github,&mut store,"owner/repo").await.unwrap(),1,
                    "a terminal workflow must still recover its pending ledger dispatch without open-PR inventory");
                assert_eq!(reconcile_merge_records(&mut github,&mut store,"owner/repo").await.unwrap(),0);
            }
            let result = if scenario == "manual-periodic" {
                assert_eq!(reconcile_merge_records(&mut github,&mut store,"owner/repo").await.unwrap(),0);
                Ok(None)
            } else { merge_mutation(&mut github,"owner/repo",12,"head",&op,&lease,&mut store,5).await };
            if scenario == "valid" {
                let receipt = result.unwrap().unwrap();
                let value = serde_json::to_value(&receipt).unwrap();
                assert!(value.get("client_mutation_id").is_none(), "recovery must not invent a server mutation echo");
                assert_eq!(value["commit_marker_operation"], op.id);
                store.record_merge_mutation(&lease,&op.id,&value,now).unwrap();
                let again = merge_mutation(&mut github,"owner/repo",12,"head",&op,&lease,&mut store,5).await.unwrap().unwrap();
                assert_eq!(again, receipt);
                assert_eq!(github.calls.len(),2);
                assert_eq!(store.merge_allowance(now,5).unwrap().confirmed,1);
            } else if scenario.starts_with("manual") && scenario != "manual-journal" {
                assert!(result.unwrap().is_none(), "external merge does not mint autonomous receipt");
                assert_eq!(store.merge_allowance(now,5).unwrap().pending,0);
                assert_eq!(store.merge_allowance(now,5).unwrap().confirmed,0);
            } else {
                assert!(result.is_err(), "{scenario} must stay unresolved");
                assert_eq!(store.merge_allowance(now,5).unwrap().pending,1);
                assert_eq!(store.merge_allowance(now,5).unwrap().confirmed,0);
            }
            assert!(github.calls.iter().all(|call| call.first().is_some_and(|v| v=="api") && call.get(1).is_some_and(|v|v.starts_with("repos/owner/repo/"))), "recovery uses read-only explicit-repository requests");
        }
    }

    #[tokio::test]
    async fn journaled_merge_response_recovers_without_network_replay() {
        use crate::autoship_workflow::{WorkflowStore, Binding};
        for outcome in ["accepted", "incomplete", "request_error", "wrong_marker"] {
            let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("workflow.db");
            let now = chrono::Utc::now().timestamp_millis();
            let mut store = WorkflowStore::open(&path).unwrap();
            let binding = Binding { head:"head".into(), contract:"contract".into(), evidence_hash:"proof".into() };
            store.register("owner/repo#12", "fixture", binding.clone(), now).unwrap();
            let lease = store.claim("owner/repo#12", "fixture", now, 60_000).unwrap().unwrap();
            store.attach_pr(&lease, 12, now).unwrap();
            let op = store.begin_operation(&lease, OperationKind::MergePr, &binding, now).unwrap();
            store.reserve_merge(&lease, &op, "owner/repo", 12, "PR_fixture", now, 5).unwrap();
            let marker = store.dispatch_marked_merge(&lease, &op, now, 5).unwrap();
            let mut response = mutation_response();
            response["data"]["mergePullRequest"]["clientMutationId"] = op.id.clone().into();
            response["data"]["mergePullRequest"]["pullRequest"]["mergeCommit"]["message"] = marker.into();
            if outcome == "wrong_marker" { response["data"]["mergePullRequest"]["pullRequest"]["mergeCommit"]["message"] = "manual merge".into(); }
            if outcome == "incomplete" { response["data"]["mergePullRequest"]["pullRequest"]["mergedAt"] = serde_json::Value::Null; }
            if outcome == "request_error" { response = serde_json::json!({"errors":[{"message":"Unknown field","locations":[{"line":1,"column":1}]}]}); }
            let raw = response.to_string();
            store.record_merge_response(&op, &raw, now).unwrap();
            drop(store);
            let mut store = WorkflowStore::open(&path).unwrap();
            let mut github = MergeFake { replies:VecDeque::from([Ok(merge_before("MERGED"))]), calls:vec![] };
            let recovered = merge_mutation(&mut github, "owner/repo", 12, "head", &op, &lease, &mut store, 5).await;
            if outcome == "accepted" { assert!(recovered.unwrap().is_some(), "accepted journal response must recover attribution"); }
            else { assert!(recovered.is_err(), "incomplete journal response remains unresolved"); }
            if matches!(outcome,"accepted"|"request_error") {
                assert!(github.calls.is_empty(),"conclusive journal needs no remote lookup");
            } else {
                assert_eq!(github.calls,vec![vec!["api".to_owned(),"repos/owner/repo/pulls/12".to_owned()]],
                    "inconclusive attribution may read immutable identity but never repeat mutation");
            }
            assert_eq!(store.merge_allowance(now, 5).unwrap().pending, u32::from(matches!(outcome,"incomplete"|"wrong_marker")));
            if outcome == "request_error" { store.attach_pr(&lease,12,now).unwrap(); }
        }
    }

    #[tokio::test]
    async fn successful_merge_records_only_matching_accepted_mutation() {
        let mut github = mutation_fake(Ok(mutation_response().to_string()));
        let receipt = merge_test(&mut github, "owner/repo", 12, "head", "op-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.client_mutation_id, "op-1");
        assert_eq!(receipt.merged_by, "controller");
        let mutation = github.calls.last().unwrap();
        assert!(mutation.iter().any(|s| s.contains("expectedHeadOid:$head")));
        assert!(mutation.iter().any(|s| s == "head=head"));
        assert!(mutation.iter().any(|s| s == "request=op-1"));
        assert!(mutation.iter().any(|s| s.contains("commitBody:$body")));
        let marker = mutation.iter().find_map(|s| s.strip_prefix("body=")).unwrap();
        assert_eq!(receipt.merge_message.as_deref(), Some(marker));
        assert!(marker.starts_with("Autoship-Receipt: v1:op-1:"));
        assert_eq!(serde_json::from_value::<MergeMutationReceipt>(serde_json::to_value(&receipt).unwrap()).unwrap(), receipt);
        for message in [serde_json::Value::Null, serde_json::json!("manual merge"), serde_json::json!("Autoship-Receipt: v1:op-1:public-operation-id-is-not-proof")] {
            let mut wrong = mutation_response();
            wrong["data"]["mergePullRequest"]["pullRequest"]["mergeCommit"]["message"] = message;
            assert!(merge_test(&mut mutation_fake(Ok(wrong.to_string())), "owner/repo", 12, "head", "op-1").await.is_err());
        }
        for field in [
            "clientMutationId",
            "headRefOid",
            "id",
            "number",
            "state",
            "mergeCommit",
            "mergedBy",
            "mergedAt",
        ] {
            let mut wrong = mutation_response();
            if field == "clientMutationId" {
                wrong["data"]["mergePullRequest"][field] = serde_json::Value::Null;
            } else {
                wrong["data"]["mergePullRequest"]["pullRequest"][field] = serde_json::Value::Null;
            }
            assert!(
                merge_test(
                    &mut mutation_fake(Ok(wrong.to_string())),
                    "owner/repo",
                    12,
                    "head",
                    "op-1"
                )
                .await
                .is_err(),
                "accepted malformed {field}"
            );
        }
    }
    #[tokio::test]
    async fn manual_or_lost_response_never_mints_autonomous_receipt() {
        let mut already = MergeFake {
            replies: VecDeque::from([Ok(merge_before("MERGED"))]),
            calls: vec![],
        };
        assert!(
            merge_test(&mut already, "owner/repo", 12, "head", "op-1")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(already.calls.len(), 1);
        assert!(merge_test(
            &mut mutation_fake(Err(anyhow::anyhow!("lost response"))),
            "owner/repo",
            12,
            "head",
            "op-1"
        )
        .await
        .is_err());
    }
    #[tokio::test]
    async fn absent_or_bypassable_strict_protection_prevents_merge_test() {
        for ruleset in [
            r#"{"enforcement":"active","bypass_actors":[{"actor_type":"RepositoryRole"}]}"#,
            r#"{"enforcement":"evaluate","bypass_actors":[]}"#,
        ] {
            let mut github = MergeFake {
                replies: VecDeque::from([
                    Ok(merge_before("OPEN")),
                    Ok(r#"{"data":{"repository":{"mergeQueue":null}}}"#.into()),
                    Ok(strict_rules()),
                    Ok(ruleset.into()),
                    Err(anyhow::anyhow!("no legacy protection")),
                ]),
                calls: vec![],
            };
            let error = merge_test(&mut github, "owner/repo", 12, "head", "op-1")
                .await
                .unwrap_err();
            assert!(error
                .to_string()
                .starts_with("merge-dependency:strict-integration-protection"));
            assert!(!github
                .calls
                .iter()
                .any(|call| call.iter().any(|arg|arg.contains("mutation AutoshipMerge"))));
        }
    }

    /// #2800: Jarvis main at 2026-11-28 ~10Z: classic protection with
    /// enforce_admins and four required checks, but `strict: false`, and a
    /// ruleset holding only non_fast_forward/deletion. Every green, CLEAN
    /// draft (#2701, #2741) was refused 61 times, and nothing merged.
    fn non_strict_admin_protection(admins: bool) -> String {
        serde_json::json!({"required_status_checks":{"strict":false,
            "contexts":["privacy","node-release","targeted","gitleaks"]},
            "enforce_admins":{"enabled":admins}}).to_string()
    }
    fn non_strict_fake(admins: bool, compare: Result<String>) -> MergeFake {
        MergeFake {
            replies: VecDeque::from([
                Ok(merge_before("OPEN")),
                Ok(r#"{"data":{"repository":{"mergeQueue":null}}}"#.into()),
                Ok(r#"[{"type":"non_fast_forward","ruleset_id":25861241},{"type":"deletion","ruleset_id":25861241}]"#.into()),
                Ok(non_strict_admin_protection(admins)),
                compare,
                Ok(mutation_response().to_string()),
            ]),
            calls: vec![],
        }
    }
    fn mutated(github: &MergeFake) -> bool {
        github.calls.iter().any(|call| call.iter().any(|arg| arg.contains("mutation AutoshipMerge")))
    }

    #[tokio::test]
    async fn non_strict_protection_merges_a_green_head_that_contains_main() {
        let current = r#"{"status":"ahead","ahead_by":3,"behind_by":0}"#;
        let mut github = non_strict_fake(true, Ok(current.into()));
        let receipt = merge_test(&mut github, "owner/repo", 12, "head", "op-1").await
            .expect("required checks bind admins and the head contains main: merge")
            .expect("receipt");
        assert_eq!(receipt.client_mutation_id, "op-1");
        let compare = github.calls.iter().position(|call| call[1] == "repos/owner/repo/compare/main...head")
            .expect("the head's main ancestry is read");
        let mutation = github.calls.iter().position(|call| call.iter().any(|arg| arg.contains("mutation AutoshipMerge"))).unwrap();
        assert_eq!(compare + 1, mutation, "ancestry is the last read before the mutation");
    }

    #[tokio::test]
    async fn non_strict_protection_never_merges_a_head_behind_main() {
        for compare in [
            Ok(r#"{"status":"diverged","ahead_by":3,"behind_by":2}"#.to_string()),
            Ok(r#"{"status":"behind","ahead_by":0,"behind_by":1}"#.to_string()),
            Ok(r#"{"message":"Not Found"}"#.to_string()),
            Err(anyhow::anyhow!("HTTP 502")),
        ] {
            let mut github = non_strict_fake(true, compare);
            let error = merge_test(&mut github, "owner/repo", 12, "head", "op-1").await.unwrap_err();
            assert!(format!("{error:#}").starts_with("merge-dependency:behind-main"), "{error:#}");
            assert!(!mutated(&github), "a head lacking main (or unknown ancestry) was merged");
        }
    }

    #[tokio::test]
    async fn non_strict_protection_without_admin_enforcement_still_refuses() {
        let mut github = non_strict_fake(false, Ok(r#"{"status":"ahead","behind_by":0}"#.into()));
        let error = merge_test(&mut github, "owner/repo", 12, "head", "op-1").await.unwrap_err();
        assert!(error.to_string().starts_with("merge-dependency:strict-integration-protection"));
        assert!(!mutated(&github));
    }

    struct Fake {
        replies: VecDeque<Result<String>>,
        creates: usize,
    }
    #[async_trait::async_trait]
    impl Github for Fake {
        async fn call(&mut self, args: &[&str]) -> Result<String> {
            if args.starts_with(&["pr", "create"]) {
                self.creates += 1;
            }
            self.replies.pop_front().expect("unexpected GitHub call")
        }
    }
    fn row(head: &str) -> String {
        serde_json::json!([{"number":12,"url":"https://github.com/example/repo/pull/12","headRefOid":head,"headRefName":"agent-fix/issue-1","baseRefName":"main","isCrossRepository":false,"state":"OPEN"}]).to_string()
    }
    #[tokio::test]
    async fn publication_lookup_requires_exact_base_identity() {
        let mut wrong:serde_json::Value=serde_json::from_str(&row("abc")).unwrap();
        wrong[0]["baseRefName"]=serde_json::json!("release");
        let mut github=Fake {replies:VecDeque::from([Ok(wrong.to_string())]),creates:0};
        assert!(find(&mut github,"agent-fix/issue-1","abc").await.unwrap().is_none());
        wrong[0].as_object_mut().unwrap().remove("baseRefName");
        let mut github=Fake {replies:VecDeque::from([Ok(wrong.to_string())]),creates:0};
        assert!(find(&mut github,"agent-fix/issue-1","abc").await.is_err());
        assert_eq!(github.creates,0);
    }

    #[tokio::test]
    async fn lost_create_response_recovers_exactly_one_pr() {
        let mut gh = Fake {
            replies: VecDeque::from([
                Ok("[]".into()),
                Err(anyhow::anyhow!("lost response")),
                Ok(row("abc")),
                Ok(row("abc")),
            ]),
            creates: 0,
        };
        let first = create_or_reconcile(&mut gh, "agent-fix/issue-1", "abc", &["pr", "create"])
            .await
            .unwrap();
        let second = create_or_reconcile(&mut gh, "agent-fix/issue-1", "abc", &["pr", "create"])
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(gh.creates, 1);
    }
    #[tokio::test]
    async fn pending_publication_reopens_without_another_build_or_create() {
        const CHILD:&str="AUTOSHIP_PENDING_PUBLICATION_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            use std::os::unix::fs::PermissionsExt;
            for response_mode in ["known","lost"] {
            let root=tempfile::Builder::new().prefix("autoship-publication-fixture-").tempdir_in("/tmp").unwrap();let gh=root.path().join("gh.py");
            augmentagent_test_support::write_executable(&gh,r#"#!/usr/bin/env python3
import json,os,pathlib,sys
root=pathlib.Path(os.environ['AUTOSHIP_PENDING_PUBLICATION_FIXTURE']);a=sys.argv[1:]
if a[:2]==['repo','view']: print('owner/repo')
elif a[:2]==['issue','view']: print(json.dumps({'state':'OPEN'}))
elif a[:1]==['api'] and a[1].endswith('/issues/1'): print(json.dumps(dict(number=1,state='open',labels=[])))
elif a[:1]==['api']: print(json.dumps({'object':{'sha':(root/'head').read_text()}}))
elif a[:2]==['pr','view']:
    if not (root/'visible').exists():sys.exit(1)
    print(json.dumps(dict(number=12,url='https://github.com/owner/repo/pull/12',headRefOid=(root/'head').read_text(),headRefName='agent-fix/issue-1',baseRefName='main',isCrossRepository=False,state='OPEN')))
elif a[:2]==['pr','create']:
    with (root/'attempts').open('a') as f:f.write('attempt\n')
    if (root/'creates').exists():
        print('A pull request already exists for this head/base',file=sys.stderr);sys.exit(1)
    with (root/'creates').open('a') as f:f.write('create\n')
    if os.environ.get('AUTOSHIP_PENDING_PUBLICATION_RESPONSE')=='lost':sys.exit(1)
    print('https://github.com/owner/repo/pull/12')
elif a[:2]==['pr','list']:
    if (root/'list-unavailable').exists():sys.exit(1)
    if not (root/'creates').exists(): print('[]')
    elif not (root/'visible').exists():print('[]')
    else: print(json.dumps([dict(number=12,url='https://github.com/owner/repo/pull/12',headRefOid=(root/'head').read_text(),headRefName='agent-fix/issue-1',baseRefName='main',isCrossRepository=False,state='OPEN')]))
else:sys.exit(2)
"#).unwrap();
            std::fs::set_permissions(&gh,std::fs::Permissions::from_mode(0o700)).unwrap();
            let out=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","self_improve::publication::tests::pending_publication_reopens_without_another_build_or_create","--nocapture"])
                .env(CHILD,root.path()).env("AUTOSHIP_PENDING_PUBLICATION_RESPONSE",response_mode).env("GH_BIN",gh).env("XDG_STATE_HOME",root.path().join("state"))
                .env("AUGMENTAGENT_AUTOPR_WORKFLOW_DB",root.path().join("state/workflow.db"))
                .output().unwrap();
            assert!(out.status.success(),"{}\n{}",String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));
            assert!(root.path().join("executed").exists());
            }
            return;
        }
        let root=PathBuf::from(std::env::var_os(CHILD).unwrap());let repo=root.join("repo");std::fs::create_dir(&repo).unwrap();
        for args in [vec!["init","-q"],vec!["config","user.name","Fixture"],vec!["config","user.email","fixture@example.invalid"]] {
            assert!(run("git",&args,&repo).await.unwrap().0);
        }
        std::fs::write(repo.join("source"),"candidate").unwrap();
        assert!(run("git",&["add","source"],&repo).await.unwrap().0);
        assert!(run("git",&["commit","-qm","candidate"],&repo).await.unwrap().0);
        let head=run("git",&["rev-parse","HEAD"],&repo).await.unwrap().1.trim().to_owned();
        assert!(run("git",&["update-ref","refs/remotes/origin/main",&head],&repo).await.unwrap().0);
        std::fs::write(root.join("head"),&head).unwrap();
        let worktree=root.join("retained-worker");
        assert!(run("git",&["worktree","add","-b","agent-fix/issue-1",worktree.to_str().unwrap(),&head],&repo).await.unwrap().0);
        let mut guard=workflow::WorkflowGuard::acquire(workflow::Start {repo_root:&repo,worktree:&worktree,repository:"owner/repo",source_issue:Some(1),pr:None,branch:"agent-fix/issue-1",contract:"contract",environment:"fixture"}).await.unwrap().unwrap();
        guard.audit_logger().model_call_admitted("codex").unwrap(); // Simulated already-paid builder admission.
        assert!(publish(&guard,&worktree,"agent-fix/issue-1",&head,1,&["pr","create","--head","agent-fix/issue-1","--base","main"],true).await.is_err());
        guard.transition(crate::autoship_workflow::Stage::Publish,"remote_publication_unconfirmed","await_publication_reconcile",0).await.unwrap();
        let pending=crate::autoship_workflow::WorkflowStore::open(&workflow::path()).unwrap().pending_publications("owner/repo").unwrap().into_iter().next().unwrap().1;
        let id=guard.id().to_owned();guard.finish().unwrap();
        // Simulate filesystem loss while Git still retains the exact commit and
        // linked-worktree registration. Free reconciliation must restore it.
        std::fs::remove_dir_all(&worktree).unwrap();
        if std::env::var("AUTOSHIP_PENDING_PUBLICATION_RESPONSE").as_deref()==Ok("lost") {
            assert!(run("git",&["update-ref","-d","refs/heads/agent-fix/issue-1"],&repo).await.unwrap().0);
        }
        assert!(pending_issue(&repo,1).await.unwrap());
        // A successful create response supplied direct identity, even while
        // both direct lookup and list visibility remain unavailable. Retrying
        // free reconciliation must not dispatch another create.
        reconcile_pending(&repo,false).await.unwrap();
        assert!(worktree.join("source").exists());
        assert_eq!(run("git",&["rev-parse","HEAD"],&worktree).await.unwrap().1.trim(),head);
        assert_eq!(std::fs::read_to_string(root.join("creates")).unwrap().lines().count(),1);
        // Reconciliation set a visibility backoff; expire only fixture time.
        rusqlite::Connection::open(workflow::path()).unwrap().execute(
            "UPDATE workflow SET checkpoint=json_set(checkpoint,'$.next.eligible_at_ms',0)",[]).unwrap();
        rusqlite::Connection::open(workflow::path()).unwrap().execute(
            "UPDATE publication_dispatch SET dispatched_at=dispatched_at-60001",[]).unwrap();
        reconcile_pending(&repo,false).await.unwrap();
        assert_eq!(std::fs::read_to_string(root.join("creates")).unwrap().lines().count(),1,
            "same-head/base server constraint prevents duplicate remote publication");
        let lost=std::env::var("AUTOSHIP_PENDING_PUBLICATION_RESPONSE").unwrap()=="lost";
        assert_eq!(std::fs::read_to_string(root.join("attempts")).unwrap().lines().count(),if lost {2} else {1},
            "unknown empty visibility permits bounded same-identity HTTP retry; known identity never does");
        rusqlite::Connection::open(workflow::path()).unwrap().execute(
            "UPDATE workflow SET checkpoint=json_set(checkpoint,'$.next.eligible_at_ms',0)",[]).unwrap();
        std::fs::write(root.join("visible"),"yes").unwrap();
        reconcile_pending(&repo,false).await.unwrap();
        let store=crate::autoship_workflow::WorkflowStore::open(&workflow::path()).unwrap();
        assert_eq!(store.snapshot(&id).unwrap().unwrap().pr,Some(12));
        assert_eq!(store.snapshot(&id).unwrap().unwrap().model_calls,1);
        assert!(!store.has_pending_publication(&id).unwrap());
        assert!(store.pending_operations(&id).unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(root.join("creates")).unwrap().lines().count(),1);
        // Model a crash after durable observation but before pending-index
        // deletion. Only direct lookup remains available; no list/create call
        // may be necessary for recovery of the already-confirmed identity.
        let guard=workflow::WorkflowGuard::acquire(workflow::Start {repo_root:&repo,worktree:&worktree,repository:"owner/repo",source_issue:Some(1),pr:Some(12),branch:"agent-fix/issue-1",contract:"contract",environment:"fixture"}).await.unwrap().unwrap();
        guard.save_publication(&pending).unwrap();guard.finish().unwrap();
        std::fs::write(root.join("list-unavailable"),"yes").unwrap();
        reconcile_pending(&repo,false).await.unwrap();
        assert!(!store.has_pending_publication(&id).unwrap());
        assert_eq!(store.snapshot(&id).unwrap().unwrap().model_calls,1);
        assert_eq!(std::fs::read_to_string(root.join("attempts")).unwrap().lines().count(),if lost {2}else{1});
        std::fs::write(root.join("executed"),"ok").unwrap();
    }

    /// #2279 — a built, verified candidate whose push failed for an
    /// infrastructure/identity reason (here: an unavailable destination) keeps
    /// its publication request. Once the cause is fixed, free reconciliation
    /// pushes the exact retained head and opens the PR: no rebuild, no scope,
    /// no model call and no picker turn.
    #[tokio::test]
    async fn failed_push_then_later_retry_publishes_retained_candidate() {
        const CHILD:&str="AUTOSHIP_PUBLISH_RETRY_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            use std::os::unix::fs::PermissionsExt;
            let root=tempfile::Builder::new().prefix("autoship-publish-retry-").tempdir_in("/tmp").unwrap();let gh=root.path().join("gh.py");
            augmentagent_test_support::write_executable(&gh,r#"#!/usr/bin/env python3
import json,os,pathlib,subprocess,sys
root=pathlib.Path(os.environ['AUTOSHIP_PUBLISH_RETRY_FIXTURE']);a=sys.argv[1:]
with (root/'calls').open('a') as f:f.write(json.dumps(a)+'\n')
def remote_head():
    out=subprocess.run(['git','ls-remote','--heads',str(root/'remote.git'),'refs/heads/agent-fix/issue-1'],capture_output=True,text=True)
    words=out.stdout.split()
    return words[0] if out.returncode==0 and len(words)==2 else None
def row():return dict(number=12,url='https://github.com/owner/repo/pull/12',headRefOid=(root/'head').read_text(),headRefName='agent-fix/issue-1',baseRefName='main',isCrossRepository=False,state='OPEN')
if a[:2]==['repo','view']: print('owner/repo')
elif a[:2]==['issue','view']: print(json.dumps({'state':'OPEN'}))
elif a[:1]==['api'] and a[1].endswith('/issues/1'): print(json.dumps(dict(number=1,state='open',labels=[])))
elif a[:1]==['api'] and '/git/ref/heads/agent-fix/issue-1' in a[1]:
    head=remote_head()
    if head is None:print('{"message":"Not Found"}');sys.exit(1)
    print(json.dumps({'object':{'sha':head}}))
elif a[:2]==['pr','view']:
    if not (root/'creates').exists():sys.exit(1)
    print(json.dumps(row()))
elif a[:2]==['pr','create']:
    with (root/'creates').open('a') as f:f.write('create\n')
    print('https://github.com/owner/repo/pull/12')
elif a[:2]==['pr','list']: print(json.dumps([row()] if (root/'creates').exists() else []))
else:sys.exit(2)
"#).unwrap();
            std::fs::set_permissions(&gh,std::fs::Permissions::from_mode(0o700)).unwrap();
            let out=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","self_improve::publication::tests::failed_push_then_later_retry_publishes_retained_candidate","--nocapture"])
                .env(CHILD,root.path()).env("GH_BIN",gh).env("XDG_STATE_HOME",root.path().join("state"))
                .env("AUGMENTAGENT_AUTOPR_WORKFLOW_DB",root.path().join("state/workflow.db"))
                .output().unwrap();
            assert!(out.status.success(),"{}\n{}",String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));
            assert!(root.path().join("executed").exists());
            return;
        }
        let root=PathBuf::from(std::env::var_os(CHILD).unwrap());let repo=root.join("repo");std::fs::create_dir(&repo).unwrap();
        for args in [vec!["init","-q"],vec!["config","user.name","Fixture"],vec!["config","user.email","fixture@example.invalid"]] {
            assert!(run("git",&args,&repo).await.unwrap().0);
        }
        std::fs::write(repo.join("source"),"verified candidate").unwrap();
        assert!(run("git",&["add","source"],&repo).await.unwrap().0);
        assert!(run("git",&["commit","-qm","candidate"],&repo).await.unwrap().0);
        let head=run("git",&["rev-parse","HEAD"],&repo).await.unwrap().1.trim().to_owned();
        assert!(run("git",&["update-ref","refs/remotes/origin/main",&head],&repo).await.unwrap().0);
        std::fs::write(root.join("head"),&head).unwrap();
        // The protected push destination is unavailable when the candidate is
        // ready (the renamed-origin incident failed in the same place: before
        // any Push intent or pack was dispatched).
        let remote=root.join("remote.git");
        assert!(run("git",&["remote","add","origin",remote.to_str().unwrap()],&repo).await.unwrap().0);
        let worktree=root.join("retained-worker");let branch="agent-fix/issue-1";
        assert!(run("git",&["worktree","add","-q","-b",branch,worktree.to_str().unwrap(),&head],&repo).await.unwrap().0);
        let args=["pr","create","--head",branch,"--base","main","--title","fix: candidate (#1)","--body","Verified."];
        let mut guard=workflow::WorkflowGuard::acquire(workflow::Start {repo_root:&repo,worktree:&worktree,repository:"owner/repo",source_issue:Some(1),pr:None,branch,contract:"contract",environment:"fixture"}).await.unwrap().unwrap();
        guard.audit_logger().model_call_admitted("codex").unwrap(); // Simulated already-paid build.
        // The fresh pipeline retains its exact publication request, then the
        // push fails before dispatch.
        assert!(publish(&guard,&worktree,branch,&head,1,&args,true).await.is_err(),"fixture published without a pushed branch");
        assert!(guard.push_fresh(&repo,branch,true).await.is_err(),"unavailable destination fixture pushed");
        let id=guard.id().to_owned();guard.finish().unwrap();
        let store=crate::autoship_workflow::WorkflowStore::open(&workflow::path()).unwrap();
        let stranded=store.snapshot(&id).unwrap().unwrap();
        assert_eq!((stranded.checkpoint.stage,stranded.checkpoint.next.reason.as_str()),(crate::autoship_workflow::Stage::Publish,"publishing_revision"));
        assert!(!store.pending_operations(&id).unwrap().iter().any(|operation|operation.kind==OperationKind::Push),
            "failed destination check dispatched a Push intent");
        assert!(pending_issue(&repo,1).await.unwrap(),"the built candidate lost its publication request");
        // The cause is fixed later (e.g. repository alias rollout).
        assert!(run("git",&["init","--bare","-q",remote.to_str().unwrap()],&repo).await.unwrap().0);
        rusqlite::Connection::open(workflow::path()).unwrap().execute(
            "UPDATE workflow SET checkpoint=json_set(checkpoint,'$.next.eligible_at_ms',0)",[]).unwrap();
        reconcile_pending(&repo,false).await.unwrap();
        let remote_head=run("git",&["ls-remote","--heads",remote.to_str().unwrap(),&format!("refs/heads/{branch}")],&repo).await.unwrap().1;
        assert!(remote_head.starts_with(&head),"retry never pushed the retained candidate: {remote_head:?}; calls={}",
            std::fs::read_to_string(root.join("calls")).unwrap_or_default());
        assert_eq!(std::fs::read_to_string(root.join("creates")).unwrap_or_default().lines().count(),1,"retry never opened the PR");
        let after=store.snapshot(&id).unwrap().unwrap();
        assert_eq!(after.pr,Some(12));
        assert_eq!(after.checkpoint.binding,stranded.checkpoint.binding,"retry rebound or rebuilt the verified candidate");
        assert_ne!(after.checkpoint.stage,crate::autoship_workflow::Stage::Scope,"retry fell back to scope");
        assert_eq!(after.model_calls,1,"publication retry spent model work");
        assert!(!store.has_pending_publication(&id).unwrap());
        assert!(store.pending_operations(&id).unwrap().is_empty());
        assert_eq!(rusqlite::Connection::open(workflow::path()).unwrap().query_row(
            "SELECT COUNT(*) FROM operation WHERE workflow=?1 AND receipt=?2",[&id,&format!("git-head:{head}")],|r|r.get::<_,i64>(0)).unwrap(),1,
            "exactly one confirmed Push of the retained head");
        // A later pass is idempotent: no second push dispatch or PR.
        reconcile_pending(&repo,false).await.unwrap();
        assert_eq!(std::fs::read_to_string(root.join("creates")).unwrap().lines().count(),1);
        std::fs::write(root.join("executed"),"ok").unwrap();
    }

    /// #2536 — #2503 built 710 lines, ran the one over-cap shrink, then parked
    /// (main moved during the 70-minute shrink). A parked candidate leaves the
    /// stages before Stage 4 commits and checkpoints it, so the last
    /// checkpoint still bound the build base. Publication committed the
    /// shrunk tree and the guard refused it as "not the checkpointed
    /// candidate", throwing the build back to scope. The committed shrink
    /// output must become the checkpointed candidate, be pushed and open a
    /// PR; a head that is not the worktree's HEAD is still refused.
    #[tokio::test]
    async fn over_cap_shrink_then_parked_publish_pushes_committed_candidate() {
        const CHILD:&str="AUTOSHIP_SHRINK_PUBLISH_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            use std::os::unix::fs::PermissionsExt;
            let root=tempfile::Builder::new().prefix("autoship-shrink-publish-").tempdir().unwrap();let gh=root.path().join("gh.py");
            augmentagent_test_support::write_executable(&gh,r#"#!/usr/bin/env python3
import json,os,pathlib,subprocess,sys
root=pathlib.Path(os.environ['AUTOSHIP_SHRINK_PUBLISH_FIXTURE']);a=sys.argv[1:]
with (root/'calls').open('a') as f:f.write(json.dumps(a)+'\n')
def remote_head():
    out=subprocess.run(['git','ls-remote','--heads',str(root/'remote.git'),'refs/heads/agent-fix/issue-1'],capture_output=True,text=True)
    words=out.stdout.split()
    return words[0] if out.returncode==0 and len(words)==2 else None
def row():return dict(number=12,url='https://github.com/owner/repo/pull/12',headRefOid=remote_head(),headRefName='agent-fix/issue-1',baseRefName='main',isCrossRepository=False,state='OPEN')
if a[:2]==['repo','view']: print('owner/repo')
elif a[:2]==['issue','view']: print(json.dumps({'state':'OPEN'}))
elif a[:1]==['api'] and a[1].endswith('/issues/1'): print(json.dumps(dict(number=1,state='open',labels=[])))
elif a[:1]==['api'] and '/git/ref/heads/agent-fix/issue-1' in a[1]:
    head=remote_head()
    if head is None:print('{"message":"Not Found"}');sys.exit(1)
    print(json.dumps({'object':{'sha':head}}))
elif a[:2]==['pr','view']:
    if not (root/'creates').exists():sys.exit(1)
    print(json.dumps(row()))
elif a[:2]==['pr','create']:
    with (root/'creates').open('a') as f:f.write('create\n')
    print('https://github.com/owner/repo/pull/12')
elif a[:2]==['pr','list']: print(json.dumps([row()] if (root/'creates').exists() else []))
else:sys.exit(2)
"#).unwrap();
            std::fs::set_permissions(&gh,std::fs::Permissions::from_mode(0o700)).unwrap();
            let out=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","self_improve::publication::tests::over_cap_shrink_then_parked_publish_pushes_committed_candidate","--nocapture"])
                .env(CHILD,root.path()).env("GH_BIN",gh).env("XDG_STATE_HOME",root.path().join("state"))
                .env("AUGMENTAGENT_AUTOPR_WORKFLOW_DB",root.path().join("state/workflow.db"))
                .output().unwrap();
            assert!(out.status.success(),"{}\n{}",String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));
            assert!(root.path().join("executed").exists());
            return;
        }
        let root=PathBuf::from(std::env::var_os(CHILD).unwrap());let repo=root.join("repo");std::fs::create_dir(&repo).unwrap();
        for args in [vec!["init","-q"],vec!["config","user.name","Fixture"],vec!["config","user.email","fixture@example.invalid"]] {
            assert!(run("git",&args,&repo).await.unwrap().0);
        }
        std::fs::write(repo.join("source"),"baseline\n").unwrap();
        assert!(run("git",&["add","source"],&repo).await.unwrap().0);
        assert!(run("git",&["commit","-qm","baseline"],&repo).await.unwrap().0);
        let base=run("git",&["rev-parse","HEAD"],&repo).await.unwrap().1.trim().to_owned();
        assert!(run("git",&["update-ref","refs/remotes/origin/main",&base],&repo).await.unwrap().0);
        let remote=root.join("remote.git");
        assert!(run("git",&["init","--bare","-q",remote.to_str().unwrap()],&repo).await.unwrap().0);
        assert!(run("git",&["remote","add","origin",remote.to_str().unwrap()],&repo).await.unwrap().0);
        let worktree=root.join("fresh-worker");let branch="agent-fix/issue-1";
        assert!(run("git",&["worktree","add","-q","-b",branch,worktree.to_str().unwrap(),&base],&repo).await.unwrap().0);
        let args=["pr","create","--draft","--head",branch,"--base","main","--title","fix: candidate (#1)","--body","Parked."];
        let mut guard=workflow::WorkflowGuard::acquire(workflow::Start {repo_root:&repo,worktree:&worktree,repository:"owner/repo",source_issue:Some(1),pr:None,branch,contract:"contract",environment:"fixture"}).await.unwrap().unwrap();
        // Build: the last checkpoint binds the base; the build is staged only.
        guard.transition(crate::autoship_workflow::Stage::Build,"plan_registered","build",0).await.unwrap();
        std::fs::write(worktree.join("source"),(0..710).map(|n|format!("line {n}\n")).collect::<String>()).unwrap();
        assert!(run("git",&["add","-A"],&worktree).await.unwrap().0);
        // Over-cap shrink trims the staged tree.
        std::fs::write(worktree.join("source"),(0..400).map(|n|format!("line {n}\n")).collect::<String>()).unwrap();
        assert!(run("git",&["add","-A"],&worktree).await.unwrap().0);
        // The run parks before Stage 4, so publication makes the first commit.
        assert!(run("git",&["commit","-qm","fix: candidate (#1)"],&worktree).await.unwrap().0);
        let head=run("git",&["rev-parse","HEAD"],&worktree).await.unwrap().1.trim().to_owned();
        assert_ne!(guard.binding().head,head,"fixture must start from the stale build binding");
        push_retained(&mut guard,&repo,&worktree,branch,&head,1,&args,true).await
            .expect("committed shrink output must be the checkpointed candidate");
        // Integrity: a head that is not the worktree's HEAD is still refused.
        let refused=push_retained(&mut guard,&repo,&worktree,branch,&base,1,&args,true).await.unwrap_err();
        assert!(format!("{refused:#}").contains("not the checkpointed candidate"),"{refused:#}");
        let remote_head=run("git",&["ls-remote","--heads",remote.to_str().unwrap(),&format!("refs/heads/{branch}")],&repo).await.unwrap().1;
        assert!(remote_head.starts_with(&head),"shrunk candidate was not pushed: {remote_head:?}");
        let published=publish(&guard,&worktree,branch,&head,1,&args,true).await.expect("parked candidate opens its draft");
        assert_eq!(published.number,12);
        let id=guard.id().to_owned();guard.finish().unwrap();
        let store=crate::autoship_workflow::WorkflowStore::open(&workflow::path()).unwrap();
        let after=store.snapshot(&id).unwrap().unwrap();
        assert_eq!(after.checkpoint.binding.head,head,"checkpoint does not bind the published candidate");
        assert_ne!(after.checkpoint.stage,crate::autoship_workflow::Stage::Scope,"publish fell back to scope");
        assert_eq!(after.pr,Some(12));
        assert!(!store.has_pending_publication(&id).unwrap());
        std::fs::write(root.join("executed"),"ok").unwrap();
    }

    #[tokio::test]
    async fn delayed_visibility_and_transient_lookup_never_duplicate_creation() {
        let mut gh=Fake {replies:VecDeque::from([Ok("[]".into()),Ok("created".into()),
            Err(anyhow::anyhow!("transient read failure")),Ok("[]".into()),Ok(row("abc"))]),creates:0};
        let published=create_or_reconcile(&mut gh,"agent-fix/issue-1","abc",&["pr","create"]).await.unwrap();
        assert_eq!(published.number,12);assert_eq!(gh.creates,1);assert!(gh.replies.is_empty());
        let mut gh=Fake {replies:VecDeque::from([Ok("[]".into()),Ok("created".into()),
            Ok("[]".into()),Ok("[]".into()),Ok("[]".into())]),creates:0};
        assert!(create_or_reconcile(&mut gh,"agent-fix/issue-1","abc",&["pr","create"]).await.is_err());
        assert_eq!(gh.creates,1);assert!(gh.replies.is_empty());
    }
    #[tokio::test]
    async fn unknown_state_and_changed_head_never_create_another_pr() {
        for response in [
            Err(anyhow::anyhow!("API unavailable")),
            Ok(row("other-head")),
        ] {
            let mut gh = Fake {
                replies: VecDeque::from([response]),
                creates: 0,
            };
            assert!(
                create_or_reconcile(&mut gh, "agent-fix/issue-1", "abc", &["pr", "create"])
                    .await
                    .is_err()
            );
            assert_eq!(gh.creates, 0);
        }
    }
    #[tokio::test]
    async fn closed_publication_is_not_recreated_after_lost_receipt() {
        let closed = row("abc").replace("OPEN", "CLOSED");
        let mut gh = Fake {
            replies: VecDeque::from([Ok(closed)]),
            creates: 0,
        };
        assert!(
            create_or_reconcile(&mut gh, "agent-fix/issue-1", "abc", &["pr", "create"])
                .await
                .is_err()
        );
        assert_eq!(gh.creates, 0);
    }
}

#[cfg(test)]
#[path = "self_improve_github_probe.rs"]
mod live_probe;
