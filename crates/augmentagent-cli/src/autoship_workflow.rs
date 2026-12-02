//! Durable autoship control-plane state. Workers get fenced leases, not authority
//! from a branch name or model-authored PR body. This store records evidence;
//! callers still enforce authorization, review and CI policy before side effects.
#[path="autoship_acceptance_escalation.rs"]
pub(crate) mod acceptance_escalation;
#[path="autoship_retry_policy.rs"]
pub(crate) mod retry_policy;
#[path="autoship_attempt_cap.rs"]
pub(crate) mod attempt_cap;
pub use attempt_cap::GlobalModelBudget;
#[path="autoship_command_fairness.rs"]
pub(crate) mod command_fairness;
#[path="autoship_owner_requalification.rs"]
pub(crate) mod owner_requalification;
#[path="autoship_scope_policy.rs"]
pub(crate) mod scope_policy;
#[path="autoship_terminal_parks.rs"]
pub(crate) mod terminal_parks;
#[path="autoship_scope_proof_gate.rs"]
pub(crate) mod scope_proof_gate;
#[path="autoship_witness_regeneration.rs"]
pub(crate) mod witness_regeneration;
#[path = "autoship_owner_checkout_recovery.rs"]
pub(crate) mod owner_checkout_recovery;
#[path = "autoship_checkout_continuity.rs"]
pub(crate) mod checkout_continuity;
#[path="autoship_review_custody.rs"]
mod review_custody;
#[path="autoship_review_binding_cap.rs"]
pub(crate) mod review_binding_cap;
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};

#[path = "autoship_native_tool_progress.rs"]
mod native_tool_progress;

#[path = "autoship_guarded_progress.rs"]
mod guarded_progress;

#[path = "autoship_family_budget.rs"]
pub(crate) mod family_budget;

#[cfg(test)]
#[path = "autoship_family_budget_tests.rs"]
mod family_budget_tests;
#[cfg(test)]
#[path = "autoship_park_guard_tests.rs"]
mod park_guard_tests;
#[path = "autoship_activity_observation.rs"]
mod activity_observation;
#[path = "autoship_idle_recovery.rs"]
pub(crate) mod idle_recovery;
#[path = "autoship_family_wait_release.rs"]
mod family_wait_release;
#[path = "autoship_outcome_classification.rs"]
mod outcome_classification;

#[path = "autoship_activity.rs"]
pub(crate) mod activity;
#[path = "autoship_runtime_events.rs"]
pub(crate) mod runtime_events;
#[path = "autoship_discord_request_schema.rs"]
mod discord_request_schema;

#[path = "autoship_adopted_publication.rs"]
mod adopted_publication;

#[path = "autoship_push_observation.rs"]
mod push_observation;
#[path = "autoship_publish_checkpoint.rs"]
mod publish_checkpoint;

#[path = "autoship_merge_allowance.rs"]
mod merge_allowance;
#[path = "autoship_merge_escalation.rs"]
pub(crate) mod merge_escalation;
#[path = "autoship_resource_refusal.rs"]
pub(crate) mod resource_refusal;
#[path = "autoship_progress.rs"]
pub(crate) mod progress;
#[path = "autoship_progress_retry.rs"]
pub(crate) mod progress_retry;
#[path = "autoship_progress_status.rs"]
pub(crate) mod progress_status;
#[path = "autoship_progress_resolution.rs"]
pub(crate) mod progress_resolution;
#[path = "autoship_delivery_actions.rs"]
mod delivery_actions;
#[path = "autoship_delivery.rs"]
pub(crate) mod delivery;
#[path = "autoship_deployment_progress.rs"]
pub(crate) mod deployment_progress;
#[path = "autoship_milestone.rs"]
mod milestone;
#[path = "autoship_discord_ingress.rs"]
pub(crate) mod discord_ingress;
#[path = "autoship_integration.rs"]
mod integration;
pub(crate) use integration::IntegrationReason;
#[path = "autoship_review_recovery.rs"]
mod review_recovery;
pub(crate) use review_recovery::ReviewRecoveryReadiness;
#[path = "autoship_review_epoch.rs"]
mod review_epoch;
#[path = "autoship_conversations.rs"]
mod conversations;
#[path = "autoship_owner_revision.rs"]
mod owner_revision;
#[path = "autoship_owner_turn.rs"]
pub(crate) mod owner_turn;
#[path = "autoship_owner_inbox.rs"]
pub(crate) mod owner_inbox;
#[path = "autoship_discord_controls.rs"]
pub(crate) mod discord_controls;
#[path = "autoship_owner_control.rs"]
pub(crate) mod owner_control;
#[path = "autoship_target_fence.rs"]
pub(crate) mod target_fence;
#[path = "autoship_verification_retry.rs"]
mod verification_retry;
#[path = "autoship_main_update.rs"]
pub(crate) mod main_update;
#[path = "autoship_ci_code_repair.rs"]
pub(crate) mod ci_code_repair;
#[path = "autoship_tool_capacity.rs"]
pub(crate) mod tool_capacity;
#[path = "autoship_retry_recovery.rs"]
pub(crate) mod retry_recovery;
#[path = "autoship_capacity_retry.rs"]
mod capacity_retry;
#[path = "autoship_qualification_recovery.rs"]
mod qualification_recovery;
pub(crate) use qualification_recovery::{SemanticReconsideration,RetainedWitnessReference,RetainedSetupDependency,RetainedSetupCapacity,RetainedSetupQuota,RETAINED_REQUALIFICATION_RULE};
#[path="autoship_qualification_schedule.rs"]
mod qualification_schedule;
pub(crate) use qualification_schedule::{RecoveryContext,RecoveryCandidate};
#[path = "autoship_verifier_custody.rs"]
mod verifier_custody;
pub(crate) use verifier_custody::{VerifierEvidence,VerifierEvidenceInspection};
pub use verification_retry::{VerificationDomain, HOSTED_CI_PENDING_REASON, RESCOPE_STOP_ACTION, RESCOPE_STOP_MAIN_EVIDENCE,
    RESCOPE_STOP_REASON, RESCOPE_STOP_REQUEST_EVIDENCE};
#[path = "autoship_submission.rs"]
pub(crate) mod submission;
pub use merge_allowance::{MergeAllowance, MergeDispatchRecord, MergeReleaseProof, merge_request_not_executed, merge_response_refused};
pub use merge_escalation::UnresolvedMergeHold;
pub use deployment_progress::{DeploymentOutcome, DeploymentReceipt};
pub(crate) use merge_allowance::validate_merge_receipt_identity;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Intake,
    Scope,
    Build,
    Verify,
    Review,
    Reconcile,
    Publish,
    AwaitChecks,
    Merge,
    Held,
    Retired,
    Merged,
}

/// Exact controller review causes shared by safe progress projection and the
/// existing explicit owner-retry path. This never grants review or merge approval.
pub(crate) fn is_review_hold_reason(reason: &str) -> bool {
    matches!(reason, "provenance-unknown" | "no-reviewer-capacity" | "reviewer-latched"
        | "review-evidence-budget" | "review-recovery-required")
}

/// Stable identity survives branch renames and changed heads. Repository must
/// be the canonical owner/name returned by the trusted repository adapter.
pub fn workflow_id(repo: &str, issue: u64) -> Result<String> {
    ensure!(
        !repo.trim().is_empty() && issue > 0,
        "invalid workflow identity"
    );
    Ok(format!("{}#{issue}", repo.to_ascii_lowercase()))
}

/// PRs adopted without a source issue, or multiple PRs for one issue, each
/// have their own identity. This key does not assert trust or approval.
pub fn pr_workflow_id(repo: &str, pr: u64) -> Result<String> {
    ensure!(
        !repo.trim().is_empty() && pr > 0,
        "invalid PR workflow identity"
    );
    Ok(format!("{}/pr/{pr}", repo.to_ascii_lowercase()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub head: String,
    pub contract: String,
    /// Digest includes reviewed base/tree, verifier receipts and tool environment.
    pub evidence_hash: String,
}
impl Binding {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.head.trim().is_empty() && self.head.len() <= 256,
            "bounded head is required"
        );
        ensure!(
            !self.contract.trim().is_empty() && self.contract.len() <= 256,
            "contract version is required"
        );
        ensure!(
            !self.evidence_hash.trim().is_empty() && self.evidence_hash.len() <= 256,
            "evidence digest is required"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextAction {
    /// Machine-readable reason, e.g. `ci_pending`, not the model transcript.
    pub reason: String,
    pub action: String,
    pub eligible_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub stage: Stage,
    pub binding: Binding,
    /// Content-addressed receipt IDs; never credentials or private transcripts.
    pub evidence: Vec<String>,
    pub next: NextAction,
}

#[derive(Debug, Clone)]
pub struct Lease {
    pub workflow: String,
    pub owner: String,
    pub generation: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub workflow: String,
    pub branch: String,
    pub pr: Option<u64>,
    pub checkpoint: Checkpoint,
    pub attempts: u64,
    pub wall_ms: u64,
    pub model_calls: u64,
    pub tokens: u64,
    pub heartbeat_at_ms: i64,
    pub progress_at_ms: i64,
    pub lease_until_ms: i64,
    pub generation: i64,
}

/// Shared wait shape for acquisition and dispatch. Recovery evidence still
/// requires separate authentication and grants no builder or merge approval.
pub(crate) fn awaits_initial_input(checkpoint:&Checkpoint)->bool {
    checkpoint.stage==Stage::Scope && INITIAL_INPUT_WAITS.iter().any(|(reason,action)|
        checkpoint.next.reason==*reason && checkpoint.next.action==*action)
}
/// Every reason → await pair an initial verifier hold can produce. #2370's
/// guard proves each one leaves automatically; none waits on a human.
pub(crate) const INITIAL_INPUT_WAITS:&[(&str,&str)]=&[
    ("acceptance_verifier_repair_exhausted","await_acceptance_input_change"),
    ("acceptance_verifier_amendment_declined","await_acceptance_input_change"),
    ("acceptance_contract_invalid","await_acceptance_input_change"),
    ("acceptance_strategies_exhausted","await_new_execution_inputs"),
    ("readiness_assessment_invalid","await_readiness_input_change"),
    ("acceptance_verifier_evidence_unknown","await_original_evidence_recovery"),
    ("acceptance_verifier_infrastructure_unavailable","await_verifier_infrastructure_recovery"),
];

/// #2432 — is this workflow resuming work already in flight, rather than
/// starting fresh? The #851 daily attempt ledger caps fresh starts only; work
/// past the start is governed by its own lease, `eligible_at` backoff and the
/// per-review cost cap (#2421). On 2026-11-21 the ledger held three PRs in
/// verify/reconcile for 8+ hours.
pub(crate) fn resumes_existing_work(snapshot:&Snapshot)->bool {
    let stage=snapshot.checkpoint.stage;
    if matches!(stage,Stage::Merged|Stage::Retired) {return false;}
    matches!(stage,Stage::Build|Stage::Verify|Stage::Review|Stage::Reconcile|Stage::Publish)
        || snapshot.pr.is_some()
        || matches!(snapshot.checkpoint.next.action.as_str(),"resume_preserved_work"|"resume_preserved_pr")
}

/// Shape only; the unpaid consumer separately authenticates the exact private
/// decline and original source before a transaction can queue reconsideration.
pub(crate) fn legacy_amendment_input(checkpoint:&Checkpoint)->Option<&str> {
    if checkpoint.stage!=Stage::Scope || checkpoint.next.action!="await_acceptance_input_change"
        || !matches!(checkpoint.next.reason.as_str(),"acceptance_verifier_repair_exhausted"|"acceptance_verifier_amendment_declined")
        || checkpoint.evidence.len()!=1 {return None;}
    let input=checkpoint.evidence[0].strip_prefix("amendment-input:")?;
    (input.len()==64 && input.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some(input)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    CreatePr,
    Push,
    MergePr,
    RetirePr,
    ReadyPr,
    RetargetPr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: String,
    pub workflow: String,
    pub kind: OperationKind,
    pub binding: Binding,
    /// Absent means uncertain/pending: reconcile the remote before retrying.
    pub receipt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub reviewer: String,
    pub binding: Binding,
    pub approved: bool,
    pub evidence: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ResourceCharge {
    pub wall_ms: u64,
    pub model_calls: u64,
    pub tokens: u64,
}

pub fn default_path() -> std::path::PathBuf {
    std::env::var_os("AUGMENTAGENT_AUTOPR_WORKFLOW_DB")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            augmentagent_channel_core::state_dir::state_dir_or(".").join("autopr-workflow.sqlite3")
        })
}

fn observation_available(conn: &Connection, now_ms: i64, required: u64, cap: u64) -> Result<bool> {
    observation_capacity(conn,now_ms,required,cap,false)
}
fn observation_capacity(conn: &Connection, now_ms: i64, required: u64, cap: u64, allow_shipping: bool) -> Result<bool> {
    let shipping: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM workflow WHERE owner IS NOT NULL AND lease_until>?1 AND id NOT LIKE 'autoship-observation/%' AND id NOT LIKE 'autoship-canary/%')",[now_ms],|r|r.get(0))?;
    let used: u64 = conn.query_row("SELECT COALESCE(SUM(calls),0) FROM observation_charge WHERE day=?1",[now_ms.div_euclid(86_400_000)],|r|r.get(0))?;
    let reserved: u64 = conn.query_row("SELECT COALESCE(SUM(r.reserved-r.used),0) FROM observation_reservation r JOIN workflow w ON w.id=r.workflow AND w.generation=r.generation WHERE w.owner IS NOT NULL AND w.lease_until>?1",[now_ms],|r|r.get(0))?;
    Ok((!shipping || allow_shipping) && required > 0 && used.checked_add(reserved).and_then(|n|n.checked_add(required)).is_some_and(|total| total <= cap))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaimPurpose { General, Productive, MergeReconciliation }

#[cfg(test)]
mod acceptance_input_wait_claim_tests {
    use super::*;
    #[test]
    fn acceptance_input_wait_claim_is_atomic_and_preserves_charges_and_guards() {
        for reason in ["acceptance_verifier_amendment_declined","acceptance_verifier_repair_exhausted","acceptance_contract_invalid","readiness_assessment_invalid"] {
            for change in ["head","contract","environment"] {
                let dir=tempfile::tempdir().unwrap();let path=dir.path().join("workflow.db");
                let mut store=WorkflowStore::open(&path).unwrap();
                let binding=Binding {head:"head".into(),contract:"contract".into(),evidence_hash:"environment".into()};
                store.register("owner/repo#1","fixture",binding.clone(),1).unwrap();
                let mut stale=WorkflowStore::open(&path).unwrap();
                let setup=store.claim("owner/repo#1","first",2,1000).unwrap().unwrap();
                store.charge(&setup,"prior-paid-work",ResourceCharge {model_calls:3,tokens:700,wall_ms:5},3).unwrap();
                let mut checkpoint=store.snapshot(&setup.workflow).unwrap().unwrap().checkpoint;
                checkpoint.stage=Stage::Scope;
                checkpoint.next=NextAction {reason:reason.into(),action:if reason=="readiness_assessment_invalid" {"await_readiness_input_change"} else {"await_acceptance_input_change"}.into(),eligible_at_ms:0};
                store.checkpoint(&setup,&checkpoint,4).unwrap();store.release(&setup,5).unwrap();
                let before=store.snapshot(&setup.workflow).unwrap().unwrap();let events=store.events(&setup.workflow).unwrap();
                let recoverable=matches!(reason,"acceptance_verifier_repair_exhausted"|"acceptance_verifier_amendment_declined"|"acceptance_contract_invalid");
                let mut planning_claims=0;
                for now in [6,86_400_001,2*86_400_000] {
                    if recoverable {
                        let plan=stale.claim_productive_for_binding(&setup.workflow,"planning",now,1000,&binding).unwrap().unwrap();
                        assert!(store.claim_productive_for_binding(&setup.workflow,"racer",now+1,1000,&binding).unwrap().is_none());
                        let current=store.snapshot(&setup.workflow).unwrap().unwrap();
                        assert_eq!(current.checkpoint,before.checkpoint);
                        assert_eq!((current.model_calls,current.tokens,current.wall_ms),(3,700,5));
                        stale.release(&plan,now+2).unwrap();planning_claims+=1;continue;
                    }
                    assert!(stale.claim_productive_for_binding(&setup.workflow,"stale-reader",now,1000,&binding).unwrap().is_none());
                    assert!(stale.claim_productive(&setup.workflow,"unbound-reader",now,1000).unwrap().is_none());
                    assert_eq!(store.snapshot(&setup.workflow).unwrap().unwrap(),before);
                    assert_eq!(store.events(&setup.workflow).unwrap(),events);
                }
                let mut changed=binding.clone();
                match change {"head"=>changed.head="new-head".into(),"contract"=>changed.contract="new-contract".into(),_=>changed.evidence_hash="new-environment".into()}
                store.set_owner_pause(&setup.workflow,"owner",0,true,3*86_400_000).unwrap();
                assert!(stale.claim_productive_for_binding(&setup.workflow,"paused",3*86_400_000+1,1000,&changed).unwrap().is_none());
                store.set_owner_pause(&setup.workflow,"owner",1,false,3*86_400_000+2).unwrap();
                let next=stale.claim_productive_for_binding(&setup.workflow,"changed-input",3*86_400_000+3,1000,&changed).unwrap().unwrap();
                assert!(store.claim_productive_for_binding(&setup.workflow,"racer",3*86_400_000+4,1000,&changed).unwrap().is_none());
                let after=store.snapshot(&setup.workflow).unwrap().unwrap();
                assert_eq!((after.model_calls,after.tokens,after.wall_ms),(3,700,5));
                assert_eq!(after.attempts,before.attempts+planning_claims+1);
                stale.release(&next,3*86_400_000+5).unwrap();
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct MissingScopeResponse;
impl std::fmt::Display for MissingScopeResponse {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {write!(f,"committed scope response evidence unavailable")}
}
impl std::error::Error for MissingScopeResponse {}

pub(crate) const BASELINE_NATIVE_PURPOSE_PREFIX:&str="baseline-witness-native-v1:";

#[derive(Debug)]
pub(crate) struct NativeScopeOutcomeUnresolved;
impl std::fmt::Display for NativeScopeOutcomeUnresolved {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        write!(f,"original baseline-witness native outcome requires evidence recovery")
    }
}
impl std::error::Error for NativeScopeOutcomeUnresolved {}

/// This namespace identifies an exact controller request, independently of
/// later candidate bindings. It reuses the protected scope-response store.
pub(crate) fn baseline_native_response_keys(purpose:&str)->Result<(String,String)> {
    let input=purpose.strip_prefix(BASELINE_NATIVE_PURPOSE_PREFIX).context("not a baseline native request")?;
    ensure!(input.len()==64 && input.bytes().all(|c|c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),"invalid baseline native request identity");
    let proof=format!("{:x}",Sha256::digest(serde_json::to_vec(&("native-scope-response-provenance-v1",input))?));
    Ok((input.into(),proof))
}

pub(crate) struct NativeScopeCustody {
    pub input:String,
    pub response:String,
    pub provenance:String,
    pub provider:submission::Provider,
}

/// Original charged admission and completed data. The historical binding is
/// evidence identity; it never authorizes work on the current candidate.
pub(crate) struct NativeScopeAdmissionData {
    pub custody:NativeScopeCustody,
    pub binding:Binding,
}

/// An identical content-addressed response produced again after a recovery
/// cutover is a fresh fact for the new episode; index it past the cutover.
fn reindex_after_cutover(tx:&Transaction<'_>,lease:&Lease,key:&str,now:i64)->Result<()> {
    let cutover=owner_checkout_recovery::cutover_seq(tx,&lease.workflow)?;
    if cutover==0 {return Ok(());}
    let indexed:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow=?1 AND seq>?2 AND kind='scope_stage_response_recorded' AND json_extract(payload,'$.key')=?3)",params![lease.workflow,cutover,key],|r|r.get(0))?;
    if !indexed {event(tx,&lease.workflow,lease.generation,"scope_stage_response_recorded",&serde_json::json!({"key":key}).to_string(),now)?;}
    Ok(())
}
fn baseline_native_custody(tx:&Connection,workflow:&str)->Result<Vec<NativeScopeCustody>> {
    Ok(baseline_native_admissions(tx,workflow)?.into_iter().map(|data|data.custody).collect())
}
fn baseline_native_admissions(tx:&Connection,workflow:&str)->Result<Vec<NativeScopeAdmissionData>> {
    let cutover=owner_checkout_recovery::cutover_seq(tx,workflow)?;
    let mut statement=tx.prepare("SELECT payload FROM workflow_event WHERE workflow=?1 AND seq>?2 AND kind='native_model_admitted' ORDER BY seq")?;
    let admissions=statement.query_map(params![workflow,cutover],|r|r.get::<_,String>(0))?;
    let mut custody=Vec::new();let mut seen=std::collections::BTreeSet::new();
    for admission in admissions {
        let admission:serde_json::Value=serde_json::from_str(&admission?)?;
        let Some(purpose)=admission["bounded"]["purpose"].as_str().filter(|p|p.starts_with(BASELINE_NATIVE_PURPOSE_PREFIX)) else {continue};
        let (raw,proof)=baseline_native_response_keys(purpose)?;
        ensure!(seen.insert(purpose.to_owned()),"baseline native input has multiple actual admissions");
        ensure!(admission["reviewer"]==true && admission["bounded"]["limit"]==1,"baseline admission lacks fresh-review attribution");
        let provider:submission::Provider=serde_json::from_value(admission["provider"].clone())?;
        let binding:Binding=serde_json::from_value(admission["bounded"]["binding"].clone())?;
        let receipt=admission["receipt"].as_str().context("baseline admission lost its accounting receipt")?;
        let charged:Option<u32>=tx.query_row("SELECT model_calls FROM resource_charge WHERE workflow=?1 AND id=?2",params![workflow,receipt],|r|r.get(0)).optional()?;
        let counted:Option<u32>=tx.query_row("SELECT attempts FROM bounded_attempt WHERE workflow=?1 AND purpose=?2 AND binding=?3",params![workflow,purpose,serde_json::to_string(&binding)?],|r|r.get(0)).optional()?;
        if charged!=Some(1) || counted!=Some(1) {return Err(NativeScopeOutcomeUnresolved.into());}
        let response:Option<String>=tx.query_row("SELECT response FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![workflow,raw],|r|r.get(0)).optional()?;
        let provenance:Option<String>=tx.query_row("SELECT response FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![workflow,proof],|r|r.get(0)).optional()?;
        match (response,provenance) {
            (Some(response),Some(provenance))=>custody.push(NativeScopeAdmissionData {custody:NativeScopeCustody {input:raw,response,provenance,provider},binding}),
            _=>return Err(NativeScopeOutcomeUnresolved.into()),
        }
    }
    let counted=match owner_checkout_recovery::native_attempts(tx,workflow)? {
        Some(counted)=>counted,
        None=>tx.query_row("SELECT COALESCE(SUM(attempts),0) FROM bounded_attempt WHERE workflow=?1 AND substr(purpose,1,length(?2))=?2",params![workflow,BASELINE_NATIVE_PURPOSE_PREFIX],|r|r.get::<_,u64>(0))?,
    };
    if counted!=custody.len() as u64 {return Err(NativeScopeOutcomeUnresolved.into());}
    // This returns original custody, not semantic qualification. The consumer
    // must validate every private native provenance file before new dispatch.
    Ok(custody)
}

pub struct WorkflowStore {
    conn: Connection,
}

/// The same immutable response lookup serves leased execution and free data
/// inspection; a recorded-but-missing result is never a fresh empty slot.
fn read_scope_response(conn:&Connection,workflow:&str,key:&str)->Result<Option<String>> {
    if let Some(value)=owner_checkout_recovery::scope_response(conn,workflow,key)? {return Ok(value);}
    let value=conn.query_row("SELECT response FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![workflow,key],|r|r.get(0)).optional()?;
    if value.is_none() {
        let malformed:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow=?1 AND kind='scope_stage_response_recorded' AND NOT json_valid(payload))",[workflow],|row|row.get(0))?;
        if malformed {return Err(MissingScopeResponse.into());}
        let recorded:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow=?1 AND kind='scope_stage_response_recorded' AND json_extract(payload,'$.key')=?2)",params![workflow,key],|row|row.get(0))?;
        if recorded {return Err(MissingScopeResponse.into());}
    }
    Ok(value)
}

/// Budget recovery and readiness require the same committed body/receipt pair.
fn read_recorded_scope_response(conn:&Connection,workflow:&str,key:&str)->Result<Option<String>> {
    let value=read_scope_response(conn,workflow,key)?;
    if value.is_some() {
        let recorded:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow=?1 AND kind='scope_stage_response_recorded' AND CASE WHEN json_valid(payload) THEN json_extract(payload,'$.key')=?2 ELSE 0 END)",params![workflow,key],|row|row.get(0))?;
        if !recorded {return Err(MissingScopeResponse.into());}
    }
    Ok(value)
}

fn read_scope_response_keys(conn:&Connection,workflow:&str,after:&str)->Result<Vec<String>> {
    if let Some(keys)=owner_checkout_recovery::scope_keys(conn,workflow,after)? {return Ok(keys);}
    let invalid:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow=?1 AND kind='scope_stage_response_recorded' AND CASE WHEN json_valid(payload) THEN COALESCE(json_type(payload,'$.key')!='text' OR length(json_extract(payload,'$.key'))!=64,1) ELSE 1 END)",[workflow],|row|row.get(0))?;
    if invalid {return Err(MissingScopeResponse.into());}
    let keys={let mut statement=conn.prepare("SELECT key FROM (SELECT key FROM scope_stage_response WHERE workflow=?1 UNION SELECT json_extract(payload,'$.key') AS key FROM workflow_event WHERE workflow=?1 AND kind='scope_stage_response_recorded') WHERE key>?2 ORDER BY key LIMIT 16")?;
        let rows=statement.query_map(params![workflow,after],|row|row.get::<_,String>(0))?;rows.collect::<rusqlite::Result<Vec<_>>>()?};
    if keys.iter().any(|key|key.len()!=64 || !key.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) {return Err(MissingScopeResponse.into());}
    Ok(keys)
}

struct CustodyHold<'a> {physical:bool,plan:Option<&'a str>,semantic_source:Option<&'a str>,setup:Option<&'a RetainedSetupDependency>,setup_candidate:Option<&'a Binding>}

impl WorkflowStore {
    /// Inspect already charged original responses without granting a lease or
    /// model authority. Callers must authenticate custody and current inputs.
    pub(crate) fn inspect_baseline_native_custody(&self,workflow:&str)->Result<Vec<NativeScopeCustody>> {
        let tx=self.conn.unchecked_transaction()?;
        let custody=baseline_native_custody(&tx,workflow)?;
        tx.commit()?;Ok(custody)
    }
    pub(crate) fn require_baseline_native_custody(&mut self,lease:&Lease,binding:&Binding,now:i64)->Result<()> {
        self.baseline_native_custody(lease,binding,now).map(|_|())
    }
    pub(crate) fn baseline_native_custody(&mut self,lease:&Lease,binding:&Binding,now:i64)->Result<Vec<NativeScopeCustody>> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,binding,now)?;
        let custody=baseline_native_custody(&tx,&lease.workflow)?;
        tx.commit()?;Ok(custody)
    }
    /// Preview existing protected state without schema initialization or writes.
    pub fn open_read_only(path: &Path) -> Result<Option<Self>> {
        use std::os::unix::fs::MetadataExt;
        // Never open/close a raw OS descriptor for a live SQLite database.
        // POSIX close() releases this process's locks for *every* connection.
        // SQLite's VFS coordinates its own descriptors; NOFOLLOW supplies the
        // link protection without bypassing that coordination.
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta)=>meta,Err(error) if error.kind()==std::io::ErrorKind::NotFound=>return Ok(None),
            Err(error)=>return Err(error.into()),
        };
        ensure!(meta.is_file() && meta.nlink()==1 && meta.uid()==unsafe {libc::geteuid()} && meta.mode()&0o077==0,"workflow preview state is not owner-private");
        let conn=Connection::open_with_flags(path,rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY|rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX|rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        let after=std::fs::symlink_metadata(path)?;
        ensure!(meta.dev()==after.dev() && meta.ino()==after.ino() && after.is_file() && after.nlink()==1 && after.uid()==meta.uid() && after.mode()&0o077==0,"workflow preview state changed during open");
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(Some(Self {conn}))
    }

    pub fn scope_stage_response(&mut self,lease:&Lease,binding:&Binding,key:&str,now:i64)->Result<Option<String>> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;require_binding(&tx,lease,binding,now)?;
        let value=read_scope_response(&tx,&lease.workflow,key)?;
        tx.commit()?;Ok(value)
    }
    /// Budget recovery needs both the immutable body and its committed receipt.
    pub(crate) fn recorded_scope_stage_response(&mut self,lease:&Lease,binding:&Binding,key:&str,now:i64)->Result<Option<String>> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;require_binding(&tx,lease,binding,now)?;
        let value=read_recorded_scope_response(&tx,&lease.workflow,key)?;
        tx.commit()?;Ok(value)
    }
    /// Bounded union includes receipts whose bodies were lost, never treating
    /// their absence as permission to create a fresh verifier budget.
    pub(crate) fn scope_stage_response_keys(&mut self,lease:&Lease,binding:&Binding,after:&str,now:i64)->Result<Vec<String>> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;require_binding(&tx,lease,binding,now)?;
        let keys=read_scope_response_keys(&tx,&lease.workflow,after)?;
        tx.commit()?;Ok(keys)
    }

    pub fn record_scope_stage_response(&mut self,lease:&Lease,binding:&Binding,key:&str,response:&str,now:i64)->Result<()> {
        ensure!(key.len()==64 && response.len()<=2*1024*1024,"invalid bounded scope response");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;require_binding(&tx,lease,binding,now)?;
        let prior:Option<String>=tx.query_row("SELECT response FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![lease.workflow,key],|r|r.get(0)).optional()?;
        if let Some(prior)=prior {ensure!(prior==response,"scope response is immutable");reindex_after_cutover(&tx,lease,key,now)?;} else {
            tx.execute("INSERT INTO scope_stage_response VALUES(?1,?2,?3)",params![lease.workflow,key,response])?;
            event(&tx,&lease.workflow,lease.generation,"scope_stage_response_recorded",&serde_json::json!({"key":key}).to_string(),now)?;
        }tx.commit()?;Ok(())
    }

    /// A protected response and its native provenance are one completed fact.
    /// A half-pair is missing evidence, never permission for another model call.
    pub fn scope_stage_response_pair(&mut self,lease:&Lease,binding:&Binding,key:&str,provenance_key:&str,now:i64)->Result<Option<(String,String)>> {
        ensure!(key != provenance_key, "scope response and provenance keys must differ");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,binding,now)?;
        let mut values=Vec::new();
        for current in [key,provenance_key] {
            let value:Option<String>=tx.query_row("SELECT response FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![lease.workflow,current],|r|r.get(0)).optional()?;
            if value.is_none() {
                let recorded:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow=?1 AND kind='scope_stage_response_recorded' AND (NOT json_valid(payload) OR json_extract(payload,'$.key')=?2))",params![lease.workflow,current],|r|r.get(0))?;
                if recorded {return Err(MissingScopeResponse.into());}
            }
            values.push(value);
        }
        let provenance=values.pop().unwrap();let response=values.pop().unwrap();
        let result=match (response,provenance) {
            (None,None)=>None,
            (Some(response),Some(provenance))=>Some((response,provenance)),
            _=>return Err(MissingScopeResponse.into()),
        };
        tx.commit()?;Ok(result)
    }

    pub fn record_scope_stage_response_pair(&mut self,lease:&Lease,binding:&Binding,key:&str,response:&str,provenance_key:&str,provenance:&str,now:i64)->Result<()> {
        ensure!(key != provenance_key && key.len()==64 && provenance_key.len()==64
            && response.len()<=2*1024*1024 && provenance.len()<=2*1024*1024, "invalid bounded scope response pair");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,binding,now)?;
        let mut existing=Vec::new();
        for current in [key,provenance_key] {
            let prior:Option<String>=tx.query_row("SELECT response FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![lease.workflow,current],|r|r.get(0)).optional()?;
            if prior.is_none() {
                let recorded:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow=?1 AND kind='scope_stage_response_recorded' AND (NOT json_valid(payload) OR json_extract(payload,'$.key')=?2))",params![lease.workflow,current],|r|r.get(0))?;
                if recorded {return Err(MissingScopeResponse.into());}
            }
            existing.push(prior);
        }
        if existing[0].is_some() != existing[1].is_some() {return Err(MissingScopeResponse.into());}
        for (current,value) in [(key,response),(provenance_key,provenance)] {
            let prior:Option<String>=tx.query_row("SELECT response FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![lease.workflow,current],|r|r.get(0)).optional()?;
            if let Some(prior)=prior {ensure!(prior==value,"scope response is immutable");} else {
                tx.execute("INSERT INTO scope_stage_response VALUES(?1,?2,?3)",params![lease.workflow,current,value])?;
                event(&tx,&lease.workflow,lease.generation,"scope_stage_response_recorded",&serde_json::json!({"key":current}).to_string(),now)?;
            }
        }
        tx.commit()?;Ok(())
    }

    pub fn set_readiness_dependency(&mut self,lease:&Lease,binding:&Binding,repository:&str,issue:u64,record:Option<(&str,&str,&str,&str)>,now:i64)->Result<()> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,binding,now)?;
        if let Some((request_hash,base,kind,evidence))=record {
            ensure!(!request_hash.is_empty() && !base.is_empty() && !kind.is_empty() && evidence.len()<=2*1024*1024,"invalid readiness dependency");
            tx.execute("INSERT INTO issue_readiness_dependencies VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(repository,issue) DO UPDATE SET request_hash=excluded.request_hash,base=excluded.base,kind=excluded.kind,evidence=excluded.evidence",params![repository,issue,request_hash,base,kind,evidence])?;
        } else {tx.execute("DELETE FROM issue_readiness_dependencies WHERE repository=?1 AND issue=?2",params![repository,issue])?;}
        event(&tx,&lease.workflow,lease.generation,"readiness_dependency_changed",&serde_json::json!({"repository":repository,"issue":issue,"kind":record.map(|r|r.2)}).to_string(),now)?;
        tx.commit()?;Ok(())
    }

    pub fn set_pr_readiness_dependency(&mut self,lease:&Lease,binding:&Binding,repository:&str,pr:u64,record:Option<(&str,&str,&str)>,now:i64)->Result<()> {
        ensure!(lease.workflow==pr_workflow_id(repository,pr)?,"PR readiness requires its genuine PR workflow");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,binding,now)?;
        if let Some((request_hash,base,evidence))=record {
            ensure!(request_hash.len()==64 && !base.is_empty() && evidence.len()<=2*1024*1024,"invalid PR readiness dependency");
            tx.execute("INSERT INTO pr_readiness_dependencies VALUES(?1,?2,?3,?4) ON CONFLICT(workflow) DO UPDATE SET request_hash=excluded.request_hash,base=excluded.base,evidence=excluded.evidence",params![lease.workflow,request_hash,base,evidence])?;
        } else {tx.execute("DELETE FROM pr_readiness_dependencies WHERE workflow=?1",[&lease.workflow])?;}
        event(&tx,&lease.workflow,lease.generation,"pr_readiness_dependency_changed",&serde_json::json!({"source":{"pull_request":pr},"blocked":record.is_some()}).to_string(),now)?;
        tx.commit()?;Ok(())
    }

    pub(crate) fn query_connection<T>(&self,query:impl FnOnce(&Connection)->Result<T>)->Result<T> { query(&self.conn) }

    pub fn open(path: &Path) -> Result<Self> {
        ensure!(
            path != Path::new(":memory:"),
            "workflow state must be durable"
        );
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let before=match std::fs::symlink_metadata(path) {
            Ok(metadata)=> {
                ensure!(metadata.is_file() && metadata.nlink()==1 && metadata.uid()==unsafe{libc::geteuid()},"state must be a singly linked regular file owned by daemon uid");
                Some(metadata)
            },
            Err(error) if error.kind()==std::io::ErrorKind::NotFound=>None,
            Err(error)=>return Err(error.into()),
        };
        // SQLite opens/creates the file itself. Its new file is still empty;
        // restrict it before any PRAGMA, schema, journal, or authority writes.
        // Opening a second raw descriptor here would silently cancel locks
        // belonging to other SQLite connections in this process on close().
        let conn=Connection::open_with_flags(path,rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE|rusqlite::OpenFlags::SQLITE_OPEN_CREATE|rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX|rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        let metadata=std::fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_file() && metadata.nlink() == 1,
            "state must be a singly linked regular file"
        );
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() },
            "state must be owned by daemon uid"
        );
        if let Some(before)=before {ensure!(before.dev()==metadata.dev() && before.ino()==metadata.ino(),"workflow state changed during open");}
        std::fs::set_permissions(path,std::fs::Permissions::from_mode(0o600))?;
        let after=std::fs::symlink_metadata(path)?;
        ensure!(metadata.dev()==after.dev() && metadata.ino()==after.ino() && after.is_file() && after.nlink()==1 && after.uid()==metadata.uid() && after.mode()&0o077==0,"workflow state changed before initialization");
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.execute_batch("BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS workflow (
                id TEXT PRIMARY KEY, branch TEXT NOT NULL, pr INTEGER,
                checkpoint TEXT NOT NULL, owner TEXT, generation INTEGER NOT NULL DEFAULT 0,
                lease_until INTEGER NOT NULL DEFAULT 0, heartbeat_at INTEGER NOT NULL,
                progress_at INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                wall_ms INTEGER NOT NULL DEFAULT 0, model_calls INTEGER NOT NULL DEFAULT 0,
                tokens INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS command_job (
                workflow TEXT PRIMARY KEY, repository TEXT NOT NULL, target TEXT NOT NULL,
                until_milestone TEXT NOT NULL, provider TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS discord_workflow_binding (
                bot TEXT NOT NULL, owner TEXT NOT NULL, channel TEXT NOT NULL,
                workflow TEXT NOT NULL REFERENCES command_job(workflow), created_at INTEGER NOT NULL,
                PRIMARY KEY(bot,owner,channel,workflow));
            CREATE TABLE IF NOT EXISTS workflow_delivery_binding (
                bot TEXT NOT NULL, owner TEXT NOT NULL, channel TEXT NOT NULL,
                workflow TEXT NOT NULL, source TEXT NOT NULL, created_at INTEGER NOT NULL,
                PRIMARY KEY(bot,owner,channel,workflow));
            CREATE TABLE IF NOT EXISTS repository_delivery_default (
                repository TEXT PRIMARY KEY, bot TEXT NOT NULL, owner TEXT NOT NULL,
                channel TEXT NOT NULL, principal TEXT NOT NULL, updated_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS repository_delivery_route_event (
                id TEXT PRIMARY KEY, repository TEXT NOT NULL, principal TEXT NOT NULL,
                previous_routes TEXT NOT NULL, destination TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE TRIGGER IF NOT EXISTS discord_binding_delivery AFTER INSERT ON discord_workflow_binding BEGIN
                SELECT CASE WHEN EXISTS(SELECT 1 FROM workflow_progress_delivery d JOIN workflow_delivery_binding b ON b.workflow=d.workflow AND b.bot=d.bot AND b.owner=d.owner AND b.channel=d.channel WHERE d.workflow=NEW.workflow AND b.source='default' AND d.state='uncertain') THEN RAISE(ABORT,'delivery-uncertain-reconcile-before-rebind') END;
                DELETE FROM workflow_delivery_binding WHERE workflow=NEW.workflow AND source='default';
                INSERT OR IGNORE INTO workflow_delivery_binding VALUES(NEW.bot,NEW.owner,NEW.channel,NEW.workflow,'discord',NEW.created_at);
            END;
            INSERT OR IGNORE INTO workflow_delivery_binding SELECT bot,owner,channel,workflow,'discord',created_at FROM discord_workflow_binding;
            CREATE TABLE IF NOT EXISTS discord_delivery_route_event (
                id TEXT PRIMARY KEY, workflow TEXT NOT NULL,
                principal TEXT NOT NULL, previous_routes TEXT NOT NULL, destination TEXT NOT NULL,
                created_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS discord_command_ingress (
                request_id TEXT PRIMARY KEY REFERENCES command_request(request_id), origin TEXT NOT NULL,
                message_sha256 TEXT NOT NULL, response TEXT NOT NULL, state TEXT NOT NULL,
                created_at INTEGER NOT NULL, dispatched_at INTEGER, remote_message TEXT, confirmed_at INTEGER);
            CREATE TABLE IF NOT EXISTS discord_control_request (
                request_id TEXT PRIMARY KEY, principal TEXT NOT NULL, origin TEXT NOT NULL,
                message_sha256 TEXT NOT NULL, workflow TEXT NOT NULL REFERENCES command_job(workflow),
                response TEXT NOT NULL, state TEXT NOT NULL, created_at INTEGER NOT NULL,
                dispatched_at INTEGER, remote_message TEXT, confirmed_at INTEGER);
            CREATE TABLE IF NOT EXISTS discord_workflow_selection (
                bot TEXT NOT NULL, owner TEXT NOT NULL, channel TEXT NOT NULL,
                workflow TEXT NOT NULL REFERENCES command_job(workflow), message TEXT NOT NULL,
                PRIMARY KEY(bot,owner,channel));
            CREATE TABLE IF NOT EXISTS discord_control_frontier (
                bot TEXT NOT NULL, owner TEXT NOT NULL, workflow TEXT NOT NULL REFERENCES command_job(workflow),
                message TEXT NOT NULL, PRIMARY KEY(bot,owner,workflow));
            CREATE TABLE IF NOT EXISTS native_capacity_probe_cursor (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1), last_workflow TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS command_schedule (
                workflow TEXT PRIMARY KEY REFERENCES command_job(workflow),
                attempted_at INTEGER NOT NULL, eligible_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS workflow_native_session_owner (
                provider TEXT NOT NULL, native_session TEXT NOT NULL, workflow TEXT NOT NULL REFERENCES workflow(id),
                PRIMARY KEY(provider,native_session));
            CREATE TABLE IF NOT EXISTS workflow_builder_conversation (
                workflow TEXT NOT NULL REFERENCES workflow(id), provider TEXT NOT NULL, native_session TEXT NOT NULL,
                uncertain INTEGER NOT NULL, binding TEXT NOT NULL, updated_at INTEGER NOT NULL,
                PRIMARY KEY(workflow,provider), UNIQUE(provider,native_session));
            CREATE TABLE IF NOT EXISTS workflow_review_floor (
                workflow TEXT PRIMARY KEY REFERENCES command_job(workflow), after_seq INTEGER NOT NULL,
                request_id TEXT NOT NULL REFERENCES discord_control_request(request_id));
            CREATE TABLE IF NOT EXISTS workflow_owner_revision_fence (
                request_id TEXT PRIMARY KEY REFERENCES workflow_owner_revision(request_id),
                previous_generation INTEGER NOT NULL, next_generation INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS workflow_owner_revision (
                request_id TEXT PRIMARY KEY REFERENCES workflow_owner_turn(request_id), previous_contract TEXT NOT NULL,
                next_contract TEXT NOT NULL, binding TEXT NOT NULL, owner_message_sha256 TEXT NOT NULL,
                registration TEXT NOT NULL, activated_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS workflow_owner_turn (
                workflow TEXT NOT NULL REFERENCES workflow(id), request_id TEXT PRIMARY KEY REFERENCES workflow_owner_message(request_id),
                owner TEXT NOT NULL, lease_generation INTEGER NOT NULL, pause_revision INTEGER NOT NULL,
                binding TEXT NOT NULL, state TEXT NOT NULL, started_at INTEGER NOT NULL);
            CREATE UNIQUE INDEX IF NOT EXISTS one_active_owner_turn ON workflow_owner_turn(workflow) WHERE state IN ('claimed','uncertain');
            CREATE TABLE IF NOT EXISTS workflow_owner_message (
                request_id TEXT PRIMARY KEY REFERENCES discord_control_request(request_id),
                workflow TEXT NOT NULL REFERENCES command_job(workflow), body TEXT NOT NULL,
                state TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS workflow_owner_control (
                workflow TEXT PRIMARY KEY, revision INTEGER NOT NULL, paused INTEGER NOT NULL,
                principal TEXT NOT NULL, updated_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS workflow_owner_control_event (
                workflow TEXT NOT NULL, revision INTEGER NOT NULL, paused INTEGER NOT NULL,
                principal TEXT NOT NULL, at_ms INTEGER NOT NULL, PRIMARY KEY(workflow,revision));
            CREATE TABLE IF NOT EXISTS pr_ready_receipt (
                workflow TEXT NOT NULL REFERENCES workflow(id), binding TEXT NOT NULL, pr INTEGER NOT NULL,
                review_sha256 TEXT NOT NULL, published_at INTEGER NOT NULL, PRIMARY KEY(workflow,binding,pr));
            CREATE TABLE IF NOT EXISTS command_attempt (
                workflow TEXT PRIMARY KEY REFERENCES command_job(workflow), selected_at INTEGER NOT NULL,
                finished_at INTEGER, outcome TEXT NOT NULL, reason TEXT NOT NULL, eligible_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS command_resource_refusal (
                workflow TEXT PRIMARY KEY REFERENCES command_attempt(workflow), selected_at INTEGER NOT NULL,
                payload TEXT NOT NULL CHECK(length(payload)<=1024));
            CREATE TABLE IF NOT EXISTS command_lane_turn (
                repository TEXT PRIMARY KEY, yield_normal INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS command_client_intent (
                request_id TEXT PRIMARY KEY, principal TEXT NOT NULL, payload TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS command_request (
                request_id TEXT PRIMARY KEY, principal TEXT NOT NULL, payload TEXT NOT NULL,
                admission TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS scope_stage_response(workflow TEXT NOT NULL REFERENCES workflow(id),key TEXT NOT NULL,response TEXT NOT NULL,PRIMARY KEY(workflow,key));
            CREATE TABLE IF NOT EXISTS pr_readiness_dependencies(workflow TEXT PRIMARY KEY REFERENCES workflow(id),request_hash TEXT NOT NULL,base TEXT NOT NULL,evidence TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS issue_readiness_dependencies(repository TEXT NOT NULL,issue INTEGER NOT NULL,request_hash TEXT NOT NULL,base TEXT NOT NULL,kind TEXT NOT NULL,evidence TEXT NOT NULL,PRIMARY KEY(repository,issue));
            CREATE TABLE IF NOT EXISTS workflow_native_owner (
                workflow TEXT NOT NULL REFERENCES workflow(id), lease_generation INTEGER NOT NULL,
                audit_path TEXT NOT NULL, retirement_reason TEXT, retired_at INTEGER,
                attempted_at INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(workflow,lease_generation));
            CREATE TABLE IF NOT EXISTS owner_execution_retry (
                workflow TEXT PRIMARY KEY REFERENCES workflow(id), owner_revision INTEGER NOT NULL,
                generation INTEGER NOT NULL, binding TEXT NOT NULL, state TEXT NOT NULL,
                requested_at INTEGER NOT NULL, attempted_at INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS workflow_audit_generation (
                workflow TEXT PRIMARY KEY REFERENCES workflow(id), generation INTEGER NOT NULL,
                lease_generation INTEGER NOT NULL, recovery TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS publication_dispatch(operation TEXT PRIMARY KEY REFERENCES operation(id),attempt INTEGER NOT NULL,dispatched_at INTEGER NOT NULL,pr INTEGER);
            CREATE TABLE IF NOT EXISTS publication_scan_cursor(repository TEXT PRIMARY KEY,last_workflow TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS review_fragment (
                workflow TEXT NOT NULL REFERENCES workflow(id), audit_generation INTEGER NOT NULL,
                key TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(workflow,audit_generation,key));
            CREATE TABLE IF NOT EXISTS pending_publication(workflow TEXT PRIMARY KEY REFERENCES workflow(id),repository TEXT NOT NULL,body TEXT NOT NULL,updated_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS observation_reservation(workflow TEXT NOT NULL,generation INTEGER NOT NULL,reserved INTEGER NOT NULL,used INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(workflow,generation));
            CREATE TABLE IF NOT EXISTS observation_charge (
                workflow TEXT NOT NULL, receipt_id TEXT NOT NULL, day INTEGER NOT NULL, calls INTEGER NOT NULL, PRIMARY KEY(workflow,receipt_id));
            CREATE TABLE IF NOT EXISTS episode_action (
                workflow TEXT NOT NULL REFERENCES workflow(id), epoch TEXT NOT NULL, action TEXT NOT NULL,
                at_ms INTEGER NOT NULL, PRIMARY KEY(workflow,epoch,action));
            CREATE TABLE IF NOT EXISTS episode_dispatch (
                workflow TEXT NOT NULL, epoch TEXT NOT NULL, action TEXT NOT NULL,
                phase TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(workflow,epoch,action));
            INSERT OR IGNORE INTO episode_dispatch SELECT workflow,epoch,action,'uncertain_legacy','{}' FROM episode_action;
            CREATE TABLE IF NOT EXISTS fresh_review_origin (
                receipt TEXT PRIMARY KEY, workflow TEXT NOT NULL REFERENCES workflow(id), binding TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS imported_origin (
                receipt TEXT PRIMARY KEY, repository TEXT NOT NULL, pr INTEGER NOT NULL,
                source_head TEXT NOT NULL, candidate_head TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS adopted_pr (
                repository TEXT NOT NULL, pr INTEGER NOT NULL, head TEXT NOT NULL,
                record TEXT NOT NULL, first_seen INTEGER NOT NULL, observed_at INTEGER NOT NULL,
                PRIMARY KEY(repository,pr));
            CREATE TABLE IF NOT EXISTS adoption_event (
                seq INTEGER PRIMARY KEY AUTOINCREMENT, repository TEXT NOT NULL, pr INTEGER NOT NULL,
                head TEXT NOT NULL, at_ms INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS pr_alias (
                id TEXT PRIMARY KEY, workflow TEXT NOT NULL REFERENCES workflow(id));
            CREATE TABLE IF NOT EXISTS operation (
                id TEXT PRIMARY KEY, workflow TEXT NOT NULL REFERENCES workflow(id),
                kind TEXT NOT NULL, binding TEXT NOT NULL, receipt TEXT, created_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS merge_mutation_receipt (
                operation TEXT PRIMARY KEY REFERENCES operation(id), receipt TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS push_dispatch_destination (
                operation TEXT PRIMARY KEY REFERENCES operation(id), destination TEXT NOT NULL, reference TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS merge_allowance_dispatch (
                operation TEXT PRIMARY KEY REFERENCES operation(id), repository TEXT NOT NULL,
                pr INTEGER NOT NULL, pr_node_id TEXT NOT NULL, head TEXT NOT NULL,
                generation INTEGER NOT NULL, reserved_at_ms INTEGER NOT NULL,
                dispatched_at_ms INTEGER, merged_at_ms INTEGER, resolution TEXT,
                state TEXT NOT NULL CHECK(state IN ('reserved','dispatched','confirmed','released')));
            CREATE TABLE IF NOT EXISTS merge_transport_response (
                operation TEXT PRIMARY KEY REFERENCES merge_allowance_dispatch(operation),
                response TEXT NOT NULL, observed_at_ms INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS merge_private_marker (
                operation TEXT PRIMARY KEY REFERENCES merge_allowance_dispatch(operation),
                protocol INTEGER NOT NULL CHECK(protocol=1), nonce TEXT NOT NULL UNIQUE);
            CREATE UNIQUE INDEX IF NOT EXISTS one_active_merge_per_pr
                ON merge_allowance_dispatch(repository,pr) WHERE state<>'released';
            CREATE UNIQUE INDEX IF NOT EXISTS one_active_merge_per_node
                ON merge_allowance_dispatch(repository,pr_node_id) WHERE state<>'released';
            CREATE TABLE IF NOT EXISTS integration_review_floor (
                workflow TEXT PRIMARY KEY REFERENCES workflow(id), after_seq INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS main_update_carry (
                workflow TEXT NOT NULL REFERENCES workflow(id), reviewed_head TEXT NOT NULL,
                main TEXT NOT NULL, reviewed_base TEXT NOT NULL, origin_head TEXT NOT NULL,
                updated_head TEXT, requested_at INTEGER NOT NULL, carried_at INTEGER,
                PRIMARY KEY(workflow, reviewed_head));
            CREATE TABLE IF NOT EXISTS integration_recovery (
                workflow TEXT PRIMARY KEY REFERENCES workflow(id),binding TEXT NOT NULL,base TEXT NOT NULL,
                fingerprint TEXT NOT NULL,kind TEXT NOT NULL,attempts INTEGER NOT NULL,next_at INTEGER NOT NULL,original TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS review (
                workflow TEXT NOT NULL REFERENCES workflow(id), reviewer TEXT NOT NULL,
                binding TEXT NOT NULL, approved INTEGER NOT NULL, evidence TEXT NOT NULL,
                PRIMARY KEY(workflow, reviewer, binding));
            CREATE TABLE IF NOT EXISTS resource_charge (
                workflow TEXT NOT NULL REFERENCES workflow(id), id TEXT NOT NULL,
                wall_ms INTEGER NOT NULL, model_calls INTEGER NOT NULL, tokens INTEGER NOT NULL,
                PRIMARY KEY(workflow, id));
            CREATE TABLE IF NOT EXISTS bounded_attempt (
                workflow TEXT NOT NULL REFERENCES workflow(id), purpose TEXT NOT NULL, binding TEXT NOT NULL,
                attempts INTEGER NOT NULL, PRIMARY KEY(workflow, purpose, binding));
            CREATE TABLE IF NOT EXISTS episode_state (
                workflow TEXT PRIMARY KEY REFERENCES workflow(id), state TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS episode_observation (
                workflow TEXT NOT NULL REFERENCES workflow(id), receipt TEXT NOT NULL,
                observation TEXT NOT NULL, decision TEXT NOT NULL,
                PRIMARY KEY(workflow,receipt));
            CREATE TABLE IF NOT EXISTS workflow_event (
                seq INTEGER PRIMARY KEY AUTOINCREMENT, workflow TEXT NOT NULL REFERENCES workflow(id),
                generation INTEGER NOT NULL, kind TEXT NOT NULL, payload TEXT NOT NULL, at_ms INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS workflow_progress_delivery (
                workflow TEXT NOT NULL, bot TEXT NOT NULL, owner TEXT NOT NULL, channel TEXT NOT NULL,
                sequence INTEGER NOT NULL, nonce TEXT NOT NULL, content TEXT NOT NULL,
                state TEXT NOT NULL, dispatched_at INTEGER NOT NULL, message TEXT,
                confirmed_at INTEGER, PRIMARY KEY(workflow,bot,owner,channel,sequence));
            CREATE TABLE IF NOT EXISTS workflow_progress_status (
                workflow TEXT NOT NULL, bot TEXT NOT NULL, owner TEXT NOT NULL, channel TEXT NOT NULL,
                message TEXT NOT NULL, edited_at INTEGER NOT NULL, PRIMARY KEY(workflow,bot,owner,channel));
            CREATE TABLE IF NOT EXISTS workflow_progress_edit (
                workflow TEXT NOT NULL, bot TEXT NOT NULL, owner TEXT NOT NULL, channel TEXT NOT NULL,
                sequence INTEGER NOT NULL, message TEXT NOT NULL, PRIMARY KEY(workflow,bot,owner,channel,sequence));
            CREATE TABLE IF NOT EXISTS workflow_progress_resend (
                request_id TEXT PRIMARY KEY, workflow TEXT NOT NULL, sequence INTEGER NOT NULL,
                principal TEXT NOT NULL, superseded_marker TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS workflow_progress_retry (
                workflow TEXT NOT NULL, bot TEXT NOT NULL, owner TEXT NOT NULL, channel TEXT NOT NULL,
                sequence INTEGER NOT NULL, attempts INTEGER NOT NULL, eligible_at INTEGER NOT NULL,
                PRIMARY KEY(workflow,bot,owner,channel,sequence));
            CREATE TABLE IF NOT EXISTS workflow_progress_state (
                workflow TEXT PRIMARY KEY, sequence INTEGER NOT NULL, fingerprint TEXT NOT NULL,
                terminal INTEGER NOT NULL, payload TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS workflow_progress_event (
                workflow TEXT NOT NULL, sequence INTEGER NOT NULL, payload TEXT NOT NULL,
                created_at INTEGER NOT NULL, delivery_state TEXT NOT NULL DEFAULT 'queued',
                PRIMARY KEY(workflow,sequence));
            COMMIT;")?;
        discord_request_schema::initialize(&conn)?;
        activity::initialize(&conn)?;
        runtime_events::initialize(&conn)?;
        conn.execute_batch(owner_checkout_recovery::SCHEMA)?;
        conn.execute_batch(command_fairness::SCHEMA)?;
        conn.execute_batch(attempt_cap::SCHEMA)?;
        Ok(Self { conn })
    }

    pub fn issue_fresh_review_origin(
        &mut self,
        lease: &Lease,
        binding: &Binding,
        now: i64,
    ) -> Result<String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx, lease, binding, now)?;
        let receipt = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO fresh_review_origin VALUES(?1,?2,?3,?4)",
            params![
                receipt,
                lease.workflow,
                serde_json::to_string(binding)?,
                now
            ],
        )?;
        event(
            &tx,
            &lease.workflow,
            lease.generation,
            "fresh_review_authorized",
            &receipt,
            now,
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    pub fn verify_fresh_review_origin(
        &self,
        workflow: &str,
        binding: &Binding,
        receipt: &str,
    ) -> Result<bool> {
        let Some(current) = self.snapshot(workflow)? else {
            return Ok(false);
        };
        if current.checkpoint.binding != *binding {
            return Ok(false);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM fresh_review_origin WHERE receipt=?1 AND workflow=?2 AND binding=?3",
                params![receipt, workflow, serde_json::to_string(binding)?],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn issue_imported_origin(
        &mut self,
        repository: &str,
        pr: u64,
        source_head: &str,
        candidate_head: &str,
        now: i64,
    ) -> Result<String> {
        ensure!(!candidate_head.is_empty(), "candidate head required");
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owned: Option<String> = tx
            .query_row(
                "SELECT head FROM adopted_pr WHERE repository=?1 AND pr=?2",
                params![repository, pr],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(
            owned.as_deref() == Some(source_head),
            "candidate lacks current trusted adoption ownership"
        );
        let receipt = uuid::Uuid::new_v4().to_string();
        tx.execute("INSERT INTO imported_origin(receipt,repository,pr,source_head,candidate_head,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![receipt,repository,pr,source_head,candidate_head,now])?;
        tx.commit()?;
        Ok(receipt)
    }

    pub fn verify_imported_origin(
        &self,
        repository: &str,
        pr: u64,
        source_head: &str,
        candidate_head: &str,
        receipt: &str,
    ) -> Result<bool> {
        Ok(self.conn.query_row("SELECT 1 FROM imported_origin o JOIN adopted_pr a ON a.repository=o.repository AND a.pr=o.pr
            WHERE o.receipt=?1 AND o.repository=?2 AND o.pr=?3 AND o.source_head=?4 AND o.candidate_head=?5
            AND (a.head=o.source_head OR a.head=o.candidate_head)", params![receipt,repository,pr,source_head,candidate_head], |_|Ok(())).optional()?.is_some())
    }

    /// Ownership observation is separate from execution and approvals. A new
    /// remote commit updates its head without resetting a live worker's lease.
    pub fn observe_adoption(
        &mut self,
        repository: &str,
        pr: u64,
        head: &str,
        record: &str,
        now: i64,
    ) -> Result<bool> {
        ensure!(
            !repository.is_empty() && pr > 0 && !head.is_empty(),
            "adoption identity required"
        );
        ensure!(record.len() <= 128 * 1024, "adoption record too large");
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<String> = tx
            .query_row(
                "SELECT head FROM adopted_pr WHERE repository=?1 AND pr=?2",
                params![repository, pr],
                |r| r.get(0),
            )
            .optional()?;
        let changed = old.as_deref() != Some(head);
        tx.execute("INSERT INTO adopted_pr(repository,pr,head,record,first_seen,observed_at) VALUES(?1,?2,?3,?4,?5,?5)
            ON CONFLICT(repository,pr) DO UPDATE SET head=excluded.head,record=excluded.record,observed_at=excluded.observed_at",
            params![repository,pr,head,record,now])?;
        if changed {
            tx.execute(
                "INSERT INTO adoption_event(repository,pr,head,at_ms) VALUES(?1,?2,?3,?4)",
                params![repository, pr, head, now],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn adopted_pr(&self, repository: &str, pr: u64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT record FROM adopted_pr WHERE repository=?1 AND pr=?2",
                params![repository, pr],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Register authorized ownership only. Existing registration is not reset
    /// by restart/adoption and never manufactures an approval.
    pub fn register(
        &mut self,
        workflow: &str,
        branch: &str,
        binding: Binding,
        now_ms: i64,
    ) -> Result<bool> {
        binding.validate()?;
        ensure!(
            !workflow.is_empty() && !branch.is_empty(),
            "identity and branch required"
        );
        let checkpoint = Checkpoint {
            stage: Stage::Intake,
            binding,
            evidence: vec![],
            next: NextAction {
                reason: "registered".into(),
                action: "scope".into(),
                eligible_at_ms: now_ms,
            },
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = tx.execute(
            "INSERT INTO workflow(id, branch, checkpoint, heartbeat_at, progress_at)
            VALUES (?1,?2,?3,?4,?4) ON CONFLICT(id) DO NOTHING",
            params![
                workflow,
                branch,
                serde_json::to_string(&checkpoint)?,
                now_ms
            ],
        )? == 1;
        if inserted {
            event(&tx, workflow, 0, "registered", branch, now_ms)?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Free reconciliation preserves command holds and merge ceilings. A
    /// verifier-infrastructure inspection cannot admit models or mutations.
    /// Eligibility and ownership are checked atomically with the new lease.
    pub fn claim_reconciliation(&mut self, workflow: &str, owner: &str, now_ms: i64, ttl_ms: i64) -> Result<Option<Lease>> {
        self.claim_inner(workflow, owner, now_ms, ttl_ms, ClaimPurpose::MergeReconciliation, None, None)
    }

    /// Productive workers cannot restart command holds or spend models on work
    /// awaiting free reconciliation. A stale preview cannot authorize a claim.
    pub fn claim_productive(&mut self, workflow: &str, owner: &str, now_ms: i64, ttl_ms: i64) -> Result<Option<Lease>> {
        self.claim_inner(workflow, owner, now_ms, ttl_ms, ClaimPurpose::Productive, None, None)
    }

    /// A changed input binding may re-enter ordinary admission. Checking the
    /// current checkpoint and that binding shares the claim transaction.
    pub(crate) fn claim_productive_for_binding(&mut self, workflow:&str, owner:&str,
        now_ms:i64, ttl_ms:i64, binding:&Binding)->Result<Option<Lease>> {
        binding.validate()?;
        self.claim_inner(workflow,owner,now_ms,ttl_ms,ClaimPurpose::Productive,Some(binding),None)
    }

    pub(crate) fn claim_productive_recovering_custody(&mut self, workflow:&str, owner:&str,
        now:i64, ttl:i64, binding:&Binding, root:&Path,
        validate:fn(&Path,&[NativeScopeCustody])->Result<()>)->Result<Option<Lease>> {
        binding.validate()?;
        self.claim_inner(workflow,owner,now,ttl,ClaimPurpose::Productive,Some(binding),Some((root,validate)))
    }

    pub fn claim(
        &mut self,
        workflow: &str,
        owner: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<Option<Lease>> {
        self.claim_inner(workflow, owner, now_ms, ttl_ms, ClaimPurpose::General, None, None)
    }

    fn claim_inner(&mut self, workflow: &str, owner: &str, now_ms: i64, ttl_ms: i64, purpose: ClaimPurpose, binding:Option<&Binding>, custody:Option<qualification_recovery::CustodyCheck<'_>>) -> Result<Option<Lease>> {
        ensure!(
            !owner.is_empty() && ttl_ms > 0,
            "owner and positive lease ttl required"
        );
        let until = now_ms.checked_add(ttl_ms).context("lease overflow")?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, i64, i64)> = tx
            .query_row(
                "SELECT checkpoint, lease_until, generation FROM workflow WHERE id=?1",
                [workflow],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((raw, leased, generation)) = row else {
            bail!("unknown workflow");
        };
        let mut cp: Checkpoint = serde_json::from_str(&raw)?;
        let qualification_inspection=purpose==ClaimPurpose::MergeReconciliation
            && (qualification_recovery::infrastructure_hold(&cp) || verifier_custody::original_hold_matches(&tx,workflow,&cp)?);
        if purpose==ClaimPurpose::MergeReconciliation && cp.stage==Stage::Scope
            && cp.next.reason=="acceptance_verifier_evidence_unknown" && !qualification_inspection {return Ok(None);}
        let awaiting_input=awaits_initial_input(&cp);
        let escalation=purpose==ClaimPurpose::Productive && acceptance_escalation::eligible(&tx,workflow,&cp)?;
        if escalation {
            let observed=baseline_native_custody(&tx,workflow)?;
            if !observed.is_empty() {
                let Some((root,validate))=custody else {return Ok(None)};
                if validate(root,&observed).is_err() {return Ok(None)}
            }
        }
        let requires_recovery=purpose==ClaimPurpose::Productive && awaiting_input && !escalation
            && binding.is_none_or(|binding|binding==&cp.binding);
        // Pending owner cleanup owns this generation until checked retirement
        // settles the retry. Even free recovery must not fence that intent.
        if cp.stage == Stage::Held && cp.next.reason == "owner_execution_retry_pending" {
            return Ok(None);
        }
        if purpose == ClaimPurpose::Productive && target_fence::fenced(&tx,workflow)? {return Ok(None);}
        // #2467: no productive claim past the attempt or spend cap, after a
        // give-up, or while the global daily model budget is spent. Merge
        // reconciliation and finalize claim with their own purpose.
        if purpose == ClaimPurpose::Productive && leased <= now_ms
            && attempt_cap::productive_claim_refused(&tx,workflow,&cp,now_ms,attempt_cap::Caps::configured())? {return Ok(None);}
        if purpose != ClaimPurpose::General {
            if owner_control::read(&tx,workflow)?.is_some_and(|c|c.paused) {return Ok(None);}
            let policy: Option<String> = tx.query_row("SELECT until_milestone FROM command_job WHERE workflow=?1", [workflow], |r| r.get(0)).optional()?;
            if let Some(policy) = policy {
                let until: submission::Milestone = serde_json::from_str(&policy)?;
                let pending_merge: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM operation o LEFT JOIN merge_allowance_dispatch d ON d.operation=o.id WHERE o.workflow=?1 AND o.kind=?2 AND (o.receipt IS NULL OR d.state='dispatched'))",
                    params![workflow, serde_json::to_string(&OperationKind::MergePr)?], |r| r.get(0))?;
                if cp.stage == Stage::Held || pending_merge
                    || (purpose == ClaimPurpose::Productive && matches!(cp.stage, Stage::AwaitChecks | Stage::Merge))
                    || (purpose == ClaimPurpose::MergeReconciliation && !qualification_inspection && until == submission::Milestone::Pr) {
                    return Ok(None);
                }
            }
        }
        // #2574: with review moved to the nightly pass, a review park's
        // backoff no longer gates the free merge sweep (it still checks green).
        let review_park_released = purpose == ClaimPurpose::MergeReconciliation
            && crate::autoship_review::ReviewMode::nightly()
            && crate::autoship_review::review_park(cp.stage == Stage::Review, &cp.next.reason);
        if leased > now_ms
            || (cp.next.eligible_at_ms > now_ms && !review_park_released)
            || matches!(cp.stage, Stage::Merged | Stage::Retired)
        {
            return Ok(None);
        }
        if qualification_inspection {
            let last:Option<i64>=tx.query_row("SELECT MAX(at_ms) FROM workflow_event WHERE workflow=?1 AND kind='qualification_recovery_claimed'
                AND json_extract(payload,'$.binding.head')=?2 AND json_extract(payload,'$.binding.contract')=?3 AND json_extract(payload,'$.binding.evidence_hash')=?4",
                params![workflow,cp.binding.head,cp.binding.contract,cp.binding.evidence_hash],|row|row.get(0))?;
            if last.is_some_and(|at|now_ms<at.saturating_add(300_000))
                || qualification_recovery::pending_mutation(&tx,workflow)?
                || baseline_native_custody(&tx,workflow).is_err() {return Ok(None);}
        }
        if requires_recovery {
            let Some(check)=custody else {return Ok(None)};
            if !qualification_recovery::recovered(&tx,workflow,generation,&cp,check)? {return Ok(None);}
            cp.stage=Stage::Reconcile;
            cp.next=NextAction {reason:"original_native_custody_recovered".into(),action:"requalify_original".into(),eligible_at_ms:now_ms};
            tx.execute("UPDATE workflow SET checkpoint=?2 WHERE id=?1",params![workflow,serde_json::to_string(&cp)?])?;
            event(&tx,workflow,generation,"original_native_custody_recovered",&serde_json::json!({"descriptor_generation":generation}).to_string(),now_ms)?;
        }
        if purpose==ClaimPurpose::Productive && !family_budget::wait::prepare_productive_claim(&tx,workflow,generation,&mut cp,now_ms)? {tx.commit()?;return Ok(None);}
        if purpose==ClaimPurpose::Productive && owner_control::dispatch_resume_blocked(&tx,workflow)? {return Ok(None);}
        let generation = generation.checked_add(1).context("generation overflow")?;
        tx.execute("UPDATE workflow SET owner=?2,generation=?3,lease_until=?4,heartbeat_at=?5,attempts=attempts+?6 WHERE id=?1",
            params![workflow, owner, generation, until, now_ms,i64::from(!qualification_inspection)])?;
        if qualification_inspection {event(&tx,workflow,generation,"qualification_recovery_claimed",&serde_json::to_string(&cp)?,now_ms)?;}
        event(&tx, workflow, generation, "claimed", owner, now_ms)?;
        if purpose==ClaimPurpose::Productive {
            event(&tx,workflow,generation,"productive_claimed","",now_ms)?;
            owner_control::consume_dispatch_resume(&tx,workflow,generation,now_ms)?;
        }
        tx.commit()?;
        Ok(Some(Lease {
            workflow: workflow.into(),
            owner: owner.into(),
            generation,
        }))
    }

    pub fn heartbeat(&mut self, lease: &Lease, now_ms: i64, ttl_ms: i64) -> Result<()> {
        ensure!(ttl_ms > 0, "positive lease ttl required");
        let until = now_ms.checked_add(ttl_ms).context("lease overflow")?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now_ms)?;
        tx.execute(
            "UPDATE workflow SET heartbeat_at=?2,lease_until=?3 WHERE id=?1",
            params![lease.workflow, now_ms, until],
        )?;
        // Heartbeat is intentionally not useful progress.
        tx.commit()?;
        Ok(())
    }

    /// Keepalive/repeated identical checkpoints do not move progress_at.
    /// Evidence and state changes are recorded; caller determines semantic
    /// progress from executable receipts rather than model claims.
    pub fn checkpoint(
        &mut self,
        lease: &Lease,
        checkpoint: &Checkpoint,
        now_ms: i64,
    ) -> Result<()> {
        self.checkpoint_with_custody_cause(lease,checkpoint,now_ms,None,None)
    }

    pub(crate) fn checkpoint_native_custody_hold(&mut self,lease:&Lease,checkpoint:&Checkpoint,now:i64,physical:bool)->Result<()> {
        self.checkpoint_with_custody_cause(lease,checkpoint,now,Some(CustodyHold {physical,plan:None,semantic_source:None,setup:None,setup_candidate:None}),None)
    }

    pub(crate) fn checkpoint_verifier_recovery_hold(&mut self,lease:&Lease,checkpoint:&Checkpoint,now:i64,physical:bool,plan:Option<&str>)->Result<()> {
        self.checkpoint_with_custody_cause(lease,checkpoint,now,Some(CustodyHold {physical,plan,semantic_source:None,setup:None,setup_candidate:None}),None)
    }

    pub(crate) fn checkpoint_with_execution_context(&mut self,lease:&Lease,checkpoint:&Checkpoint,context:&RecoveryContext,now:i64)->Result<()> {
        self.checkpoint_with_custody_cause(lease,checkpoint,now,None,Some(context))
    }

    fn checkpoint_with_custody_cause(&mut self,lease:&Lease,checkpoint:&Checkpoint,now_ms:i64,cause:Option<CustodyHold<'_>>,context:Option<&RecoveryContext>)->Result<()> {
        checkpoint.binding.validate()?;
        ensure!(
            !checkpoint.next.reason.is_empty() && !checkpoint.next.action.is_empty(),
            "next action and reason required"
        );
        let mut checkpoint = checkpoint.clone();
        checkpoint.evidence.sort();
        checkpoint.evidence.dedup();
        ensure!(
            checkpoint.evidence.len() <= 128,
            "checkpoint evidence must be compact references"
        );
        let raw = serde_json::to_string(&checkpoint)?;
        ensure!(
            raw.len() <= 32 * 1024,
            "checkpoint exceeds bounded controller context"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now_ms)?;
        let previous: String = tx.query_row(
            "SELECT checkpoint FROM workflow WHERE id=?1",
            [&lease.workflow],
            |r| r.get(0),
        )?;
        let prior:Checkpoint=serde_json::from_str(&previous)?;
        if qualification_recovery::waiting_semantic_source(&tx,&lease.workflow,lease.generation,&prior)?.is_some()
            && !matches!(checkpoint.stage,Stage::Merged|Stage::Retired) {
            ensure!(checkpoint==prior && !cause.as_ref().is_some_and(|cause|cause.physical || cause.plan.is_some()),
                "original semantic source must be restored before changing this hold");
        }
        if let Some(key)=cause.as_ref().and_then(|cause|cause.semantic_source) {
            qualification_recovery::record_source_unavailable(&tx,lease,&serde_json::from_str(&previous)?,&checkpoint,key,cause.as_ref().and_then(|cause|cause.setup),cause.as_ref().and_then(|cause|cause.setup_candidate),now_ms)?;
        }
        if previous != raw {
            let previous: Checkpoint = serde_json::from_str(&previous)?;
            let meaningful = previous.stage != checkpoint.stage
                || previous.binding != checkpoint.binding
                || previous.evidence != checkpoint.evidence;
            tx.execute("UPDATE workflow SET checkpoint=?2,progress_at=CASE WHEN ?4 THEN ?3 ELSE progress_at END WHERE id=?1", params![lease.workflow,raw,now_ms,meaningful])?;
            event(
                &tx,
                &lease.workflow,
                lease.generation,
                "checkpoint",
                &raw,
                now_ms,
            )?;
        }
        if matches!(checkpoint.stage,Stage::Merged|Stage::Retired) {
            tx.execute("UPDATE workflow_native_owner SET retirement_reason=COALESCE(retirement_reason,'terminal_workflow') WHERE workflow=?1 AND retired_at IS NULL",[&lease.workflow])?;
        }
        if let Some(cause)=cause {
            qualification_recovery::record(&tx,lease,&checkpoint,cause.physical,now_ms)?;
            verifier_custody::hold(&tx,lease,&checkpoint,cause.plan,now_ms)?;
        }
        if let Some(context)=context {qualification_schedule::record_context(&tx,lease,&checkpoint,context,now_ms)?;}
        tx.commit()?;
        Ok(())
    }

    pub fn release(&mut self, lease: &Lease, now_ms: i64) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now_ms)?;
        idle_recovery::require_dispatch(&tx,&lease.workflow)?;
        retry_recovery::finish(&tx,lease,now_ms)?;
        tx.execute(
            "UPDATE workflow SET owner=NULL,lease_until=0 WHERE id=?1",
            [&lease.workflow],
        )?;
        event(
            &tx,
            &lease.workflow,
            lease.generation,
            "released",
            "",
            now_ms,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Must be durably committed BEFORE invoking GitHub. A previously returned
    /// pending intent is not permission to blindly repeat its side effect.
    pub fn begin_operation(
        &mut self,
        lease: &Lease,
        kind: OperationKind,
        binding: &Binding,
        now_ms: i64,
    ) -> Result<Operation> {
        let binding_json = serde_json::to_string(binding)?;
        let kind_json = serde_json::to_string(&kind)?;
        let identity = if kind == OperationKind::CreatePr {
            // Publication identity outlives a changed head/contract. Recovery
            // must find the first remote create, not mint a second PR.
            serde_json::to_vec(&(&lease.workflow, &kind))?
        } else {
            serde_json::to_vec(&(&lease.workflow, &kind, binding))?
        };
        let id = format!("{:x}", Sha256::digest(identity));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx, lease, binding, now_ms)?;
        owner_control::require_dispatch(&tx,&lease.workflow)?;
        family_budget::control::require_dispatch(&tx,lease)?;
        qualification_recovery::require_mutation_allowed(&tx,&lease.workflow)?;
        let inserted=tx.execute("INSERT INTO operation(id,workflow,kind,binding,created_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id) DO NOTHING",
            params![id,lease.workflow,kind_json,binding_json,now_ms])?;
        if inserted==1 && kind==OperationKind::MergePr {
            event(&tx,&lease.workflow,lease.generation,"merge_intent_created_v1",&id,now_ms)?;
        }
        let (receipt, recorded_binding): (Option<String>, String) = tx.query_row(
            "SELECT receipt,binding FROM operation WHERE id=?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.commit()?;
        Ok(Operation {
            id,
            workflow: lease.workflow.clone(),
            kind,
            binding: serde_json::from_str(&recorded_binding)?,
            receipt,
        })
    }

    /// A current-protocol intent denied before dispatch is not an unknown
    /// remote effect. Keep its audit history, but allow a future fresh intent.
    /// Legacy intents without protocol provenance remain untouched.
    pub(crate) fn cancel_unused_merge(&mut self,lease:&Lease,operation:&Operation,now:i64)->Result<bool> {
        ensure!(operation.kind==OperationKind::MergePr && operation.workflow==lease.workflow,"merge intent ownership changed");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,&operation.binding,now)?;
        let known:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM workflow_event WHERE workflow=?1 AND kind='merge_intent_created_v1' AND payload=?2)",
            params![lease.workflow,operation.id],|row|row.get(0))?;
        let dispatched:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM merge_allowance_dispatch WHERE operation=?1)
            OR EXISTS(SELECT 1 FROM merge_transport_response WHERE operation=?1)
            OR EXISTS(SELECT 1 FROM merge_mutation_receipt WHERE operation=?1)",[&operation.id],|row|row.get(0))?;
        if !known || dispatched {return Ok(false);}
        let removed=tx.execute("DELETE FROM operation WHERE id=?1 AND workflow=?2 AND binding=?3 AND receipt IS NULL",
            params![operation.id,lease.workflow,serde_json::to_string(&operation.binding)?])?;
        if removed==1 {event(&tx,&lease.workflow,lease.generation,"merge_intent_cancelled_before_dispatch",&operation.id,now)?;}
        tx.commit()?;Ok(removed==1)
    }

    /// Complete after observing the remote result (including reconciliation).
    /// Existing receipt cannot be rewritten, even by a later valid lease.
    /// Accepted mutation response is distinct from observing somebody's merge.
    /// An uncertain/lost response must never be invented during reconciliation.
    pub fn record_merge_mutation(
        &mut self,
        lease: &Lease,
        operation: &str,
        receipt: &serde_json::Value,
        now: i64,
    ) -> Result<()> {
        let raw = serde_json::to_string(receipt)?;
        ensure!(raw.len() <= 16 * 1024, "merge mutation receipt too large");
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now)?;
        let (kind, binding, completed): (String, String, Option<String>) = tx.query_row(
            "SELECT kind,binding,receipt FROM operation WHERE id=?1 AND workflow=?2",
            params![operation, lease.workflow],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let binding: Binding = serde_json::from_str(&binding)?;
        require_binding(&tx, lease, &binding, now)?;
        ensure!(
            serde_json::from_str::<OperationKind>(&kind)? == OperationKind::MergePr,
            "mutation receipt requires merge operation"
        );
        merge_allowance::validate_merge_receipt_identity(&tx, operation, receipt)?;
        ensure!(
            receipt["expected_head"].as_str() == Some(binding.head.as_str()),
            "mutation response identity differs from intent"
        );
        let pr: Option<u64> = tx.query_row(
            "SELECT pr FROM workflow WHERE id=?1",
            [&lease.workflow],
            |r| r.get(0),
        )?;
        ensure!(
            pr.is_some() && receipt["pr_number"].as_u64() == pr,
            "mutation response PR differs from workflow"
        );
        for field in ["pr_node_id", "merge_commit", "merged_by"] {
            ensure!(
                receipt[field]
                    .as_str()
                    .is_some_and(|v| !v.trim().is_empty()),
                "mutation response missing {field}"
            );
        }
        let prior: Option<String> = tx
            .query_row(
                "SELECT receipt FROM merge_mutation_receipt WHERE operation=?1",
                [operation],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(prior) = prior {
            merge_allowance::validate_merge_receipt_equivalence(&tx,operation,&serde_json::from_str(&prior)?,receipt)?;
        } else {
            ensure!(
                completed.is_none(),
                "cannot attribute an already-reconciled merge retroactively"
            );
            tx.execute(
                "INSERT INTO merge_mutation_receipt VALUES(?1,?2)",
                params![operation, raw],
            )?;
            event(
                &tx,
                &lease.workflow,
                lease.generation,
                "merge_mutation_accepted",
                &serde_json::json!({"operation":operation,"receipt":receipt}).to_string(),
                now,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn has_merge_mutation(&self, operation: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_mutation_receipt WHERE operation=?1)",
            [operation],
            |r| r.get(0),
        )?)
    }

    pub fn complete_operation(
        &mut self,
        lease: &Lease,
        id: &str,
        receipt: &str,
        now_ms: i64,
    ) -> Result<()> {
        ensure!(!receipt.is_empty(), "remote receipt required");
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now_ms)?;
        let prior: Option<String> = tx.query_row(
            "SELECT receipt FROM operation WHERE id=?1 AND workflow=?2",
            params![id, lease.workflow],
            |r| r.get(0),
        )?;
        ensure!(
            prior.as_deref().is_none_or(|s| s == receipt),
            "operation receipt conflict"
        );
        tx.execute(
            "UPDATE operation SET receipt=?2 WHERE id=?1",
            params![id, receipt],
        )?;
        if prior.is_none() {
            event(
                &tx,
                &lease.workflow,
                lease.generation,
                "operation_completed",
                id,
                now_ms,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Record the observed PR identity after create/reconcile. Never inferred
    /// from model output. Once attached, changing the PR requires a new workflow.
    pub fn attach_pr(&mut self, lease: &Lease, pr: u64, now_ms: i64) -> Result<()> {
        ensure!(pr > 0, "positive PR number required");
        let pr = i64::try_from(pr)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now_ms)?;
        let prior: Option<i64> = tx.query_row(
            "SELECT pr FROM workflow WHERE id=?1",
            [&lease.workflow],
            |r| r.get(0),
        )?;
        ensure!(
            prior.is_none_or(|n| n == pr),
            "workflow already bound to a different PR"
        );
        tx.execute(
            "UPDATE workflow SET pr=?2 WHERE id=?1",
            params![lease.workflow, pr],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically attach a remote PR and its canonical alias. The issue-build
    /// workflow keeps its identity; a later resume resolves the same row. Other
    /// PRs for that issue can own independent PR-keyed workflows.
    pub fn attach_pr_in_repo(
        &mut self,
        lease: &Lease,
        repo: &str,
        pr: u64,
        now_ms: i64,
    ) -> Result<()> {
        let alias = pr_workflow_id(repo, pr)?;
        let pr = i64::try_from(pr)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now_ms)?;
        let submitted_alias: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM command_job WHERE workflow=?1)", [&alias], |row| row.get(0))?;
        ensure!(alias == lease.workflow || !submitted_alias, "submission-alias-conflict");

        let prior: Option<i64> = tx.query_row(
            "SELECT pr FROM workflow WHERE id=?1",
            [&lease.workflow],
            |r| r.get(0),
        )?;
        ensure!(
            prior.is_none_or(|p| p == pr),
            "workflow already bound to a different PR"
        );
        let owner: Option<String> = tx
            .query_row("SELECT workflow FROM pr_alias WHERE id=?1", [&alias], |r| {
                r.get(0)
            })
            .optional()?;
        ensure!(
            owner.as_deref().is_none_or(|id| id == lease.workflow),
            "PR alias owned by another workflow"
        );
        tx.execute(
            "INSERT INTO pr_alias(id,workflow) VALUES(?1,?2) ON CONFLICT(id) DO NOTHING",
            params![alias, lease.workflow],
        )?;
        tx.execute(
            "UPDATE workflow SET pr=?2 WHERE id=?1",
            params![lease.workflow, pr],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn resolve_pr(&self, repo: &str, pr: u64) -> Result<Option<String>> {
        let alias = pr_workflow_id(repo, pr)?;
        Ok(self
            .conn
            .query_row("SELECT workflow FROM pr_alias WHERE id=?1", [alias], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Immutable per reviewer/head/contract. Corrections require a new contract
    /// version or reviewer decision identity; a contradictory write is an error.
    /// Completed evidence groups are not approvals. Keep them separate from the
    /// review index; interrupted audit generations cannot lend them authority.
    pub fn review_fragment(&mut self, lease: &Lease, binding: &Binding, key: &str, now: i64) -> Result<Option<String>> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,binding,now)?;
        if owner_inbox::pending(&tx,&lease.workflow)?>0 {return Ok(None);}
        let generation:i64=tx.query_row("SELECT generation FROM workflow_audit_generation WHERE workflow=?1",[&lease.workflow],|r|r.get(0)).optional()?.unwrap_or(0);
        let value=tx.query_row("SELECT payload FROM review_fragment WHERE workflow=?1 AND audit_generation=?2 AND key=?3",
            params![lease.workflow,generation,key],|r|r.get(0)).optional()?;
        tx.commit()?;
        Ok(value)
    }
    pub fn record_review_fragment(&mut self, lease: &Lease, binding: &Binding, key: &str, payload: &str, now: i64) -> Result<()> {
        ensure!(key.len()==64 && key.bytes().all(|b|b.is_ascii_hexdigit()),"invalid review fragment key");
        ensure!(!payload.is_empty() && payload.len()<=8*1024*1024,"review fragment exceeds storage bound");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,binding,now)?;
        let generation:i64=tx.query_row("SELECT generation FROM workflow_audit_generation WHERE workflow=?1",[&lease.workflow],|r|r.get(0)).optional()?.unwrap_or(0);
        let prior:Option<String>=tx.query_row("SELECT payload FROM review_fragment WHERE workflow=?1 AND audit_generation=?2 AND key=?3",
            params![lease.workflow,generation,key],|r|r.get(0)).optional()?;
        if let Some(prior)=prior { ensure!(prior==payload,"immutable review fragment conflict"); }
        else {
            tx.execute("INSERT INTO review_fragment VALUES(?1,?2,?3,?4)",params![lease.workflow,generation,key,payload])?;
            event(&tx,&lease.workflow,lease.generation,"review_fragment_completed",&serde_json::json!({"key":key,"audit_generation":generation}).to_string(),now)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn record_review(&mut self, lease: &Lease, review: &Review, now_ms: i64) -> Result<()> {
        ensure!(
            !review.reviewer.is_empty() && !review.evidence.is_empty(),
            "review identity/evidence required"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx, lease, &review.binding, now_ms)?;
        let binding = serde_json::to_string(&review.binding)?;
        let prior: Option<(bool,String)> = tx.query_row("SELECT approved,evidence FROM review WHERE workflow=?1 AND reviewer=?2 AND binding=?3",
            params![lease.workflow,review.reviewer,binding],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        if let Some((approved, evidence)) = prior {
            ensure!(
                approved == review.approved && evidence == review.evidence,
                "immutable review conflict"
            );
        } else {
            tx.execute("INSERT INTO review(workflow,reviewer,binding,approved,evidence) VALUES(?1,?2,?3,?4,?5)",
                params![lease.workflow,review.reviewer,binding,review.approved,review.evidence])?;
            event(
                &tx,
                &lease.workflow,
                lease.generation,
                "review_recorded",
                &serde_json::to_string(review)?,
                now_ms,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns only records for the current binding; this is evidence, not a
    /// merge verdict. The caller must apply independence and adjudication rules.
    pub fn current_reviews(&self, workflow: &str) -> Result<Vec<Review>> {
        if self.pending_owner_messages(workflow)?>0 {return Ok(Vec::new());}
        let snapshot = self.snapshot(workflow)?.context("unknown workflow")?;
        let binding = snapshot.checkpoint.binding;
        let mut statement = self.conn.prepare("SELECT reviewer,approved,evidence FROM review WHERE workflow=?1 AND binding=?2 ORDER BY reviewer")?;
        let rows =
            statement.query_map(params![workflow, serde_json::to_string(&binding)?], |r| {
                Ok(Review {
                    reviewer: r.get(0)?,
                    approved: r.get(1)?,
                    evidence: r.get(2)?,
                    binding: binding.clone(),
                })
            })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Idempotent resource accounting: repeat observation of one stage receipt
    /// cannot charge it twice. Timeout work must have a charge even if not a
    /// builder-quality failure. Different payload under the same ID is rejected.
    pub fn charge(
        &mut self,
        lease: &Lease,
        receipt_id: &str,
        charge: ResourceCharge,
        now_ms: i64,
    ) -> Result<()> {
        self.charge_inner(lease, receipt_id, charge, now_ms, None, None, None)
    }

    pub fn charge_observation(&mut self, lease: &Lease, receipt_id: &str,
        charge: ResourceCharge, now_ms: i64, daily_cap: u64) -> Result<()> {
        ensure!(lease.workflow.starts_with("autoship-observation/") || lease.workflow.starts_with("autoship-canary/"), "observation budget requires diagnostic workflow namespace");
        self.charge_inner(lease, receipt_id, charge, now_ms, Some(daily_cap), None, None)
    }

    /// Bound actual native dispatches in the same transaction as quota charging.
    /// A setup/quota refusal consumes neither; an admitted lost response consumes both.
    pub fn charge_bounded_call(&mut self, lease:&Lease, receipt_id:&str, now_ms:i64,
        observation_cap:Option<u64>, purpose:&str, binding:&Binding, limit:u32)->Result<()> {
        ensure!(observation_cap.is_none() || lease.workflow.starts_with("autoship-observation/") || lease.workflow.starts_with("autoship-canary/"),
            "observation budget requires diagnostic workflow namespace");
        self.charge_inner(lease,receipt_id,ResourceCharge{model_calls:1,..Default::default()},now_ms,observation_cap,
            Some((purpose,binding,limit)),None)
    }

    /// Called only by the controller's actual model-admission observer. Persist
    /// attribution and its charge together; requested configuration is not evidence.
    pub(crate) fn charge_admitted_model(&mut self,lease:&Lease,receipt:&str,now:i64,
        observation_cap:Option<u64>,bounded:Option<(&str,&Binding,u32)>,
        provider:Option<submission::Provider>,reviewer:bool)->Result<()> {
        ensure!(observation_cap.is_none() || lease.workflow.starts_with("autoship-observation/") || lease.workflow.starts_with("autoship-canary/"),"observation budget requires diagnostic workflow namespace");
        self.charge_inner(lease,receipt,ResourceCharge {model_calls:1,..Default::default()},now,
            observation_cap,bounded,Some((provider,reviewer)))
    }

    pub fn observation_available(&self, now_ms: i64, required: u64, daily_cap: u64) -> Result<bool> {
        observation_available(&self.conn, now_ms, required, daily_cap)
    }

    pub fn reserve_observation(&mut self, lease: &Lease, calls: u64, cap: u64, now: i64, allow_shipping: bool) -> Result<bool> {
        ensure!(lease.workflow.starts_with("autoship-canary/"),"whole probe reservation requires canary namespace");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx,lease,now)?;
        let prior: Option<u64>=tx.query_row("SELECT reserved FROM observation_reservation WHERE workflow=?1 AND generation=?2",params![lease.workflow,lease.generation],|r|r.get(0)).optional()?;
        if let Some(prior)=prior { ensure!(prior==calls,"probe reservation changed"); return Ok(true); }
        if !observation_capacity(&tx,now,calls,cap,allow_shipping)? { return Ok(false); }
        tx.execute("INSERT INTO observation_reservation(workflow,generation,reserved) VALUES(?1,?2,?3)",params![lease.workflow,lease.generation,i64::try_from(calls)?])?;
        tx.commit()?; Ok(true)
    }

    fn charge_inner(&mut self, lease: &Lease, receipt_id: &str,
        charge: ResourceCharge, now_ms: i64, observation_cap: Option<u64>, bounded:Option<(&str,&Binding,u32)>, admission:Option<(Option<submission::Provider>,bool)>) -> Result<()> {
        let actual_native_reviewer=admission.is_some_and(|(provider,reviewer)|provider.is_some() && reviewer);
        let mut admission=admission.map(|(provider,reviewer)| {
            let mut attribution=serde_json::json!({"receipt":receipt_id,"provider":provider,"reviewer":reviewer});
            // Keep the actual charge and its exact bounded input in one fact.
            // Recovery must not infer this link from adjacent event times, and
            // an idempotent receipt cannot be reassigned to a different input.
            // Unbounded calls retain their previous serialized shape.
            if let Some((purpose,binding,limit))=bounded {
                attribution["bounded"]=serde_json::json!({"purpose":purpose,"binding":binding,"limit":limit});
            }
            attribution.to_string()
        });
        ensure!(!receipt_id.is_empty(), "charge receipt required");
        let values = (
            i64::try_from(charge.wall_ms)?,
            i64::try_from(charge.model_calls)?,
            i64::try_from(charge.tokens)?,
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now_ms)?;
        let recovery_inspection=qualification_recovery::is_inspection(&tx,lease)?;
        ensure!(!(recovery_inspection && admission.is_some()),"qualification recovery cannot dispatch a model");
        let prior: Option<(i64,i64,i64)> = tx.query_row("SELECT wall_ms,model_calls,tokens FROM resource_charge WHERE workflow=?1 AND id=?2",
            params![lease.workflow,receipt_id], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        if let Some(prior) = prior {
            ensure!(prior == values, "charge receipt conflict");
            if let Some(expected)=&admission {
                let recorded:Option<String>=tx.query_row("SELECT payload FROM workflow_event WHERE workflow=?1 AND kind='native_model_admitted' AND json_extract(payload,'$.receipt')=?2",params![lease.workflow,receipt_id],|r|r.get(0)).optional()?;
                // Budget funding is controller-owned evidence, not a caller
                // argument or another dispatch grant. Preserve its original
                // reference while validating an identical receipt replay.
                let recorded=recorded.map(|raw| -> Result<String> {
                    let mut value:serde_json::Value=serde_json::from_str(&raw)?;
                    value.as_object_mut().context("invalid native attribution")?.remove("budget_scope_ref");
                    Ok(value.to_string())
                }).transpose()?;
                ensure!(recorded.as_ref()==Some(expected),"model admission attribution conflict");
            }
        } else {
            ensure!(!(recovery_inspection && charge.model_calls>0),"qualification recovery cannot spend a model call");
            if charge.model_calls>0 {
                owner_turn::require_native_dispatch(&tx,lease,now_ms)?;
                if let Some(scope)=family_budget::require_new_admission(&tx,lease,charge.model_calls,admission.is_some())? {
                    let raw=admission.as_mut().context("family native attribution required")?;
                    let mut value:serde_json::Value=serde_json::from_str(raw)?;
                    value["budget_scope_ref"]=scope.into();
                    *raw=value.to_string();
                }
            }
            // Changing to a builder, amendment or another provider is not
            // original-outcome recovery. Fence every new actual admission;
            // late usage/accounting for the original call remains recordable.
            if admission.is_some() {idle_recovery::require_dispatch(&tx,&lease.workflow)?;baseline_native_custody(&tx,&lease.workflow)?;}
            if let Some((purpose,binding,limit))=bounded {
                ensure!(!purpose.is_empty() && limit>0,"bounded model-call purpose and limit required");
                require_binding(&tx,lease,binding,now_ms)?;
                if purpose.starts_with(BASELINE_NATIVE_PURPOSE_PREFIX) {
                    baseline_native_response_keys(purpose)?;
                    ensure!(limit==1 && actual_native_reviewer,"baseline native requests require exactly one attributed fresh native reviewer admission");
                    let admitted:u32=tx.query_row("SELECT COALESCE(SUM(attempts),0) FROM bounded_attempt WHERE workflow=?1 AND purpose=?2",params![lease.workflow,purpose],|r|r.get(0))?;
                    ensure!(admitted==0,"baseline native request already admitted; recover its original response");
                }
                // Calibration uses one observation identity per UTC day. An
                // admitted lost response still counts after audit recovery
                // changes its evidence binding; never count only successes.
                if let Some(day)=purpose.strip_prefix("triage-calibration-day:") {
                    ensure!(day.parse::<i64>()?==now_ms.div_euclid(86_400_000),"calibration day changed before admission");
                    ensure!(lease.workflow.starts_with("autoship-observation/"),"calibration requires observation identity");
                    let admitted:u64=tx.query_row("SELECT COALESCE(SUM(model_calls),0) FROM resource_charge WHERE workflow=?1",params![lease.workflow],|r|r.get(0))?;
                    ensure!(admitted<u64::from(limit),"daily calibration admitted-call budget exhausted");
                }
                let key=serde_json::to_string(binding)?;
                let count:u32=tx.query_row("SELECT attempts FROM bounded_attempt WHERE workflow=?1 AND purpose=?2 AND binding=?3",
                    params![lease.workflow,purpose,key],|r|r.get(0)).optional()?.unwrap_or(0);
                ensure!(count<limit,"bounded final-authority actual native calls exhausted");
                tx.execute("INSERT INTO bounded_attempt(workflow,purpose,binding,attempts) VALUES(?1,?2,?3,1) ON CONFLICT(workflow,purpose,binding) DO UPDATE SET attempts=attempts+1",
                    params![lease.workflow,purpose,key])?;
                event(&tx,&lease.workflow,lease.generation,"native_attempt_started",purpose,now_ms)?;
            }
            if let Some(cap) = observation_cap {
                let reservation: Option<(u64,u64)>=tx.query_row("SELECT reserved,used FROM observation_reservation WHERE workflow=?1 AND generation=?2",params![lease.workflow,lease.generation],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                if let Some((reserved,used))=reservation {
                    ensure!(used.checked_add(charge.model_calls).is_some_and(|n|n<=reserved),"canary exceeded its complete probe reservation");
                    tx.execute("UPDATE observation_reservation SET used=used+?3 WHERE workflow=?1 AND generation=?2",params![lease.workflow,lease.generation,values.1])?;
                } else {
                    ensure!(observation_available(&tx, now_ms, charge.model_calls, cap)?, "optional observation deferred: shipping active or daily model-call budget exhausted");
                }
                tx.execute("INSERT INTO observation_charge VALUES(?1,?2,?3,?4)",params![lease.workflow,receipt_id,now_ms.div_euclid(86_400_000),values.1])?;
            }
            // Check sums before SQL arithmetic can promote an overflowing
            // integer to floating point and corrupt accounting.
            let totals: (i64, i64, i64) = tx.query_row(
                "SELECT wall_ms,model_calls,tokens FROM workflow WHERE id=?1",
                [&lease.workflow],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let sums = (
                totals
                    .0
                    .checked_add(values.0)
                    .context("wall accounting overflow")?,
                totals
                    .1
                    .checked_add(values.1)
                    .context("call accounting overflow")?,
                totals
                    .2
                    .checked_add(values.2)
                    .context("token accounting overflow")?,
            );
            tx.execute("INSERT INTO resource_charge(workflow,id,wall_ms,model_calls,tokens) VALUES(?1,?2,?3,?4,?5)",params![lease.workflow,receipt_id,values.0,values.1,values.2])?;
            tx.execute(
                "UPDATE workflow SET wall_ms=?2,model_calls=?3,tokens=?4 WHERE id=?1",
                params![lease.workflow, sums.0, sums.1, sums.2],
            )?;
            // Retain the observation time, not only cumulative totals, so a
            // seven-day report never attributes old spend to today's work.
            // This shares the receipt's insert transaction and is idempotent.
            event(
                &tx,
                &lease.workflow,
                lease.generation,
                "resource_charged",
                receipt_id,
                now_ms,
            )?;
            if let Some(admission)=admission {
                event(&tx,&lease.workflow,lease.generation,"native_model_admitted",&admission,now_ms)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically admit at most `limit` calls for one purpose and immutable
    /// evidence binding. Intended for bounded adjudication/recovery attempts;
    /// restart or a new lease does not reset the allowance.
    pub fn admit_attempt(
        &mut self,
        lease: &Lease,
        purpose: &str,
        binding: &Binding,
        limit: u32,
        now_ms: i64,
    ) -> Result<bool> {
        ensure!(
            !purpose.is_empty() && limit > 0,
            "purpose and positive limit required"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx, lease, binding, now_ms)?;
        let binding = serde_json::to_string(binding)?;
        let count: u32 = tx.query_row("SELECT attempts FROM bounded_attempt WHERE workflow=?1 AND purpose=?2 AND binding=?3",
            params![lease.workflow,purpose,binding],|r|r.get(0)).optional()?.unwrap_or(0);
        if count >= limit {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO bounded_attempt(workflow,purpose,binding,attempts) VALUES(?1,?2,?3,1)
            ON CONFLICT(workflow,purpose,binding) DO UPDATE SET attempts=attempts+1",
            params![lease.workflow, purpose, binding],
        )?;
        event(
            &tx,
            &lease.workflow,
            lease.generation,
            "attempt_admitted",
            purpose,
            now_ms,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Strategy budgets belong to a contract/base/runner epoch, not a mutable
    /// candidate head. Committing an unsuccessful fix cannot reset this budget.
    pub(crate) fn epoch_attempts(&self,lease:&Lease,purpose:&str,epoch:&str,now:i64)->Result<u32> {
        ensure!(!purpose.is_empty() && !epoch.is_empty() && epoch.len()<=1024,"bounded epoch purpose required");
        let tx=self.conn.unchecked_transaction()?;require_lease(&tx,lease,now)?;
        let count=tx.query_row("SELECT attempts FROM bounded_attempt WHERE workflow=?1 AND purpose=?2 AND binding=?3",
            params![lease.workflow,purpose,format!("epoch:{epoch}")],|row|row.get(0)).optional()?.unwrap_or(0);
        tx.commit()?;Ok(count)
    }

    pub fn admit_epoch_attempt(
        &mut self,
        lease: &Lease,
        purpose: &str,
        epoch: &str,
        limit: u32,
        now: i64,
    ) -> Result<bool> {
        ensure!(
            !purpose.is_empty() && !epoch.is_empty() && epoch.len() <= 1024 && limit > 0,
            "bounded epoch purpose and positive limit required"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now)?;
        let key = format!("epoch:{epoch}");
        let count:u32=tx.query_row("SELECT attempts FROM bounded_attempt WHERE workflow=?1 AND purpose=?2 AND binding=?3",params![lease.workflow,purpose,key],|r|r.get(0)).optional()?.unwrap_or(0);
        if count >= limit {
            return Ok(false);
        }
        tx.execute("INSERT INTO bounded_attempt VALUES(?1,?2,?3,1) ON CONFLICT(workflow,purpose,binding) DO UPDATE SET attempts=attempts+1",params![lease.workflow,purpose,key])?;
        event(
            &tx,
            &lease.workflow,
            lease.generation,
            "epoch_attempt_admitted",
            &serde_json::json!({"purpose":purpose,"epoch":epoch,"attempt":count+1}).to_string(),
            now,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// #2510: hand back one admitted attempt whose work never reached a
    /// verdict because infrastructure refused it. Never below zero.
    pub fn release_epoch_attempt(&mut self, lease: &Lease, purpose: &str, epoch: &str, now: i64) -> Result<bool> {
        ensure!(!purpose.is_empty() && !epoch.is_empty() && epoch.len() <= 1024, "bounded epoch purpose required");
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now)?;
        let key = format!("epoch:{epoch}");
        let released = tx.execute("UPDATE bounded_attempt SET attempts=attempts-1 WHERE workflow=?1 AND purpose=?2 AND binding=?3 AND attempts>0",
            params![lease.workflow, purpose, key])? == 1;
        if released {
            event(&tx, &lease.workflow, lease.generation, "epoch_attempt_released",
                &serde_json::json!({"purpose":purpose,"epoch":epoch}).to_string(), now)?;
        }
        tx.commit()?;
        Ok(released)
    }

    /// Check fencing immediately before a remote operation, in addition to
    /// using the remote API's own compare-and-swap head precondition. A local
    /// SQLite lease alone cannot fence a push already accepted by GitHub.
    /// The pointer is controller state; failed generations remain immutable on disk.
    pub fn audit_generation(&self, workflow: &str) -> Result<i64> {
        Ok(self.conn.query_row("SELECT generation FROM workflow_audit_generation WHERE workflow=?1",
            [workflow], |row| row.get(0)).optional()?.unwrap_or(0))
    }

    /// Publish a prepared replacement sink and invalidate all current evidence in
    /// the same fenced transaction. The old sink is never repaired or deleted.
    pub fn recover_audit_generation(&mut self, lease: &Lease, previous: i64,
        recovery: &serde_json::Value, now: i64) -> Result<Binding> {
        let raw = serde_json::to_string(recovery)?;
        ensure!(raw.len() <= 1024 * 1024, "audit recovery evidence exceeds bound");
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now)?;
        let current: Option<(i64,i64)> = tx.query_row(
            "SELECT generation,lease_generation FROM workflow_audit_generation WHERE workflow=?1",
            [&lease.workflow], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        ensure!(current.map(|v|v.0).unwrap_or(0) == previous, "audit generation moved");
        ensure!(lease.generation > previous, "replacement audit namespace must be fresh");
        ensure!(current.is_none_or(|v|lease.generation > v.1), "audit recovery requires a new fenced lease");
        let checkpoint: String = tx.query_row("SELECT checkpoint FROM workflow WHERE id=?1",
            [&lease.workflow], |r|r.get(0))?;
        let mut checkpoint: Checkpoint = serde_json::from_str(&checkpoint)?;
        let marker = format!("audit-recovery:{:x}",Sha256::digest(raw.as_bytes()));
        checkpoint.binding.evidence_hash = format!("{:x}", Sha256::digest(
            format!("{}:{marker}",checkpoint.binding.evidence_hash).as_bytes()));
        checkpoint.stage = Stage::Reconcile;
        checkpoint.evidence = vec![marker];
        checkpoint.next = NextAction { reason:"audit_generation_recovered".into(),
            action:"reverify_candidate".into(),eligible_at_ms:now };
        tx.execute("INSERT INTO workflow_audit_generation VALUES(?1,?2,?3,?4) ON CONFLICT(workflow) DO UPDATE SET generation=excluded.generation,lease_generation=excluded.lease_generation,recovery=excluded.recovery",
            params![lease.workflow,lease.generation,lease.generation,raw])?;
        tx.execute("UPDATE workflow SET checkpoint=?2,progress_at=?3 WHERE id=?1",
            params![lease.workflow,serde_json::to_string(&checkpoint)?,now])?;
        // This is a current-authority index, not the immutable history (which
        // remains in review_recorded events). Hash recomputation can return to
        // the same candidate binding after recovery; it must not revive approval.
        tx.execute("DELETE FROM review WHERE workflow=?1", [&lease.workflow])?;
        if let Some(old_path)=recovery.get("old_audit_path").and_then(|value|value.as_str()) {
            tx.execute("UPDATE workflow_native_owner SET retirement_reason=COALESCE(retirement_reason,'quiescent_audit_recovery') WHERE workflow=?1 AND audit_path=?2 AND lease_generation<?3 AND retired_at IS NULL",
                params![lease.workflow,old_path,lease.generation])?;
        }
        event(&tx,&lease.workflow,lease.generation,"audit_generation_recovered",&raw,now)?;
        tx.commit()?;
        Ok(checkpoint.binding)
    }

    /// Immutable owner registration precedes any native transport dispatch.
    pub fn register_native_owner(&mut self,lease:&Lease,audit_path:&str,now:i64)->Result<()> {
        ensure!(std::path::Path::new(audit_path).is_absolute() && audit_path.len()<=4096,"invalid native owner audit path");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx,lease,now)?;
        let old:Option<String>=tx.query_row("SELECT audit_path FROM workflow_native_owner WHERE workflow=?1 AND lease_generation=?2",params![lease.workflow,lease.generation],|row|row.get(0)).optional()?;
        if let Some(old)=old {ensure!(old==audit_path,"native owner audit path is immutable");}
        else {
            tx.execute("INSERT INTO workflow_native_owner(workflow,lease_generation,audit_path) VALUES(?1,?2,?3)",params![lease.workflow,lease.generation,audit_path])?;
            event(&tx,&lease.workflow,lease.generation,"native_runtime_owner_registered",audit_path,now)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Rotate a bounded free reconciliation window before external filesystem IO.
    pub fn pending_native_retirements(&mut self,now:i64,limit:usize)->Result<Vec<(String,i64,String)>> {
        ensure!(limit<=64,"native retirement batch too large");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows={
            let mut statement=tx.prepare("SELECT workflow,lease_generation,audit_path FROM workflow_native_owner WHERE retirement_reason IS NOT NULL AND retired_at IS NULL ORDER BY attempted_at,workflow,lease_generation LIMIT ?1")?;
            let rows=statement.query_map([limit as i64],|row|Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?,row.get::<_,String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        for (workflow,generation,_) in &rows {
            tx.execute("UPDATE workflow_native_owner SET attempted_at=?3 WHERE workflow=?1 AND lease_generation=?2",params![workflow,generation,now])?;
        }
        tx.commit()?;
        Ok(rows)
    }

    /// Acknowledgement is idempotent and only settles the exact authorized intent.
    pub fn complete_native_retirement(&mut self,workflow:&str,generation:i64,audit_path:&str,now:i64)->Result<()> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed=tx.execute("UPDATE workflow_native_owner SET retired_at=?4 WHERE workflow=?1 AND lease_generation=?2 AND audit_path=?3 AND retirement_reason IS NOT NULL AND retired_at IS NULL",
            params![workflow,generation,audit_path,now])?;
        if changed>0 {event(&tx,workflow,generation,"native_runtime_owner_retired",audit_path,now)?;}
        tx.commit()?;
        Ok(())
    }

    pub fn validate_dispatch(&mut self,lease:&Lease,binding:&Binding,now:i64)->Result<()> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        idle_recovery::require_dispatch(&tx,&lease.workflow)?;
        require_binding(&tx,lease,binding,now)?;
        owner_turn::require_native_dispatch(&tx,lease,now)?;
        tx.commit()?;Ok(())
    }

    pub fn validate_lease(&mut self, lease: &Lease, binding: &Binding, now_ms: i64) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx, lease, binding, now_ms)?;
        tx.commit()?;
        Ok(())
    }

    /// Fenced, idempotent convergence accounting. Full observations remain in
    /// the journal; only the bounded best-candidate controller state is folded.
    pub fn admit_episode_action(
        &mut self,
        lease: &Lease,
        epoch: &str,
        action: &str,
        now: i64,
    ) -> Result<bool> {
        ensure!(
            matches!(action, "fresh_session" | "rescope"),
            "unknown episode action"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now)?;
        let state: String = tx.query_row(
            "SELECT state FROM episode_state WHERE workflow=?1",
            [&lease.workflow],
            |r| r.get(0),
        )?;
        ensure!(
            serde_json::from_str::<crate::autoship_episode::Episode>(&state)?.epoch == epoch,
            "episode action epoch changed"
        );
        let inserted = tx.execute(
            "INSERT INTO episode_action VALUES(?1,?2,?3,?4) ON CONFLICT DO NOTHING",
            params![lease.workflow, epoch, action, now],
        )? == 1;
        if inserted {
            tx.execute(
                "INSERT INTO episode_dispatch VALUES(?1,?2,?3,'prepared','{}')",
                params![lease.workflow, epoch, action],
            )?;
            event(
                &tx,
                &lease.workflow,
                lease.generation,
                "episode_action_admitted",
                action,
                now,
            )?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub fn episode_dispatch(
        &self,
        workflow: &str,
        epoch: &str,
    ) -> Result<Vec<(String, String, String)>> {
        let mut statement = self.conn.prepare("SELECT action,phase,payload FROM episode_dispatch WHERE workflow=?1 AND epoch=?2 ORDER BY action")?;
        let rows = statement.query_map(params![workflow, epoch], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn checkpoint_episode_dispatch(
        &mut self,
        lease: &Lease,
        epoch: &str,
        action: &str,
        phase: &str,
        payload: &str,
        now: i64,
    ) -> Result<()> {
        ensure!(
            payload.len() <= 32 * 1024,
            "episode checkpoint exceeds context budget"
        );
        ensure!(
            matches!(
                phase,
                "prepared"
                    | "scope_dispatch"
                    | "scope_complete"
                    | "repair_dispatch"
                    | "repair_complete"
                    | "reconciled"
            ),
            "invalid episode phase"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_lease(&tx, lease, now)?;
        let state: String = tx.query_row(
            "SELECT state FROM episode_state WHERE workflow=?1",
            [&lease.workflow],
            |r| r.get(0),
        )?;
        ensure!(
            serde_json::from_str::<crate::autoship_episode::Episode>(&state)?.epoch == epoch,
            "episode epoch changed"
        );
        let old: String = tx.query_row(
            "SELECT phase FROM episode_dispatch WHERE workflow=?1 AND epoch=?2 AND action=?3",
            params![lease.workflow, epoch, action],
            |r| r.get(0),
        )?;
        let legal = (old == phase && !matches!(phase, "scope_dispatch" | "repair_dispatch"))
            || matches!(
                (old.as_str(), phase),
                (
                    "prepared",
                    "scope_dispatch" | "repair_dispatch" | "reconciled"
                ) | ("scope_dispatch", "scope_complete" | "reconciled")
                    | ("scope_complete", "repair_dispatch" | "reconciled")
                    | ("repair_dispatch", "repair_complete" | "reconciled")
                    | ("uncertain_legacy", "reconciled")
            );
        ensure!(legal, "invalid episode transition {old} -> {phase}");
        tx.execute("UPDATE episode_dispatch SET phase=?4,payload=?5 WHERE workflow=?1 AND epoch=?2 AND action=?3",params![lease.workflow,epoch,action,phase,payload])?;
        event(&tx,&lease.workflow,lease.generation,"episode_dispatch_checkpoint",&serde_json::json!({"epoch":epoch,"action":action,"phase":phase,"payload":serde_json::from_str::<serde_json::Value>(payload)?}).to_string(),now)?;
        tx.commit()?;
        Ok(())
    }

    pub fn observe_episode(
        &mut self,
        lease: &Lease,
        observation: &crate::autoship_episode::Observation,
        now_ms: i64,
    ) -> Result<crate::autoship_episode::Decision> {
        use crate::autoship_episode::{Decision, Episode};
        let raw = serde_json::to_string(observation)?;
        ensure!(
            raw.len() <= 32 * 1024,
            "episode observation exceeds bounded context"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx, lease, &observation.candidate.binding, now_ms)?;
        let prior:Option<(String,String)>=tx.query_row("SELECT observation,decision FROM episode_observation WHERE workflow=?1 AND receipt=?2",params![lease.workflow,observation.receipt],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        if let Some((old, decision)) = prior {
            ensure!(old == raw, "episode receipt cannot be rewritten");
            return Ok(serde_json::from_str::<Decision>(&decision)?);
        }
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM episode_state WHERE workflow=?1",
                [&lease.workflow],
                |r| r.get(0),
            )
            .optional()?;
        let mut state: Episode = state
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?
            .unwrap_or_default();
        let decision = state.observe(observation)?;
        tx.execute("INSERT INTO episode_state VALUES(?1,?2) ON CONFLICT(workflow) DO UPDATE SET state=excluded.state",params![lease.workflow,serde_json::to_string(&state)?])?;
        tx.execute(
            "INSERT INTO episode_observation VALUES(?1,?2,?3,?4)",
            params![
                lease.workflow,
                observation.receipt,
                raw,
                serde_json::to_string(&decision)?
            ],
        )?;
        event(
            &tx,
            &lease.workflow,
            lease.generation,
            "episode_observed",
            &raw,
            now_ms,
        )?;
        tx.commit()?;
        Ok(decision)
    }

    pub fn events(&self, workflow: &str) -> Result<Vec<(i64, String, String, i64)>> {
        let mut statement = self.conn.prepare("SELECT generation,kind,payload,at_ms FROM workflow_event WHERE workflow=?1 ORDER BY seq")?;
        let rows = statement.query_map([workflow], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn save_publication(&mut self,lease:&Lease,binding:&Binding,repository:&str,body:&str,now:i64)->Result<()> {
        ensure!(body.len()<=256*1024,"publication request exceeds bound");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,binding,now)?;
        tx.execute("INSERT INTO pending_publication VALUES(?1,?2,?3,?4) ON CONFLICT(workflow) DO UPDATE SET body=excluded.body,updated_at=excluded.updated_at",
            params![lease.workflow,repository,body,now])?;
        event(&tx,&lease.workflow,lease.generation,"publication_request",body,now)?;tx.commit()?;Ok(())
    }
    pub fn forget_publication(&mut self,lease:&Lease,now:i64)->Result<()> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;require_lease(&tx,lease,now)?;
        tx.execute("DELETE FROM pending_publication WHERE workflow=?1",[&lease.workflow])?;tx.commit()?;Ok(())
    }
    /// Advance the scan cursor before external I/O, including unavailable rows.
    pub fn pending_publications(&mut self,repository:&str)->Result<Vec<(String,String)>> {
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cursor:String=tx.query_row("SELECT last_workflow FROM publication_scan_cursor WHERE repository=?1",[repository],|r|r.get(0)).optional()?.unwrap_or_default();
        let values:Vec<(String,String)>={
            let mut stmt=tx.prepare("SELECT workflow,body FROM pending_publication WHERE repository=?1 ORDER BY CASE WHEN workflow>?2 THEN 0 ELSE 1 END,workflow LIMIT 16")?;
            let rows=stmt.query_map(params![repository,cursor],|r|Ok((r.get(0)?,r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if let Some((last,_))=values.last() {
            tx.execute("INSERT INTO publication_scan_cursor VALUES(?1,?2) ON CONFLICT(repository) DO UPDATE SET last_workflow=excluded.last_workflow",params![repository,last])?;
        }
        tx.commit()?;Ok(values)
    }
    pub fn publication_dispatch(&self,operation:&str)->Result<Option<(i64,i64,Option<u64>)>> {
        Ok(self.conn.query_row("SELECT attempt,dispatched_at,pr FROM publication_dispatch WHERE operation=?1",[operation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?)
    }
    pub fn reserve_publication_dispatch(&mut self,lease:&Lease,operation:&Operation,now:i64)->Result<i64> {
        ensure!(operation.kind==OperationKind::CreatePr,"not a publication operation");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,&operation.binding,now)?;
        owner_control::require_dispatch(&tx,&lease.workflow)?;
        family_budget::control::require_dispatch(&tx,lease)?;
        qualification_recovery::require_mutation_allowed(&tx,&lease.workflow)?;
        let owner:String=tx.query_row("SELECT workflow FROM operation WHERE id=?1 AND receipt IS NULL",[&operation.id],|r|r.get(0))?;
        ensure!(owner==lease.workflow,"publication operation ownership mismatch");
        let prior:Option<(i64,i64,Option<u64>)>=tx.query_row("SELECT attempt,dispatched_at,pr FROM publication_dispatch WHERE operation=?1",[&operation.id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        let attempt=if let Some((count,at,pr))=prior {
            ensure!(pr.is_none(),"known publication identity forbids new creation");
            let delay=60_000_i64.saturating_mul(1_i64 << count.saturating_sub(1).clamp(0,6)).min(3_600_000);
            ensure!(now>=at.saturating_add(delay),"publication visibility backoff remains active");
            count+1
        } else {1};
        tx.execute("INSERT INTO publication_dispatch VALUES(?1,?2,?3,NULL) ON CONFLICT(operation) DO UPDATE SET attempt=excluded.attempt,dispatched_at=excluded.dispatched_at",params![operation.id,attempt,now])?;
        event(&tx,&lease.workflow,lease.generation,"publication_dispatch_reserved",&serde_json::json!({"operation":operation.id,"attempt":attempt}).to_string(),now)?;
        tx.commit()?;Ok(attempt)
    }
    pub fn record_publication_identity(&mut self,lease:&Lease,operation:&Operation,pr:u64,now:i64)->Result<()> {
        ensure!(pr>0,"invalid publication identity");
        let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_binding(&tx,lease,&operation.binding,now)?;
        let owner:String=tx.query_row("SELECT workflow FROM operation WHERE id=?1",[&operation.id],|r|r.get(0))?;
        ensure!(owner==lease.workflow,"publication identity ownership mismatch");
        let prior:Option<u64>=tx.query_row("SELECT pr FROM publication_dispatch WHERE operation=?1",[&operation.id],|r|r.get(0))?;
        ensure!(prior.is_none_or(|value|value==pr),"publication identity changed");
        tx.execute("UPDATE publication_dispatch SET pr=?2 WHERE operation=?1",params![operation.id,pr])?;
        event(&tx,&lease.workflow,lease.generation,"publication_direct_identity",&serde_json::json!({"operation":operation.id,"pr":pr}).to_string(),now)?;
        tx.commit()?;Ok(())
    }
    pub fn has_any_pending_publications(&self)->Result<bool> {
        let exists:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='pending_publication')",[],|r|r.get(0))?;
        if !exists { return Ok(false); }
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM pending_publication)",[],|r|r.get(0))?)
    }
    pub fn has_pending_publication(&self,workflow:&str)->Result<bool> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM pending_publication WHERE workflow=?1)",[workflow],|r|r.get(0))?)
    }

    pub fn pending_operations(&self, workflow: &str) -> Result<Vec<Operation>> {
        let mut statement = self.conn.prepare("SELECT id,kind,binding FROM operation WHERE workflow=?1 AND receipt IS NULL ORDER BY created_at,id")?;
        let rows = statement.query_map([workflow], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.map(|r| {
            let (id, kind, binding) = r?;
            Ok(Operation {
                id,
                workflow: workflow.into(),
                kind: serde_json::from_str(&kind)?,
                binding: serde_json::from_str(&binding)?,
                receipt: None,
            })
        })
        .collect()
    }

    /// Read-only recovery authority for a recorded, unpublished candidate.
    /// This grants execution for fresh verification, never publication or merge.
    pub fn retained_candidate_head(
        &self, repository: &str, pr: u64, branch: &str, published: &str, local: &str, now: i64,
    ) -> Result<Option<String>> {
        let Some(id) = self.resolve_pr(repository, pr)? else { return Ok(None); };
        let Some(snapshot) = self.snapshot(&id)? else { return Ok(None); };
        if snapshot.pr != Some(pr) || snapshot.branch != branch
            || snapshot.checkpoint.binding.head != local || local == published
            || snapshot.lease_until_ms > now || snapshot.checkpoint.next.eligible_at_ms > now
            || !(matches!(snapshot.checkpoint.stage,
                Stage::Scope | Stage::Build | Stage::Verify | Stage::Review | Stage::Reconcile | Stage::AwaitChecks)
                // #2279 — built and verified, but the push failed before any
                // dispatch. Pending Push intents are refused below.
                || (snapshot.checkpoint.stage==Stage::Publish
                    && snapshot.checkpoint.next.reason=="publishing_revision"
                    && snapshot.checkpoint.next.action=="push")
                || (snapshot.checkpoint.stage==Stage::Held
                    && snapshot.checkpoint.next.reason=="automatic_pr_routing_held"
                    && snapshot.checkpoint.next.action=="retry_automatic_pr_routing"))
            || self.owner_control(&id)?.is_some_and(|control| control.paused)
            || self.merge_reconciliation_needed(&id)? || !self.pending_operations(&id)?.is_empty() {
            return Ok(None);
        }
        Ok(self.published_by_workflow(repository, pr, branch, published)?.then_some(snapshot.checkpoint.binding.head))
    }

    /// #2475: provenance only. True when this PR's workflow itself published
    /// `published`: its latest Push carries the `git-head:<published>`
    /// receipt, or, with no Push at all, the fenced adoption record names it.
    /// Leases, retry delays and stages say when work may run, never who
    /// published a head, so none of them are consulted here.
    pub fn published_by_workflow(&self, repository: &str, pr: u64, branch: &str, published: &str) -> Result<bool> {
        if published.is_empty() { return Ok(false); }
        let Some(id) = self.resolve_pr(repository, pr)? else { return Ok(false); };
        let Some(snapshot) = self.snapshot(&id)? else { return Ok(false); };
        if snapshot.pr != Some(pr) || snapshot.branch != branch
            || matches!(snapshot.checkpoint.stage, Stage::Merged | Stage::Retired) {
            return Ok(false);
        }
        let latest: Option<(String, Option<String>)> = self.conn.query_row(
            "SELECT binding,receipt FROM operation WHERE workflow=?1 AND kind=?2 ORDER BY rowid DESC LIMIT 1",
            params![id, serde_json::to_string(&OperationKind::Push)?],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let Some((binding, receipt)) = latest else {
            // An imported PR may have been published by its owner, before this
            // workflow existed. Its fenced admission is a different fact from
            // a Push; any actual Push above still takes precedence.
            return Ok(adopted_publication::published_head(&self.conn,&id,repository,pr,branch)?.as_deref()==Some(published));
        };
        let binding: Binding = serde_json::from_str(&binding)?;
        binding.validate()?;
        Ok(binding.head == published && receipt.as_deref() == Some(&format!("git-head:{published}")))
    }

    /// #2279 — the PR workflow is idle and authorized to resume: no lease,
    /// retry delay, owner pause, unresolved operation or terminal stage. Only
    /// then may an unrecorded retained head be set aside for a rebuild.
    pub fn retained_candidate_due(&self, repository: &str, pr: u64, branch: &str, now: i64) -> Result<bool> {
        let Some(id) = self.resolve_pr(repository, pr)? else { return Ok(false); };
        let Some(snapshot) = self.snapshot(&id)? else { return Ok(false); };
        Ok(snapshot.pr == Some(pr) && snapshot.branch == branch
            && snapshot.lease_until_ms <= now && snapshot.checkpoint.next.eligible_at_ms <= now
            && !matches!(snapshot.checkpoint.stage, Stage::Merge | Stage::Merged | Stage::Retired)
            && !self.owner_control(&id)?.is_some_and(|control| control.paused)
            && !self.merge_reconciliation_needed(&id)? && self.pending_operations(&id)?.is_empty())
    }

    pub fn snapshot(&self, workflow: &str) -> Result<Option<Snapshot>> {
        let row = self.conn.query_row("SELECT branch,pr,checkpoint,attempts,wall_ms,model_calls,tokens,heartbeat_at,progress_at,lease_until,generation FROM workflow WHERE id=?1",[workflow],|r| {
            Ok((r.get::<_,String>(0)?,r.get::<_,Option<u64>>(1)?,r.get::<_,String>(2)?,r.get::<_,u64>(3)?,r.get::<_,u64>(4)?,r.get::<_,u64>(5)?,r.get::<_,u64>(6)?,r.get::<_,i64>(7)?,r.get::<_,i64>(8)?,r.get::<_,i64>(9)?,r.get::<_,i64>(10)?))
        }).optional()?;
        row.map(
            |(
                branch,
                pr,
                cp,
                attempts,
                wall_ms,
                model_calls,
                tokens,
                heartbeat_at_ms,
                progress_at_ms,
                lease_until_ms,
                generation,
            )| {
                Ok(Snapshot {
                    workflow: workflow.into(),
                    branch,
                    pr,
                    checkpoint: serde_json::from_str(&cp)?,
                    attempts,
                    wall_ms,
                    model_calls,
                    tokens,
                    heartbeat_at_ms,
                    progress_at_ms,
                    lease_until_ms,
                    generation,
                })
            },
        )
        .transpose()
    }
}

fn require_lease(tx: &Transaction<'_>, lease: &Lease, now_ms: i64) -> Result<()> {
    let valid: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM workflow WHERE id=?1 AND owner=?2 AND generation=?3 AND lease_until>?4)",
        params![lease.workflow,lease.owner,lease.generation,now_ms],|r|r.get(0))?;
    ensure!(valid, "expired or superseded workflow lease");
    Ok(())
}
fn require_binding(
    tx: &Transaction<'_>,
    lease: &Lease,
    binding: &Binding,
    now_ms: i64,
) -> Result<()> {
    require_lease(tx, lease, now_ms)?;
    binding.validate()?;
    let raw: String = tx.query_row(
        "SELECT checkpoint FROM workflow WHERE id=?1",
        [&lease.workflow],
        |r| r.get(0),
    )?;
    let checkpoint: Checkpoint = serde_json::from_str(&raw)?;
    ensure!(checkpoint.binding == *binding, "head or contract changed");
    Ok(())
}
fn event(
    tx: &Transaction<'_>,
    workflow: &str,
    generation: i64,
    kind: &str,
    payload: &str,
    now_ms: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO workflow_event(workflow,generation,kind,payload,at_ms) VALUES(?1,?2,?3,?4,?5)",
        params![workflow, generation, kind, payload, now_ms],
    )?;
    progress::project(tx,workflow,kind,now_ms)?;
    activity::project(tx,workflow,kind,payload,now_ms)?;
    runtime_events::project(tx,workflow,kind,payload,now_ms)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixtures that reach a store must build their roots with
    // `augmentagent_test_support::canonical_tempdir`: macOS resolves /tmp to
    // /private/tmp, and the NOFOLLOW opens above then refuse the database.
    // Isolation checks on such a root compare against the canonical /tmp for
    // the same reason. The sources below still await conversion; the list only
    // shrinks.
    const UNCONVERTED_FIXTURE_SOURCES: &[&str] = &[
        "self_improve_amendment.rs",
        "self_improve_amendment_source.rs",
        "self_improve_baseline_witness.rs",
        "self_improve_ci_fixture.rs",
        "self_improve_contract.rs",
        "self_improve_hosted_ci.rs",
        "self_improve_readiness.rs",
        "self_improve_review.rs",
        "self_improve_scope.rs",
        "self_improve_workflow.rs",
    ];

    fn converted_fixture_sources() -> Vec<(String, String)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "rs") {
                continue;
            }
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            if UNCONVERTED_FIXTURE_SOURCES.contains(&name.as_str()) {
                continue;
            }
            sources.push((name, std::fs::read_to_string(&path).unwrap()));
        }
        sources
    }

    #[test]
    fn fixture_sources_build_temporary_roots_through_the_canonical_helper() {
        // Composed so this guard is not itself a match.
        let symlinked = format!("tempdir_in({:?})", "/tmp");
        for (name, source) in converted_fixture_sources() {
            assert!(
                !source.contains(&symlinked),
                "{name} builds a fixture under the /tmp symlink; use augmentagent_test_support::canonical_tempdir"
            );
        }
    }

    #[test]
    fn fixture_sources_compare_isolated_roots_against_the_canonical_tmp() {
        // Composed so this guard is not itself a match.
        let uncanonical = format!("starts_with({:?})", "/tmp");
        for (name, source) in converted_fixture_sources() {
            assert!(
                !source.contains(&uncanonical),
                "{name} compares a canonical root against the /tmp symlink; compare against Path::new(\"/tmp\").canonicalize()"
            );
        }
    }

    #[test]
    fn in_flight_work_is_distinguished_from_a_fresh_start() {
        let snapshot=|stage:Stage,pr:Option<u64>,reason:&str,action:&str|Snapshot {workflow:"owner/repo#7".into(),branch:"agent-fix/issue-7".into(),pr,
            checkpoint:Checkpoint {stage,binding:Binding {head:"h".into(),contract:"c".into(),evidence_hash:"e".into()},evidence:vec![],
                next:NextAction {reason:reason.into(),action:action.into(),eligible_at_ms:0}},
            attempts:1,wall_ms:0,model_calls:0,tokens:0,heartbeat_at_ms:0,progress_at_ms:0,lease_until_ms:0,generation:1};
        for stage in [Stage::Build,Stage::Verify,Stage::Review,Stage::Reconcile,Stage::Publish] {
            assert!(resumes_existing_work(&snapshot(stage,None,"r","a")),"{stage:?} without a PR is past the start");
        }
        // The 2026-11-21 shapes: #2360 and #2350 sat behind the ledger.
        assert!(resumes_existing_work(&snapshot(Stage::Verify,Some(2372),"integration_checks_required","verify_integrated_head")));
        assert!(resumes_existing_work(&snapshot(Stage::Reconcile,Some(2358),"verification_infrastructure_retry","retry_verification")));
        assert!(resumes_existing_work(&snapshot(Stage::Scope,Some(2307),"original_evidence_unrecoverable","rescope_executable_acceptance")),"an open PR is in flight at any stage");
        for action in ["resume_preserved_work","resume_preserved_pr"] {
            assert!(resumes_existing_work(&snapshot(Stage::Held,None,"resume_deferred",action)),"preserved unpushed head {action}");
        }
        for stage in [Stage::Intake,Stage::Scope,Stage::Held] {
            assert!(!resumes_existing_work(&snapshot(stage,None,"acceptance_failed","build")),"{stage:?} without a PR is a fresh start");
        }
        for stage in [Stage::Merged,Stage::Retired] {
            assert!(!resumes_existing_work(&snapshot(stage,Some(9),"done","none")),"{stage:?} is finished, not in flight");
        }
    }

    #[test]
    fn unused_merge_cancellation_preserves_dispatched_legacy_and_stale_lease_intents() {
        for fault in ["none","legacy","dispatched","stale-lease"] {
            let dir=tempfile::tempdir().unwrap();let mut store=WorkflowStore::open(&dir.path().join("workflow.db")).unwrap();
            let binding=Binding {head:"head".into(),contract:"contract".into(),evidence_hash:"evidence".into()};
            store.register("owner/repo#7","branch",binding.clone(),1).unwrap();
            let lease=store.claim("owner/repo#7","controller",2,1000).unwrap().unwrap();
            store.attach_pr(&lease,9,3).unwrap();
            store.charge(&lease,"original-work",ResourceCharge {model_calls:4,tokens:1234,wall_ms:700},4).unwrap();
            let operation=store.begin_operation(&lease,OperationKind::MergePr,&binding,5).unwrap();
            if fault=="legacy" {
                // Disposable fixture: simulate a pre-provenance operation.
                store.conn.execute("DELETE FROM workflow_event WHERE kind='merge_intent_created_v1'",[]).unwrap();
            }
            if fault=="dispatched" {
                store.reserve_merge(&lease,&operation,"owner/repo",9,"PR_fixture",6,5).unwrap();
                store.dispatch_marked_merge(&lease,&operation,7,5).unwrap();
            }
            let before=store.snapshot(&lease.workflow).unwrap();
            let result=store.cancel_unused_merge(&lease,&operation,if fault=="stale-lease" {2000}else{8});
            if fault=="stale-lease" {assert!(result.is_err());}
            else {assert_eq!(result.unwrap(),fault=="none","{fault}");}
            assert_eq!(store.pending_operations(&lease.workflow).unwrap().is_empty(),fault=="none","{fault}");
            assert_eq!(store.snapshot(&lease.workflow).unwrap(),before,"cancellation rewrote original work");
            if fault=="none" {
                let retry=store.begin_operation(&lease,OperationKind::MergePr,&binding,9).unwrap();
                assert_eq!(retry.id,operation.id);assert!(retry.receipt.is_none());
                assert_eq!(store.pending_operations(&lease.workflow).unwrap().len(),1);
            }
        }
    }

    #[test]
    fn retained_candidate_recovery_requires_idle_authority_and_latest_confirmed_publication() {
        for fault in [
            "active", "future", "intake", "publish", "held", "merge", "retired", "merged", "pause",
            "unknown-push", "unknown-merge", "newer-publication", "wrong-head", "wrong-branch",
            "wrong-repository", "wrong-pr", "missing-publication",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = WorkflowStore::open(&dir.path().join("workflow.db")).unwrap();
            let original = Binding { head: "published".into(), contract: "contract".into(), evidence_hash: "evidence".into() };
            let mut retained = original.clone(); retained.head = "retained".into();
            store.register("owner/repo#77", "fixture", original.clone(), 10).unwrap();
            let lease = store.claim("owner/repo#77", "first", 20, 60_000).unwrap().unwrap();
            store.attach_pr_in_repo(&lease, "owner/repo", 42, 21).unwrap();
            if fault != "missing-publication" {
                let operation = store.begin_operation(&lease, OperationKind::Push, &original, 22).unwrap();
                store.complete_operation(&lease, &operation.id, "git-head:published", 23).unwrap();
            }
            let mut cp = store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
            cp.binding = retained.clone(); cp.stage = Stage::Verify;
            cp.next = NextAction {reason:"verification_infrastructure_retry".into(),action:"retry_verification".into(),eligible_at_ms:30};
            store.checkpoint(&lease, &cp, 24).unwrap(); store.release(&lease, 25).unwrap();
            if fault != "missing-publication" {
                assert_eq!(store.retained_candidate_head("owner/repo",42,"fixture","published","retained",40).unwrap().as_deref(),Some("retained"));
            }
            let lease = store.claim("owner/repo#77", "fault", 40, 60_000).unwrap().unwrap();
            match fault {
                "future" => {cp.next.eligible_at_ms=100_000;store.checkpoint(&lease,&cp,41).unwrap();}
                "intake" | "publish" | "held" | "merge" | "retired" | "merged" => {
                    cp.stage=match fault {"intake"=>Stage::Intake,"publish"=>Stage::Publish,"held"=>Stage::Held,"merge"=>Stage::Merge,"retired"=>Stage::Retired,_=>Stage::Merged};
                    store.checkpoint(&lease,&cp,41).unwrap();
                }
                "pause" => {store.set_owner_pause(&lease.workflow,"owner",0,true,41).unwrap();}
                "unknown-push" | "unknown-merge" | "newer-publication" => {
                    let kind=if fault=="unknown-merge" {OperationKind::MergePr}else{OperationKind::Push};
                    let operation=store.begin_operation(&lease,kind,&retained,41).unwrap();
                    if fault=="newer-publication" {store.complete_operation(&lease,&operation.id,"git-head:retained",42).unwrap();}
                }
                _=>{}
            }
            if fault!="active" {store.release(&lease,43).unwrap();}
            let before=store.snapshot(&lease.workflow).unwrap().unwrap();
            let events=store.events(&lease.workflow).unwrap();
            assert!(store.retained_candidate_head(
                if fault=="wrong-repository" {"other/repo"}else{"owner/repo"},
                if fault=="wrong-pr" {43}else{42},
                if fault=="wrong-branch" {"other"}else{"fixture"},"published",
                if fault=="wrong-head" {"unrecorded"}else{"retained"},50).unwrap().is_none(),"accepted {fault}");
            assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap(),before);
            assert_eq!(store.events(&lease.workflow).unwrap(),events);
        }
    }
    fn check_constructor_retains_other_connection_locks(test_name: &str, writable: bool) {
        if let Some(path)=std::env::var_os("AUGMENTAGENT_WORKFLOW_LOCK_PROBE_DB") {
            let db=Connection::open(path).unwrap();
            db.busy_timeout(Duration::from_millis(50)).unwrap();
            let result=db.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; ROLLBACK;");
            assert!(matches!(result,Err(rusqlite::Error::SqliteFailure(ref code,_)) if code.code==rusqlite::ErrorCode::DatabaseBusy || code.code==rusqlite::ErrorCode::DatabaseLocked),"external process acquired exclusive access during a live read: {result:?}");
            return;
        }
        let temp=tempfile::tempdir().unwrap();let path=temp.path().join("workflow.db");
        drop(WorkflowStore::open(&path).unwrap());
        let held=Connection::open(&path).unwrap();
        held.execute_batch("BEGIN;").unwrap();held.query_row("SELECT count(*) FROM workflow",[],|row|row.get::<_,i64>(0)).unwrap();
        let probe=|| {
            let output=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact",test_name,"--nocapture"])
                .env("AUGMENTAGENT_WORKFLOW_LOCK_PROBE_DB",&path).output().unwrap();
            assert!(output.status.success(),"{}{}",String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
        };
        probe();
        if writable {drop(WorkflowStore::open(&path).unwrap());}
        else {drop(WorkflowStore::open_read_only(&path).unwrap().unwrap());}
        probe();
        held.execute_batch("ROLLBACK;").unwrap();
    }
    #[test]
    fn workflow_preview_preserves_other_connections_sqlite_locks() {
        check_constructor_retains_other_connection_locks("autoship_workflow::tests::workflow_preview_preserves_other_connections_sqlite_locks",false);
    }
    #[test]
    fn workflow_open_preserves_other_connections_sqlite_locks() {
        check_constructor_retains_other_connection_locks("autoship_workflow::tests::workflow_open_preserves_other_connections_sqlite_locks",true);
    }
    fn binding() -> Binding {
        Binding {
            head: "head-a".into(),
            contract: "contract-1".into(),
            evidence_hash: "tree-base-env-receipts".into(),
        }
    }
    fn setup(path: &Path) -> (WorkflowStore, Lease) {
        let mut store = WorkflowStore::open(path).unwrap();
        store
            .register("owner/repo#1", "fix/example", binding(), 10)
            .unwrap();
        let lease = store
            .claim("owner/repo#1", "worker-a", 20, 1_000)
            .unwrap()
            .unwrap();
        (store, lease)
    }
    #[test]
    fn command_claim_rechecks_late_holds_and_pending_merges_atomically() {
        for stage in [Stage::Held, Stage::AwaitChecks, Stage::Merge, Stage::Build] {
            let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
            let (mut controller,lease)=setup(&path);
            controller.submit_authorized("command","owner",&submission::Request {repository:"owner/repo".into(),target:submission::Target::Issue(1),provider:None,until:submission::Milestone::Merged},21).unwrap();
            let mut command=WorkflowStore::open(&path).unwrap();
            assert_eq!(command.snapshot(&lease.workflow).unwrap().unwrap().checkpoint.stage,Stage::Intake);
            let mut checkpoint=controller.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
            checkpoint.stage=stage;checkpoint.next.reason="late-owner-hold".into();
            controller.checkpoint(&lease,&checkpoint,30).unwrap();
            if stage==Stage::Build {controller.begin_operation(&lease,OperationKind::MergePr,&binding(),31).unwrap();}
            controller.release(&lease,32).unwrap();
            let before=command.snapshot(&lease.workflow).unwrap().unwrap();
            assert!(command.claim_productive(&lease.workflow,"command",40,1000).unwrap().is_none(), "command bypassed {stage:?}");
            let after=command.snapshot(&lease.workflow).unwrap().unwrap();
            assert_eq!(after.checkpoint,before.checkpoint);assert_eq!(after.generation,before.generation);
        }
    }

    #[test]
    fn productive_claim_cannot_ignore_completed_operation_with_uncertain_dispatch() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,lease)=setup(&path);
        store.submit_authorized("command","owner",&submission::Request {repository:"owner/repo".into(),target:submission::Target::Issue(1),provider:None,until:submission::Milestone::Merged},21).unwrap();
        store.attach_pr(&lease,1,22).unwrap();
        let mut checkpoint=store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        checkpoint.stage=Stage::Build;
        store.checkpoint(&lease,&checkpoint,23).unwrap();
        let op=store.begin_operation(&lease,OperationKind::MergePr,&binding(),24).unwrap();
        store.reserve_merge(&lease,&op,"owner/repo",1,"PR_1",25,5).unwrap();
        store.dispatch_marked_merge(&lease,&op,26,5).unwrap();
        store.complete_operation(&lease,&op.id,"observed-merge",27).unwrap();
        store.release(&lease,28).unwrap();
        assert!(store.merge_reconciliation_needed(&lease.workflow).unwrap());
        assert!(store.pending_operations(&lease.workflow).unwrap().is_empty());
        assert!(store.claim_productive(&lease.workflow,"command",30,1000).unwrap().is_none(),"completed operation hid uncertain merge dispatch");
        assert!(store.claim_reconciliation(&lease.workflow,"sweep",30,1000).unwrap().is_none(),"free claim bypassed uncertain dispatch");
    }

    /// #2574 — nightly mode releases a review park's backoff to the free
    /// merge sweep, but never an owner hold, a retired workflow, a non-review
    /// backoff, or pre-merge mode.
    #[test]
    fn nightly_releases_review_parks_to_the_sweep_but_not_holds() {
        use crate::autoship_review::{ReviewMode, ReviewModeGuard};
        let case = |mode: ReviewMode, stage: Stage, reason: &str, pause: bool| {
            let _mode = ReviewModeGuard::set(mode);
            let dir = tempfile::tempdir().unwrap();
            let (mut store, lease) = setup(&dir.path().join("state.db"));
            let mut checkpoint = store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
            checkpoint.stage = stage;
            checkpoint.next = NextAction { reason: reason.into(), action: "x".into(), eligible_at_ms: 1_000_000 };
            store.checkpoint(&lease, &checkpoint, 30).unwrap();
            store.release(&lease, 31).unwrap();
            if pause { store.set_owner_pause(&lease.workflow, "github:owner", 0, true, 32).unwrap(); }
            store.claim_reconciliation(&lease.workflow, "sweep", 40, 1000).unwrap().is_some()
        };
        use ReviewMode::{Nightly, PreMerge};
        assert!(case(Nightly, Stage::Review, "review-recovery-required", false));
        assert!(case(Nightly, Stage::Scope, "review_attempts_exhausted_backoff", false));
        assert!(case(Nightly, Stage::Review, "resource_capacity", false));
        assert!(!case(Nightly, Stage::Build, "resource_capacity", false), "non-review capacity wait");
        assert!(!case(Nightly, Stage::Review, "review-recovery-required", true), "owner hold");
        assert!(!case(Nightly, Stage::Retired, "review-recovery-required", false), "retired");
        assert!(!case(PreMerge, Stage::Review, "review-recovery-required", false), "pre-merge unchanged");
    }

    #[test]
    fn reconciliation_claim_respects_command_ceiling_and_late_hold() {
        use submission::{Request,Target,Milestone};
        for (stage,until,allowed) in [(Stage::Held,Milestone::Merged,false),(Stage::AwaitChecks,Milestone::Pr,false),(Stage::AwaitChecks,Milestone::Merged,true)] {
            let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
            let mut controller=WorkflowStore::open(&path).unwrap();
            controller.submit_authorized("command","owner",&Request {repository:"owner/repo".into(),target:Target::Issue(1),provider:None,until},1).unwrap();
            controller.register("owner/repo#1","feature/fix",binding(),10).unwrap();
            let lease=controller.claim("owner/repo#1","controller",20,1000).unwrap().unwrap();
            let mut reconciler=WorkflowStore::open(&path).unwrap();
            let mut checkpoint=reconciler.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
            checkpoint.stage=stage;controller.checkpoint(&lease,&checkpoint,30).unwrap();controller.release(&lease,31).unwrap();
            assert_eq!(reconciler.claim_reconciliation(&lease.workflow,"sweep",40,1000).unwrap().is_some(),allowed,"{stage:?} {until:?}");
        }
    }

    #[test]
    fn terminal_runtime_retirement_intent_survives_crash_and_settles_once() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,lease)=setup(&path);
        store.register_native_owner(&lease,"/audit/shared",30).unwrap();
        let mut checkpoint=store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        checkpoint.stage=Stage::Merged;
        store.checkpoint(&lease,&checkpoint,31).unwrap();
        drop(store); // crash before the filesystem side effect
        let mut store=WorkflowStore::open(&path).unwrap();
        let expected=vec![(lease.workflow.clone(),lease.generation,"/audit/shared".into())];
        assert_eq!(store.pending_native_retirements(32,16).unwrap(),expected);
        store.complete_native_retirement(&lease.workflow,lease.generation,"/audit/wrong",33).unwrap();
        assert_eq!(store.pending_native_retirements(34,16).unwrap(),expected);
        store.complete_native_retirement(&lease.workflow,lease.generation,"/audit/shared",35).unwrap();
        store.complete_native_retirement(&lease.workflow,lease.generation,"/audit/shared",36).unwrap();
        assert!(store.pending_native_retirements(37,16).unwrap().is_empty());
        assert_eq!(store.events(&lease.workflow).unwrap().iter().filter(|(_,kind,_,_)|kind=="native_runtime_owner_retired").count(),1);
    }
    #[test]
    fn audit_recovery_queues_old_owner_atomically_without_retiring_future_shared_path() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,old)=setup(&path);
        store.register_native_owner(&old,"/audit/shared",30).unwrap();
        store.release(&old,31).unwrap();
        assert!(store.pending_native_retirements(32,16).unwrap().is_empty(),"normal park preserves resumable sessions");
        let lease=store.claim(&old.workflow,"recovery",40,1000).unwrap().unwrap();
        assert!(store.register_native_owner(&old,"/audit/shared",41).is_err());
        store.recover_audit_generation(&lease,0,&serde_json::json!({"old_audit_path":"/audit/shared","quiescent":true}),42).unwrap();
        store.register_native_owner(&lease,"/audit/shared",43).unwrap();
        drop(store); // recovery pointer is committed, retirement hasn't executed
        let mut store=WorkflowStore::open(&path).unwrap();
        assert_eq!(store.pending_native_retirements(44,16).unwrap(),vec![(old.workflow.clone(),old.generation,"/audit/shared".into())]);
    }

    #[test]
    fn unavailable_publication_frontier_cannot_starve_later_workflows() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("workflow.db");
        let mut store=WorkflowStore::open(&path).unwrap();
        for number in 0..33 {
            let id=format!("publication-{number:02}");
            store.register(&id,"branch",binding(),1).unwrap();
            let lease=store.claim(&id,"fixture",2,1000).unwrap().unwrap();
            store.save_publication(&lease,&binding(),"owner/repo","missing retained worktree",3).unwrap();
        }
        let first=store.pending_publications("owner/repo").unwrap();assert_eq!(first.len(),16);
        drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();
        let second=store.pending_publications("owner/repo").unwrap();
        assert!(second.iter().all(|row|!first.contains(row)),"failed acquisition must still rotate scan");
        let third=store.pending_publications("owner/repo").unwrap();
        assert!(third.iter().any(|(id,_)|id=="publication-32"));
    }
    #[test]
    fn publication_dispatch_reservation_recovers_interruption_without_model_charge() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("workflow.db");
        let (mut store,lease)=setup(&path);
        let op=store.begin_operation(&lease,OperationKind::CreatePr,&binding(),30).unwrap();
        assert_eq!(store.reserve_publication_dispatch(&lease,&op,31).unwrap(),1);
        assert!(store.reserve_publication_dispatch(&lease,&op,32).is_err());
        drop(store);let mut store=WorkflowStore::open(&path).unwrap();
        let next=store.claim(&lease.workflow,"recovery",60_032,1_000_000).unwrap().unwrap();
        // Crash before actual dispatch leaves the same uncertain state as lost
        // response. After visibility reconciliation, same-identity retry is
        // admitted with backoff; GitHub's open head/base uniqueness is required.
        assert_eq!(store.reserve_publication_dispatch(&next,&op,60_033).unwrap(),2);
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,0);
        store.record_publication_identity(&next,&op,42,60_034).unwrap();
        assert!(store.reserve_publication_dispatch(&next,&op,600_000).is_err());
        assert!(store.record_publication_identity(&next,&op,43,60_035).is_err());
        assert_eq!(store.publication_dispatch(&op.id).unwrap().unwrap().2,Some(42));
    }

    #[test]
    fn review_fragment_writer_accepts_exact_limit_and_refuses_extra_byte_without_publication() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("workflow.db");
        let (mut store,lease)=setup(&path);let key="b".repeat(64);let other="c".repeat(64);
        let payload="a".repeat(8*1024*1024);
        store.record_review_fragment(&lease,&binding(),&key,&payload,25).unwrap();
        assert_eq!(store.review_fragment(&lease,&binding(),&key,26).unwrap().as_deref(),Some(payload.as_str()));
        assert!(store.record_review_fragment(&lease,&binding(),&other,&(payload+"a"),27).is_err());
        assert!(store.review_fragment(&lease,&binding(),&other,28).unwrap().is_none());
        assert!(store.current_reviews(&lease.workflow).unwrap().is_empty());
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,0);
    }
    #[test]
    fn completed_review_fragments_survive_restart_but_never_become_approvals() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("workflow.db");
        let (mut store,old)=setup(&path);let key="a".repeat(64);
        store.record_review_fragment(&old,&binding(),&key,"completed-group",25).unwrap();
        assert!(store.current_reviews(&old.workflow).unwrap().is_empty());
        assert!(store.record_review_fragment(&old,&binding(),&key,"conflicting-group",26).is_err());
        drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();
        let new=store.claim(&old.workflow,"worker-b",1021,1000).unwrap().unwrap();
        assert_eq!(store.review_fragment(&new,&binding(),&key,1022).unwrap().as_deref(),Some("completed-group"));
        assert!(store.review_fragment(&old,&binding(),&key,1022).is_err());
        let mut changed=binding();changed.head="other-head".into();
        assert!(store.review_fragment(&new,&changed,&key,1022).is_err());
        // Recovery retains the old immutable row but changes its namespace.
        store.conn.execute("INSERT INTO workflow_audit_generation VALUES(?1,?2,?2,'{}')",params![old.workflow,new.generation]).unwrap();
        assert!(store.review_fragment(&new,&binding(),&key,1022).unwrap().is_none());
        assert!(store.current_reviews(&old.workflow).unwrap().is_empty());
        assert_eq!(store.snapshot(&old.workflow).unwrap().unwrap().model_calls,0);
    }

    #[test]
    fn publication_request_survives_reopen_is_fenced_and_does_not_rebill_models() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("workflow.db");
        let (mut store,old)=setup(&path);
        store.charge(&old,"paid-build",ResourceCharge {model_calls:3,..Default::default()},25).unwrap();
        let body=serde_json::json!({"issue":1,"head":"head-a","args":["pr","create"]}).to_string();
        store.save_publication(&old,&binding(),"owner/repo",&body,30).unwrap();
        let before=store.snapshot(&old.workflow).unwrap().unwrap();drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();
        assert!(store.has_pending_publication(&old.workflow).unwrap());
        assert_eq!(store.pending_publications("owner/repo").unwrap(),vec![(old.workflow.clone(),body.clone())]);
        assert!(store.pending_publications("other/repo").unwrap().is_empty());
        let new=store.claim(&old.workflow,"free-reconciler",1021,1000).unwrap().unwrap();
        assert!(store.forget_publication(&old,1022).is_err());
        store.save_publication(&new,&binding(),"owner/repo",&body,1023).unwrap();
        assert_eq!(store.snapshot(&old.workflow).unwrap().unwrap().model_calls,before.model_calls);
        store.forget_publication(&new,1024).unwrap();
        assert!(!store.has_any_pending_publications().unwrap());
        assert!(store.events(&old.workflow).unwrap().iter().any(|(_,kind,_,_)|kind=="publication_request"));
    }

    #[test]
    fn audit_recovery_is_fenced_durable_and_invalidates_approval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (mut store, old) = setup(&path);
        store.record_review(&old, &Review { reviewer:"independent".into(),binding:binding(),
            approved:true,evidence:"old approval".into() }, 30).unwrap();
        let lease = store.claim(&old.workflow,"successor",1021,1000).unwrap().unwrap();
        let proof = serde_json::json!({"verified_chain":"digest","quiescent":true,"interrupted_intents":["tool-1"]});
        assert!(store.recover_audit_generation(&old,0,&proof,1022).is_err());
        let current = store.recover_audit_generation(&lease,0,&proof,1022).unwrap();
        assert_ne!(current,binding());
        assert!(store.current_reviews(&old.workflow).unwrap().is_empty());
        let mut reset = store.snapshot(&old.workflow).unwrap().unwrap().checkpoint;
        reset.binding = binding();
        store.checkpoint(&lease, &reset, 1023).unwrap();
        assert!(store.current_reviews(&old.workflow).unwrap().is_empty(),
            "recomputing the previous candidate hash cannot revive old approval");
        reset.binding = current.clone();
        store.checkpoint(&lease, &reset, 1023).unwrap();
        assert!(store.recover_audit_generation(&lease,1,&proof,1023).is_err());
        drop(store);
        let reopened = WorkflowStore::open(&path).unwrap();
        assert_eq!(reopened.audit_generation(&old.workflow).unwrap(),lease.generation);
        let checkpoint = reopened.snapshot(&old.workflow).unwrap().unwrap().checkpoint;
        assert_eq!(checkpoint.next.action,"reverify_candidate");
        assert_eq!(checkpoint.binding,current);
        let events = reopened.events(&old.workflow).unwrap();
        assert!(events.iter().any(|(_,kind,payload,_)|kind=="audit_generation_recovered" && payload.contains("tool-1")));
        assert!(events.iter().any(|(_,kind,payload,_)|kind=="review_recorded" && payload.contains("old approval")));
    }

    #[test]
    fn episode_dispatch_is_fenced_and_once_per_epoch_across_restart() {
        use crate::autoship_episode::{Candidate, Observation};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (mut store, lease) = setup(&path);
        let mut observation = Observation {
            receipt: "review-1".into(),
            epoch: "epoch-a".into(),
            candidate: Candidate {
                binding: binding(),
                tests_passed: true,
                guards_passed: true,
                verified_criteria: 1,
                open_findings: ["finding".into()].into_iter().collect(),
                lines_changed: 1,
            },
            review_complete: true,
            contradictory_requirements: false,
            infrastructure_failed: false,
            autonomous_merge_observed: false,
        };
        store.observe_episode(&lease, &observation, 30).unwrap();
        assert!(store
            .admit_episode_action(&lease, "epoch-a", "fresh_session", 31)
            .unwrap());
        assert!(store
            .admit_episode_action(&lease, "epoch-a", "rescope", 32)
            .unwrap());
        store
            .checkpoint_episode_dispatch(
                &lease,
                "epoch-a",
                "fresh_session",
                "repair_dispatch",
                r#"{"best_head":"head-a"}"#,
                32,
            )
            .unwrap();
        drop(store);
        let mut store = WorkflowStore::open(&path).unwrap();
        for action in ["fresh_session", "rescope"] {
            assert!(!store
                .admit_episode_action(&lease, "epoch-a", action, 33)
                .unwrap());
        }
        let recovered = store.episode_dispatch(&lease.workflow, "epoch-a").unwrap();
        assert!(
            recovered
                .iter()
                .any(|(action, phase, _)| action == "rescope" && phase == "prepared"),
            "admitted but unlaunched intent must remain resumable"
        );
        assert!(
            recovered
                .iter()
                .any(|(action, phase, _)| action == "fresh_session" && phase == "repair_dispatch"),
            "uncertain launch must survive restart"
        );
        assert!(
            store
                .checkpoint_episode_dispatch(
                    &lease,
                    "epoch-a",
                    "fresh_session",
                    "prepared",
                    "{}",
                    34
                )
                .is_err(),
            "unknown launch cannot be reset and repeated"
        );
        store
            .checkpoint_episode_dispatch(
                &lease,
                "epoch-a",
                "fresh_session",
                "reconciled",
                r#"{"review_receipt":"review-after-crash"}"#,
                35,
            )
            .unwrap();
        assert!(store
            .checkpoint_episode_dispatch(
                &lease,
                "epoch-a",
                "fresh_session",
                "repair_dispatch",
                "{}",
                36
            )
            .is_err());
        store
            .checkpoint_episode_dispatch(&lease, "epoch-a", "rescope", "scope_dispatch", "{}", 37)
            .unwrap();
        store
            .checkpoint_episode_dispatch(
                &lease,
                "epoch-a",
                "rescope",
                "scope_complete",
                r#"{"plan":"preserved plan"}"#,
                38,
            )
            .unwrap();
        drop(store);
        let mut store = WorkflowStore::open(&path).unwrap();
        assert!(store
            .episode_dispatch(&lease.workflow, "epoch-a")
            .unwrap()
            .iter()
            .any(|(_, phase, payload)| phase == "scope_complete"
                && payload.contains("preserved plan")));
        assert!(store
            .admit_episode_action(&lease, "epoch-b", "rescope", 34)
            .is_err());
        let next = store
            .claim(&lease.workflow, "new-worker", 1021, 1000)
            .unwrap()
            .unwrap();
        assert!(store
            .admit_episode_action(&lease, "epoch-a", "rescope", 1022)
            .is_err());
        observation.epoch = "epoch-b".into();
        observation.receipt = "review-2".into();
        store.observe_episode(&next, &observation, 1023).unwrap();
        assert!(store
            .admit_episode_action(&next, "epoch-b", "rescope", 1024)
            .unwrap());
        assert!(!store
            .admit_episode_action(&next, "epoch-b", "rescope", 1025)
            .unwrap());
    }
    #[test]
    fn autonomous_attribution_requires_accepted_exact_mutation_before_confirmation() {
        for accepted in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.db");
            let (mut store, lease) = setup(&path);
            store.attach_pr(&lease, 42, 30).unwrap();
            let operation = store
                .begin_operation(&lease, OperationKind::MergePr, &binding(), 31)
                .unwrap();
            let receipt = serde_json::json!({"client_mutation_id":operation.id,"expected_head":binding().head,
                "pr_number":42,"pr_node_id":"PR_fixture","merge_commit":"merged-sha","merged_by":"owner"});
            let mut wrong = receipt.clone();
            wrong["expected_head"] = serde_json::json!("other-head");
            assert!(store
                .record_merge_mutation(&lease, &operation.id, &wrong, 32)
                .is_err());
            if accepted {
                store
                    .record_merge_mutation(&lease, &operation.id, &receipt, 33)
                    .unwrap();
            }
            store
                .complete_operation(&lease, &operation.id, "observed-merged-exact", 34)
                .unwrap();
            drop(store);
            let mut store = WorkflowStore::open(&path).unwrap();
            assert_eq!(store.has_merge_mutation(&operation.id).unwrap(), accepted);
            if !accepted {
                assert!(
                    store
                        .record_merge_mutation(&lease, &operation.id, &receipt, 35)
                        .is_err(),
                    "manual/lost-response merge must not gain retroactive attribution"
                );
            } else {
                store
                    .record_merge_mutation(&lease, &operation.id, &receipt, 35)
                    .unwrap();
                let mut changed = receipt.clone();
                changed["merged_by"] = serde_json::json!("other-actor");
                assert!(store
                    .record_merge_mutation(&lease, &operation.id, &changed, 36)
                    .is_err());
            }
        }
    }

    #[test]
    fn completed_scope_response_survives_worker_restart_and_is_not_an_approval() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");let (mut store,old)=setup(&path);let key="a".repeat(64);
        assert!(store.scope_stage_response(&old,&binding(),&key,30).unwrap().is_none());
        store.record_scope_stage_response(&old,&binding(),&key,"synthetic output",31).unwrap();
        assert!(store.record_scope_stage_response(&old,&binding(),&key,"different output",32).is_err());
        drop(store);let mut store=WorkflowStore::open(&path).unwrap();let new=store.claim(&old.workflow,"next",1021,1000).unwrap().unwrap();
        assert_eq!(store.scope_stage_response(&new,&binding(),&key,1022).unwrap().as_deref(),Some("synthetic output"));
        assert!(store.scope_stage_response(&old,&binding(),&key,1022).is_err());
        assert_eq!(store.conn.query_row("SELECT COUNT(*) FROM review",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    }

    #[test]
    fn missing_committed_scope_response_is_unknown_not_an_unused_slot() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");let (mut store,lease)=setup(&path);
        let key="a".repeat(64);let unused="b".repeat(64);
        store.record_scope_stage_response(&lease,&binding(),&key,"original completed response",31).unwrap();
        store.conn.execute("DELETE FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![lease.workflow,key]).unwrap();
        assert!(store.scope_stage_response(&lease,&binding(),&key,32).unwrap_err().downcast_ref::<MissingScopeResponse>().is_some());
        assert!(store.scope_stage_response(&lease,&binding(),&unused,32).unwrap().is_none());
        assert_eq!(store.conn.query_row("SELECT COUNT(*) FROM review",[],|row|row.get::<_,u32>(0)).unwrap(),0);
    }

    #[test]
    fn scope_response_pair_commits_atomically_and_survives_restart() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");let (mut store,lease)=setup(&path);
        let raw="a".repeat(64);let proof="b".repeat(64);
        store.conn.execute_batch(&format!("CREATE TRIGGER refuse_proof BEFORE INSERT ON scope_stage_response WHEN NEW.key='{proof}' BEGIN SELECT RAISE(ABORT,'synthetic proof write failure'); END;")).unwrap();
        assert!(store.record_scope_stage_response_pair(&lease,&binding(),&raw,"response",&proof,"native proof",31).is_err());
        assert!(store.scope_stage_response_pair(&lease,&binding(),&raw,&proof,32).unwrap().is_none(), "response escaped the failed proof transaction");
        store.conn.execute_batch("DROP TRIGGER refuse_proof").unwrap();
        store.record_scope_stage_response_pair(&lease,&binding(),&raw,"response",&proof,"native proof",33).unwrap();
        assert!(store.record_scope_stage_response_pair(&lease,&binding(),&raw,"changed",&proof,"native proof",34).is_err());
        drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();let next=store.claim(&lease.workflow,"next",1021,1000).unwrap().unwrap();
        assert_eq!(store.scope_stage_response_pair(&next,&binding(),&raw,&proof,1022).unwrap(),Some(("response".into(),"native proof".into())));
        assert!(store.scope_stage_response_pair(&lease,&binding(),&raw,&proof,1022).is_err(), "expired worker read protected qualification");
        assert_eq!(store.conn.query_row("SELECT COUNT(*) FROM review",[],|r|r.get::<_,i64>(0)).unwrap(),0, "transport custody created approval");
    }

    #[test]
    fn scope_response_pair_missing_proof_cannot_be_recreated_or_rebilled() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");let (mut store,lease)=setup(&path);
        let raw="a".repeat(64);let proof="b".repeat(64);
        store.record_scope_stage_response_pair(&lease,&binding(),&raw,"response",&proof,"native proof",31).unwrap();
        let before=store.snapshot(&lease.workflow).unwrap().unwrap();
        store.conn.execute("DELETE FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![lease.workflow,proof]).unwrap();
        assert!(store.scope_stage_response_pair(&lease,&binding(),&raw,&proof,32).unwrap_err().downcast_ref::<MissingScopeResponse>().is_some());
        assert!(store.record_scope_stage_response_pair(&lease,&binding(),&raw,"response",&proof,"replacement",33).unwrap_err().downcast_ref::<MissingScopeResponse>().is_some());
        let after=store.snapshot(&lease.workflow).unwrap().unwrap();
        assert_eq!((before.model_calls,before.tokens,before.checkpoint),(after.model_calls,after.tokens,after.checkpoint));
    }

    #[test]
    fn scope_response_pair_malformed_history_is_missing_evidence() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");let (mut store,lease)=setup(&path);
        let raw="a".repeat(64);let proof="b".repeat(64);
        store.conn.execute("INSERT INTO workflow_event(workflow,generation,kind,payload,at_ms) VALUES(?1,?2,'scope_stage_response_recorded','not JSON',31)",params![lease.workflow,lease.generation]).unwrap();
        assert!(store.scope_stage_response_pair(&lease,&binding(),&raw,&proof,32).unwrap_err().downcast_ref::<MissingScopeResponse>().is_some());
        assert!(store.record_scope_stage_response_pair(&lease,&binding(),&raw,"response",&proof,"proof",33).unwrap_err().downcast_ref::<MissingScopeResponse>().is_some());
        assert_eq!(store.conn.query_row("SELECT COUNT(*) FROM scope_stage_response",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    }

    #[test]
    fn expired_controller_cannot_install_or_clear_readiness_dependency() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");let (mut store,old)=setup(&path);
        store.set_readiness_dependency(&old,&binding(),"repo",970,Some(("request","base","external_decision","evidence")),30).unwrap();
        let current=store.claim(&old.workflow,"next",1021,1000).unwrap().unwrap();
        assert!(store.set_readiness_dependency(&old,&binding(),"repo",970,None,1022).is_err());
        assert!(store.set_readiness_dependency(&old,&binding(),"repo",971,Some(("request","base","external_decision","evidence")),1022).is_err());
        let count:i64=store.conn.query_row("SELECT COUNT(*) FROM issue_readiness_dependencies",[],|r|r.get(0)).unwrap();assert_eq!(count,1);
        store.set_readiness_dependency(&current,&binding(),"repo",970,None,1023).unwrap();
        let count:i64=store.conn.query_row("SELECT COUNT(*) FROM issue_readiness_dependencies",[],|r|r.get(0)).unwrap();assert_eq!(count,0);
    }

    #[test]
    fn reopening_recovers_checkpoint_and_uncertain_remote_operation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (mut store, lease) = setup(&path);
        let mut cp = store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        cp.stage = Stage::Publish;
        cp.evidence = vec!["tests-passed-at-head-a".into()];
        store.checkpoint(&lease, &cp, 30).unwrap();
        let op = store
            .begin_operation(&lease, OperationKind::CreatePr, &binding(), 31)
            .unwrap();
        drop(store); // Remote creation may have succeeded before this crash.
        let mut store = WorkflowStore::open(&path).unwrap();
        assert_eq!(
            store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint,
            cp
        );
        assert!(store
            .claim(&lease.workflow, "worker-b", 100, 1000)
            .unwrap()
            .is_none());
        let resumed = store
            .claim(&lease.workflow, "worker-b", 1021, 1000)
            .unwrap()
            .unwrap();
        assert_eq!(
            store.pending_operations(&lease.workflow).unwrap(),
            vec![op.clone()]
        );
        assert_eq!(
            store
                .begin_operation(&resumed, OperationKind::CreatePr, &binding(), 1022)
                .unwrap()
                .id,
            op.id
        );
        store
            .complete_operation(&resumed, &op.id, "github-pr:42", 1023)
            .unwrap();
        store.attach_pr(&resumed, 42, 1023).unwrap();
        assert!(store
            .pending_operations(&lease.workflow)
            .unwrap()
            .is_empty());
        assert_eq!(
            store.snapshot(&lease.workflow).unwrap().unwrap().pr,
            Some(42)
        );
    }
    #[test]
    fn superseded_worker_cannot_checkpoint_publish_review_or_charge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (mut old, lease) = setup(&path);
        let mut next = WorkflowStore::open(&path).unwrap();
        let successor = next
            .claim(&lease.workflow, "worker-b", 1021, 1000)
            .unwrap()
            .unwrap();
        let cp = next.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        assert!(old.checkpoint(&lease, &cp, 1022).is_err());
        assert!(old
            .begin_operation(&lease, OperationKind::Push, &binding(), 1022)
            .is_err());
        assert!(old
            .record_review(
                &lease,
                &Review {
                    reviewer: "codex-pass-1".into(),
                    binding: binding(),
                    approved: true,
                    evidence: "receipt".into()
                },
                1022
            )
            .is_err());
        assert!(old
            .charge(
                &lease,
                "timeout",
                ResourceCharge {
                    wall_ms: 1000,
                    ..Default::default()
                },
                1022
            )
            .is_err());
        assert!(old.heartbeat(&lease, 1022, 1000).is_err());
        assert!(old.release(&lease, 1022).is_err());
        next.validate_lease(&successor, &binding(), 1022).unwrap();
        assert_eq!(successor.generation, lease.generation + 1);
    }
    #[test]
    fn heartbeat_and_retry_scheduling_are_not_useful_progress() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, lease) = setup(&dir.path().join("state.db"));
        let mut cp = store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        store.checkpoint(&lease, &cp, 30).unwrap();
        store.heartbeat(&lease, 40, 1000).unwrap();
        cp.next.eligible_at_ms = 900;
        store.checkpoint(&lease, &cp, 50).unwrap();
        let snapshot = store.snapshot(&lease.workflow).unwrap().unwrap();
        assert_eq!(snapshot.progress_at_ms, 10);
        assert_eq!(snapshot.heartbeat_at_ms, 40);
        cp.evidence.push("verified-test-result".into());
        store.checkpoint(&lease, &cp, 60).unwrap();
        assert_eq!(
            store
                .snapshot(&lease.workflow)
                .unwrap()
                .unwrap()
                .progress_at_ms,
            60
        );
    }
    #[test]
    fn new_head_preserves_ownership_but_invalidates_old_reviews_and_create_identity() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, lease) = setup(&dir.path().join("state.db"));
        let review = Review {
            reviewer: "codex:focused".into(),
            binding: binding(),
            approved: true,
            evidence: "review-receipt".into(),
        };
        store.record_review(&lease, &review, 30).unwrap();
        store.attach_pr(&lease, 42, 31).unwrap();
        let create = store
            .begin_operation(&lease, OperationKind::CreatePr, &binding(), 32)
            .unwrap();
        let mut cp = store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        cp.binding.head = "head-b".into();
        store.checkpoint(&lease, &cp, 40).unwrap();
        assert!(store.current_reviews(&lease.workflow).unwrap().is_empty());
        assert_eq!(
            store.snapshot(&lease.workflow).unwrap().unwrap().pr,
            Some(42)
        );
        assert!(store.record_review(&lease, &review, 41).is_err());
        let recovered = store
            .begin_operation(&lease, OperationKind::CreatePr, &cp.binding, 42)
            .unwrap();
        assert_eq!(recovered.id, create.id);
        assert_eq!(recovered.binding, binding());
        assert_eq!(store.pending_operations(&lease.workflow).unwrap().len(), 1);
    }
    #[test]
    fn review_evidence_and_remote_receipts_are_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, lease) = setup(&dir.path().join("state.db"));
        let mut review = Review {
            reviewer: "codex:focused".into(),
            binding: binding(),
            approved: true,
            evidence: "review-receipt".into(),
        };
        store.record_review(&lease, &review, 30).unwrap();
        store.record_review(&lease, &review, 31).unwrap();
        review.approved = false;
        assert!(store.record_review(&lease, &review, 32).is_err());
        let op = store
            .begin_operation(&lease, OperationKind::MergePr, &binding(), 33)
            .unwrap();
        store
            .complete_operation(&lease, &op.id, "merge:abc", 34)
            .unwrap();
        store
            .complete_operation(&lease, &op.id, "merge:abc", 35)
            .unwrap();
        assert!(store
            .complete_operation(&lease, &op.id, "merge:different", 36)
            .is_err());
        assert!(store.attach_pr(&lease, 42, 37).is_ok());
        assert!(store.attach_pr(&lease, 43, 38).is_err());
    }
    #[test]
    fn epoch_budget_survives_candidate_commits_restart_and_fences_stale_worker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (mut store, lease) = setup(&path);
        assert!(store
            .admit_epoch_attempt(&lease, "acceptance-repair", "contract/base/runner", 2, 30)
            .unwrap());
        let mut checkpoint = store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        checkpoint.binding.head = "new-failed-candidate".into();
        store.checkpoint(&lease, &checkpoint, 31).unwrap();
        assert!(store
            .admit_epoch_attempt(&lease, "acceptance-repair", "contract/base/runner", 2, 32)
            .unwrap());
        drop(store);
        let mut store = WorkflowStore::open(&path).unwrap();
        let successor = store
            .claim(&lease.workflow, "new-worker", 1021, 1000)
            .unwrap()
            .unwrap();
        assert!(!store
            .admit_epoch_attempt(
                &successor,
                "acceptance-repair",
                "contract/base/runner",
                2,
                1022
            )
            .unwrap());
        assert!(store
            .admit_epoch_attempt(&lease, "acceptance-repair", "new-epoch", 2, 1023)
            .is_err());
        assert!(store
            .admit_epoch_attempt(&successor, "acceptance-repair", "new-epoch", 2, 1023)
            .unwrap());
    }

    #[test]
    fn admitted_provider_survives_restart_and_unknown_admission_clears_stale_identity() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,lease)=setup(&path);
        store.charge_admitted_model(&lease,"review",30,None,None,Some(submission::Provider::Claude),true).unwrap();
        store.charge_admitted_model(&lease,"review",31,None,None,Some(submission::Provider::Claude),true).unwrap();
        assert!(store.charge_admitted_model(&lease,"review",32,None,None,Some(submission::Provider::Codex),true).is_err());
        assert!(store.charge_admitted_model(&lease,"review",32,None,None,Some(submission::Provider::Claude),false).is_err());
        drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();
        let prior=store.progress_events(&lease.workflow).unwrap().pop().unwrap();
        assert_eq!(prior.actual_provider.as_deref(),Some("claude"));
        assert_eq!(prior.actual_provider_role.as_deref(),Some("reviewer"));
        store.charge_admitted_model(&lease,"unknown",33,None,None,None,false).unwrap();
        let latest=store.progress_events(&lease.workflow).unwrap().pop().unwrap();
        assert_eq!(latest.actual_provider,None,"unknown admission must not retain the preceding model's identity");
        assert_eq!(latest.actual_provider_role.as_deref(),Some("workflow"));
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,2);
        assert_eq!(store.events(&lease.workflow).unwrap().iter().filter(|(_,kind,_,_)|kind=="native_model_admitted").count(),2);
    }

    #[test]
    fn admitted_receipt_retains_exact_bounded_input_attribution() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,lease)=setup(&path);
        let input=binding();
        store.charge_admitted_model(&lease,"witness-call",30,None,Some(("witness-input",&input,1)),Some(submission::Provider::Codex),true).unwrap();
        drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();
        let admission:serde_json::Value=store.events(&lease.workflow).unwrap().into_iter()
            .find(|(_,kind,_,_)|kind=="native_model_admitted")
            .map(|(_,_,payload,_)|serde_json::from_str(&payload).unwrap()).unwrap();
        assert_eq!(admission["bounded"],serde_json::json!({"purpose":"witness-input","binding":input,"limit":1}),
            "the charged receipt must identify its input in the admission transaction");
        // Exact replay is free; the same charge cannot be attributed to another
        // input, allowance or unbounded call after a restart.
        store.charge_admitted_model(&lease,"witness-call",31,None,Some(("witness-input",&input,1)),Some(submission::Provider::Codex),true).unwrap();
        let mut changed=input.clone();changed.head="different-head".into();
        for bounded in [Some(("other-input",&input,1)),Some(("witness-input",&changed,1)),Some(("witness-input",&input,2)),None] {
            assert!(store.charge_admitted_model(&lease,"witness-call",32,None,bounded,Some(submission::Provider::Codex),true).is_err(),
                "original charge was silently assigned to a different native input");
        }
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,1);
        assert_eq!(store.events(&lease.workflow).unwrap().iter().filter(|(_,kind,_,_)|kind=="native_model_admitted").count(),1);
    }

    #[test]
    fn unanswered_baseline_native_call_blocks_admission_after_binding_change() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,lease)=setup(&path);
        let purpose=format!("baseline-witness-native-v1:{}","a".repeat(64));
        store.charge_admitted_model(&lease,"original-native-call",30,None,Some((&purpose,&binding(),1)),Some(submission::Provider::Codex),true).unwrap();
        // No response was returned. A changed head and a fresh controller
        // lease do not prove that the original native call did not run.
        let mut cp=store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        cp.binding.head="new-main-integrated-head".into();
        store.checkpoint(&lease,&cp,31).unwrap();
        drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();
        let next=store.claim(&lease.workflow,"restarted",1021,1000).unwrap().unwrap();
        let changed_purpose=format!("baseline-witness-native-v1:{}","b".repeat(64));
        for input in [&purpose,&changed_purpose] {
            assert!(store.charge_admitted_model(&next,"duplicate-native-call",1022,None,Some((input,&cp.binding,1)),Some(submission::Provider::Codex),true).is_err(),
                "binding or input changes bypassed custody of the original unanswered native call");
        }
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,1);
    }

    #[test]
    fn completed_baseline_native_custody_allows_new_input_but_never_a_second_charge_for_old_input() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,lease)=setup(&path);
        let purpose=format!("{BASELINE_NATIVE_PURPOSE_PREFIX}{}","a".repeat(64));
        let next_purpose=format!("{BASELINE_NATIVE_PURPOSE_PREFIX}{}","b".repeat(64));
        let (raw,proof)=baseline_native_response_keys(&purpose).unwrap();
        store.require_baseline_native_custody(&lease,&binding(),29).unwrap();
        store.charge_admitted_model(&lease,"first",30,None,Some((&purpose,&binding(),1)),Some(submission::Provider::Codex),true).unwrap();
        assert!(store.require_baseline_native_custody(&lease,&binding(),31).unwrap_err().is::<NativeScopeOutcomeUnresolved>());
        store.record_scope_stage_response(&lease,&binding(),&raw,"original reply",32).unwrap();
        assert!(store.require_baseline_native_custody(&lease,&binding(),33).is_err(),"half custody was accepted");
        // This synthetic private proof stands for storage custody only; the
        // consumer must separately reject it as invalid native provenance.
        store.record_scope_stage_response(&lease,&binding(),&proof,"private proof reference",34).unwrap();
        store.require_baseline_native_custody(&lease,&binding(),35).unwrap();
        let mut cp=store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        cp.binding.head="later-head".into();store.checkpoint(&lease,&cp,36).unwrap();
        assert!(store.charge_admitted_model(&lease,"duplicate",37,None,Some((&purpose,&cp.binding,1)),Some(submission::Provider::Codex),true).is_err());
        store.charge_admitted_model(&lease,"second",38,None,Some((&next_purpose,&cp.binding,1)),Some(submission::Provider::Claude),true).unwrap();
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,2);
        assert!(store.require_baseline_native_custody(&lease,&cp.binding,39).is_err());
        assert!(store.require_baseline_native_custody(&lease,&binding(),39).is_err(),"stale binding queried private custody");
    }

    #[test]
    fn qualification_evidence_derivation_preserves_dispatch_and_publication_fences() {
        for fault in ["none","paused","pending-publication","terminal","held","expired","wrong-binding"] {
            let dir=augmentagent_test_support::canonical_tempdir("autoship-qualification-evidence-").unwrap();let path=dir.path().join("state.db");
            let (mut store,lease)=setup(&path);let mut expected=binding();let mut now=40;
            match fault {
                "paused"=>{store.set_owner_pause(&lease.workflow,"owner",0,true,30).unwrap();},
                "pending-publication"=>{store.begin_operation(&lease,OperationKind::Push,&binding(),30).unwrap();},
                "terminal"|"held"=>{let mut checkpoint=store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
                    checkpoint.stage=if fault=="terminal" {Stage::Retired}else{Stage::Held};store.checkpoint(&lease,&checkpoint,30).unwrap();},
                "expired"=>now=2000,
                "wrong-binding"=>expected.contract="different-original-request".into(),
                _=>{},
            }
            let before=store.snapshot(&lease.workflow).unwrap();let events=store.events(&lease.workflow).unwrap();
            let called=std::cell::Cell::new(false);
            let result=store.with_qualification_evidence(&lease,&expected,now,|database,evidence| {
                called.set(true);assert_eq!(database,path.canonicalize().unwrap());assert_eq!(evidence.workflow(),lease.workflow);Ok(42)
            });
            assert_eq!(result.is_ok(),fault=="none","{fault} qualification fence changed: {result:?}");
            assert_eq!(called.get(),fault=="none","{fault} ran derivation before checking authority");
            assert_eq!(store.snapshot(&lease.workflow).unwrap(),before);assert_eq!(store.events(&lease.workflow).unwrap(),events);
        }
    }

    #[test]
    fn read_only_native_evidence_retains_its_admitted_binding_after_rotation() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,lease)=setup(&path);
        let original=binding();
        let purpose=format!("{BASELINE_NATIVE_PURPOSE_PREFIX}{}","a".repeat(64));
        let (raw,proof)=baseline_native_response_keys(&purpose).unwrap();
        store.charge_admitted_model(&lease,"original",30,None,Some((&purpose,&original,1)),Some(submission::Provider::Codex),true).unwrap();
        store.record_scope_stage_response_pair(&lease,&original,&raw,"retained reply",&proof,"retained proof",31).unwrap();
        let mut checkpoint=store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        checkpoint.binding.head="new-main-head".into();checkpoint.binding.contract="registered:new-contract".into();
        store.checkpoint(&lease,&checkpoint,32).unwrap();store.release(&lease,33).unwrap();drop(store);
        let store=WorkflowStore::open_read_only(&path).unwrap().unwrap();
        let before=store.snapshot(&lease.workflow).unwrap();let events=store.events(&lease.workflow).unwrap();
        let evidence=store.inspect_verifier_evidence(&lease.workflow);
        let admitted=evidence.native_admissions().unwrap();
        assert_eq!(admitted.len(),1);
        assert_eq!(admitted[0].binding,original,"native evidence was relabeled with the current binding");
        assert_eq!(admitted[0].custody.input,raw);
        assert_eq!(admitted[0].custody.response,"retained reply");
        assert_eq!(admitted[0].custody.provenance,"retained proof");
        assert_eq!(store.snapshot(&lease.workflow).unwrap(),before);
        assert_eq!(store.events(&lease.workflow).unwrap(),events);
        drop(store);
        let store=WorkflowStore::open(&path).unwrap();
        store.conn.execute("DELETE FROM resource_charge WHERE workflow=?1 AND id='original'",[&lease.workflow]).unwrap();
        assert!(store.inspect_verifier_evidence(&lease.workflow).native_admissions().is_err(),
            "read-only binding lookup bypassed the original admission's paid-custody checks");
    }

    #[test]
    fn baseline_native_admission_requires_actual_fresh_native_reviewer_attribution() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,lease)=setup(&path);
        let purpose=format!("{BASELINE_NATIVE_PURPOSE_PREFIX}{}","c".repeat(64));
        for (provider,reviewer) in [(None,true),(Some(submission::Provider::Codex),false)] {
            assert!(store.charge_admitted_model(&lease,"unqualified",30,None,Some((&purpose,&binding(),1)),provider,reviewer).is_err(),
                "non-native or builder admission was recorded as a baseline witness");
            store.require_baseline_native_custody(&lease,&binding(),31).unwrap();
            assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,0);
        }
        store.conn.execute_batch("CREATE TRIGGER refuse_scope_projection BEFORE INSERT ON workflow_progress_event BEGIN SELECT RAISE(ABORT,'projection refused'); END;").unwrap();
        assert!(store.charge_admitted_model(&lease,"refused",32,None,Some((&purpose,&binding(),1)),Some(submission::Provider::Codex),true).is_err());
        store.require_baseline_native_custody(&lease,&binding(),33).unwrap();
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,0);
        store.conn.execute_batch("DROP TRIGGER refuse_scope_projection;").unwrap();
        store.charge_admitted_model(&lease,"actual",34,None,Some((&purpose,&binding(),1)),Some(submission::Provider::Codex),true).unwrap();
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,1);
    }

    #[test]
    fn baseline_native_custody_loss_never_becomes_an_unused_admission() {
        for lost in ["counter","charge","admission","raw","proof"] {
            let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
            let (mut store,lease)=setup(&path);
            let purpose=format!("{BASELINE_NATIVE_PURPOSE_PREFIX}{}","a".repeat(64));
            let (raw,proof)=baseline_native_response_keys(&purpose).unwrap();
            store.charge_admitted_model(&lease,"original",30,None,Some((&purpose,&binding(),1)),Some(submission::Provider::Codex),true).unwrap();
            store.record_scope_stage_response_pair(&lease,&binding(),&raw,"observed text",&proof,"private reference",31).unwrap();
            store.require_baseline_native_custody(&lease,&binding(),32).unwrap();
            match lost {
                "counter"=>{store.conn.execute("DELETE FROM bounded_attempt WHERE workflow=?1",[&lease.workflow]).unwrap();},
                "charge"=>{store.conn.execute("DELETE FROM resource_charge WHERE workflow=?1",[&lease.workflow]).unwrap();},
                "admission"=>{store.conn.execute("DELETE FROM workflow_event WHERE workflow=?1 AND kind='native_model_admitted'",[&lease.workflow]).unwrap();},
                "raw"|"proof"=>{store.conn.execute("DELETE FROM scope_stage_response WHERE workflow=?1 AND key=?2",params![lease.workflow,if lost=="raw" {&raw}else{&proof}]).unwrap();},
                _=>unreachable!(),
            }
            drop(store);let mut store=WorkflowStore::open(&path).unwrap();
            assert!(store.require_baseline_native_custody(&lease,&binding(),33).is_err(),"lost {lost} was treated as no prior call");
            let next=format!("{BASELINE_NATIVE_PURPOSE_PREFIX}{}","b".repeat(64));
            assert!(store.charge_admitted_model(&lease,"replacement",34,None,Some((&next,&binding(),1)),Some(submission::Provider::Claude),true).is_err(),"lost {lost} allowed a replacement call");
            assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,1);
        }
    }

    #[test]
    fn unanswered_witness_blocks_other_native_purposes_but_retains_late_usage() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");let (mut store,lease)=setup(&path);
        let purpose=format!("{BASELINE_NATIVE_PURPOSE_PREFIX}{}","a".repeat(64));
        store.charge_admitted_model(&lease,"original",30,None,Some((&purpose,&binding(),1)),Some(submission::Provider::Codex),true).unwrap();
        for (bounded,reviewer) in [(None,false),(None,true),(Some(("amendment",&binding(),2)),true)] {
            assert!(store.charge_admitted_model(&lease,"replacement",31,None,bounded,Some(submission::Provider::Claude),reviewer).is_err(),
                "a builder, reviewer or amendment bypassed the original unanswered witness");
        }
        store.charge(&lease,"late-original-usage",ResourceCharge {tokens:17,wall_ms:5,model_calls:0},32).unwrap();
        let before=store.snapshot(&lease.workflow).unwrap().unwrap();assert_eq!((before.model_calls,before.tokens),(1,17));
        let (raw,proof)=baseline_native_response_keys(&purpose).unwrap();
        store.record_scope_stage_response_pair(&lease,&binding(),&raw,"original result",&proof,"private reference",33).unwrap();
        store.charge_admitted_model(&lease,"next",34,None,None,Some(submission::Provider::Claude),false).unwrap();
        let after=store.snapshot(&lease.workflow).unwrap().unwrap();assert_eq!((after.model_calls,after.tokens),(2,17));
    }

    #[test]
    fn admitted_provider_projection_failure_rolls_back_charge_and_bounded_budget() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("state.db");
        let (mut store,lease)=setup(&path);
        store.conn.execute_batch("CREATE TRIGGER refuse_progress BEFORE INSERT ON workflow_progress_event BEGIN SELECT RAISE(ABORT,'projection refused'); END;").unwrap();
        assert!(store.charge_admitted_model(&lease,"call",30,None,Some(("component",&binding(),1)),Some(submission::Provider::Codex),false).is_err());
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,0);
        assert!(!store.events(&lease.workflow).unwrap().iter().any(|(_,kind,_,_)|kind=="native_model_admitted"));
        store.conn.execute_batch("DROP TRIGGER refuse_progress;").unwrap();
        store.charge_admitted_model(&lease,"call",31,None,Some(("component",&binding(),1)),Some(submission::Provider::Codex),false).unwrap();
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().model_calls,1);
        assert!(store.charge_admitted_model(&lease,"extra",32,None,Some(("component",&binding(),1)),Some(submission::Provider::Codex),false).is_err());
    }

    #[test]
    fn charge_receipts_are_idempotent_and_attempt_limits_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (mut store, lease) = setup(&path);
        let charge = ResourceCharge {
            wall_ms: 3 * 60 * 60 * 1000,
            model_calls: 2,
            tokens: 300,
        };
        store.charge(&lease, "timed-out-stage", charge, 30).unwrap();
        store.charge(&lease, "timed-out-stage", charge, 31).unwrap();
        assert!(store
            .admit_attempt(&lease, "adjudication", &binding(), 2, 32)
            .unwrap());
        drop(store);
        let mut store = WorkflowStore::open(&path).unwrap();
        assert!(store
            .admit_attempt(&lease, "adjudication", &binding(), 2, 33)
            .unwrap());
        assert!(!store
            .admit_attempt(&lease, "adjudication", &binding(), 2, 34)
            .unwrap());
        let snapshot = store.snapshot(&lease.workflow).unwrap().unwrap();
        assert_eq!(
            (
                snapshot.attempts,
                snapshot.wall_ms,
                snapshot.model_calls,
                snapshot.tokens
            ),
            (1, charge.wall_ms, 2, 300)
        );
        assert!(store
            .charge(&lease, "timed-out-stage", ResourceCharge::default(), 35)
            .is_err());
    }
    #[test]
    fn independent_connections_claim_once_and_preserve_unrelated_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let mut store = WorkflowStore::open(&path).unwrap();
        store
            .register("owner/repo#1", "branch", binding(), 10)
            .unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|n| {
                let path = path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut store = WorkflowStore::open(&path).unwrap();
                    barrier.wait();
                    let lease = store
                        .claim("owner/repo#1", &format!("worker-{n}"), 20, 1000)
                        .unwrap();
                    store
                        .register(&format!("owner/repo#{}", n + 2), "other", binding(), 30)
                        .unwrap();
                    lease
                })
            })
            .collect();
        let winners = threads
            .into_iter()
            .filter_map(|t| t.join().unwrap())
            .count();
        assert_eq!(winners, 1);
        for n in 2..10 {
            assert!(store
                .snapshot(&format!("owner/repo#{n}"))
                .unwrap()
                .is_some());
        }
    }
    #[test]
    fn rolled_back_stage_does_not_leak_partial_record_or_audit_event() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, lease) = setup(&dir.path().join("state.db"));
        let before = store.events(&lease.workflow).unwrap();
        {
            let tx = store
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            tx.execute("UPDATE workflow SET pr=99 WHERE id=?1", [&lease.workflow])
                .unwrap();
            event(&tx, &lease.workflow, lease.generation, "partial", "", 30).unwrap();
        }
        assert_eq!(store.snapshot(&lease.workflow).unwrap().unwrap().pr, None);
        assert_eq!(store.events(&lease.workflow).unwrap(), before);
    }
    #[test]
    fn terminal_and_scheduled_work_cannot_be_claimed_early() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, lease) = setup(&dir.path().join("state.db"));
        let mut cp = store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        cp.stage = Stage::Held;
        cp.next.eligible_at_ms = 5000;
        store.checkpoint(&lease, &cp, 30).unwrap();
        store.release(&lease, 31).unwrap();
        assert!(store
            .claim(&lease.workflow, "other", 1000, 100)
            .unwrap()
            .is_none());
        let lease = store
            .claim(&lease.workflow, "other", 5000, 100)
            .unwrap()
            .unwrap();
        cp.stage = Stage::Merged;
        store.checkpoint(&lease, &cp, 5001).unwrap();
        store.release(&lease, 5002).unwrap();
        assert!(store
            .claim(&lease.workflow, "third", 6000, 100)
            .unwrap()
            .is_none());
    }
    #[test]
    fn evidence_change_invalidates_review_without_changing_head() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, lease) = setup(&dir.path().join("state.db"));
        store
            .record_review(
                &lease,
                &Review {
                    reviewer: "codex".into(),
                    binding: binding(),
                    approved: true,
                    evidence: "receipt".into(),
                },
                30,
            )
            .unwrap();
        let mut cp = store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        cp.binding.evidence_hash = "new-base-or-environment".into();
        store.checkpoint(&lease, &cp, 31).unwrap();
        assert!(store.current_reviews(&lease.workflow).unwrap().is_empty());
    }
    #[test]
    fn state_file_is_private_and_symlinks_are_rejected() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        WorkflowStore::open(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let link = dir.path().join("link.db");
        symlink(&path, &link).unwrap();
        assert!(WorkflowStore::open(&link).is_err());
        assert!(WorkflowStore::open_read_only(&link).is_err());
        let hardlink=dir.path().join("hardlink.db");
        std::fs::hard_link(&path,&hardlink).unwrap();
        assert!(WorkflowStore::open(&hardlink).is_err());
        assert!(WorkflowStore::open_read_only(&hardlink).is_err());
        std::fs::remove_file(hardlink).unwrap();
        std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(WorkflowStore::open_read_only(&path).is_err());
        drop(WorkflowStore::open(&path).unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode()&0o777,0o600);
        assert!(WorkflowStore::open_read_only(&path).unwrap().is_some());
        assert!(WorkflowStore::open_read_only(&dir.path().join("missing.db")).unwrap().is_none());
    }
    // Invoked in a separate test process by crash_releases_sqlite_transaction.
    // Exiting bypasses Rust Drop, exercising SQLite crash recovery rather than
    // merely testing transaction RAII rollback.
    #[test]
    fn episode_process_crash_worker() {
        let Some(path) = std::env::var_os("AUGMENTAGENT_EPISODE_CRASH_DB") else {
            return;
        };
        let phase = std::env::var("AUGMENTAGENT_EPISODE_CRASH_PHASE").unwrap();
        let (mut store, lease) = setup(Path::new(&path));
        let observation = crate::autoship_episode::Observation {
            receipt: "review-before-crash".into(),
            epoch: "epoch".into(),
            candidate: crate::autoship_episode::Candidate {
                binding: binding(),
                tests_passed: true,
                guards_passed: true,
                verified_criteria: 1,
                open_findings: ["finding".into()].into_iter().collect(),
                lines_changed: 1,
            },
            review_complete: true,
            contradictory_requirements: false,
            infrastructure_failed: false,
            autonomous_merge_observed: false,
        };
        store.observe_episode(&lease, &observation, 30).unwrap();
        store
            .admit_episode_action(&lease, "epoch", "rescope", 31)
            .unwrap();
        if phase != "prepared" {
            store
                .checkpoint_episode_dispatch(&lease, "epoch", "rescope", "scope_dispatch", "{}", 32)
                .unwrap();
            store
                .checkpoint_episode_dispatch(
                    &lease,
                    "epoch",
                    "rescope",
                    "scope_complete",
                    r#"{"plan":"durable-plan"}"#,
                    33,
                )
                .unwrap();
        }
        if phase == "repair_dispatch" {
            store
                .checkpoint_episode_dispatch(
                    &lease,
                    "epoch",
                    "rescope",
                    "repair_dispatch",
                    r#"{"plan":"durable-plan"}"#,
                    34,
                )
                .unwrap();
        }
        // No destructor or graceful release: the parent must recover exactly
        // the last committed phase and fence this dead worker after expiry.
        std::process::exit(73);
    }

    #[test]
    fn process_death_preserves_unlaunched_plans_and_uncertain_dispatch() {
        let test_name = format!(
            "{}::episode_process_crash_worker",
            module_path!().split_once("::").unwrap().1
        );
        for phase in ["prepared", "scope_complete", "repair_dispatch"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.db");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test_name, "--nocapture"])
                .env("AUGMENTAGENT_EPISODE_CRASH_DB", &path)
                .env("AUGMENTAGENT_EPISODE_CRASH_PHASE", phase)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(73),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut store = WorkflowStore::open(&path).unwrap();
            let recovered = store.episode_dispatch("owner/repo#1", "epoch").unwrap();
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].1, phase);
            if phase != "prepared" {
                assert!(recovered[0].2.contains("durable-plan"));
            }
            assert!(store
                .claim("owner/repo#1", "successor", 100, 1000)
                .unwrap()
                .is_none());
            let lease = store
                .claim("owner/repo#1", "successor", 1021, 1000)
                .unwrap()
                .unwrap();
            if phase == "repair_dispatch" {
                assert!(store
                    .checkpoint_episode_dispatch(
                        &lease,
                        "epoch",
                        "rescope",
                        "repair_dispatch",
                        "{}",
                        1022
                    )
                    .is_err());
                store
                    .checkpoint_episode_dispatch(
                        &lease,
                        "epoch",
                        "rescope",
                        "reconciled",
                        r#"{"review_receipt":"verified-after-death"}"#,
                        1023,
                    )
                    .unwrap();
            } else {
                store
                    .checkpoint_episode_dispatch(
                        &lease,
                        "epoch",
                        "rescope",
                        "repair_dispatch",
                        &recovered[0].2,
                        1022,
                    )
                    .unwrap();
            }
        }
    }

    #[test]
    fn crash_worker() {
        let Some(path) = std::env::var_os("AUGMENTAGENT_WORKFLOW_CRASH_TEST_DB") else {
            return;
        };
        let mut store = WorkflowStore::open(Path::new(&path)).unwrap();
        let tx = store
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute("UPDATE workflow SET pr=99 WHERE id='owner/repo#1'", [])
            .unwrap();
        event(&tx, "owner/repo#1", 1, "uncommitted", "", 50).unwrap();
        std::process::exit(73);
    }

    #[test]
    fn crash_releases_sqlite_transaction_without_partial_publication() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (store, lease) = setup(&path);
        let before = store.events(&lease.workflow).unwrap();
        let test_name = format!(
            "{}::crash_worker",
            module_path!().split_once("::").unwrap().1
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test_name, "--nocapture"])
            .env("AUGMENTAGENT_WORKFLOW_CRASH_TEST_DB", &path)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(73),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        drop(store);
        let mut recovered = WorkflowStore::open(&path).unwrap();
        assert_eq!(
            recovered.snapshot(&lease.workflow).unwrap().unwrap().pr,
            None
        );
        assert_eq!(recovered.events(&lease.workflow).unwrap(), before);
        recovered.attach_pr(&lease, 42, 51).unwrap();
    }

    #[test]
    fn productive_stage_can_continue_beyond_six_hours() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = WorkflowStore::open(&dir.path().join("state.db")).unwrap();
        store
            .register("owner/repo#1", "branch", binding(), 10)
            .unwrap();
        let lease = store
            .claim("owner/repo#1", "worker", 20, 60_000)
            .unwrap()
            .unwrap();
        for minute in 1..=361 {
            let now = 20 + minute * 30_000;
            store.heartbeat(&lease, now, 60_000).unwrap();
        }
        // Continue renewing through hour seven; no whole-run TTL exists.
        for minute in 362..=841 {
            let now = 20 + minute * 30_000;
            store.heartbeat(&lease, now, 60_000).unwrap();
        }
        let now = 20 + 841 * 30_000;
        let mut cp = store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;
        cp.stage = Stage::Verify;
        cp.evidence = vec!["long-build-success".into()];
        store.checkpoint(&lease, &cp, now).unwrap();
        assert_eq!(
            store
                .snapshot(&lease.workflow)
                .unwrap()
                .unwrap()
                .progress_at_ms,
            now
        );
    }
    #[test]
    fn publication_alias_survives_restart_and_other_prs_for_same_issue_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (mut store, lease) = setup(&path);
        store
            .attach_pr_in_repo(&lease, "Owner/Repo", 42, 30)
            .unwrap();
        drop(store);
        let mut store = WorkflowStore::open(&path).unwrap();
        assert_eq!(
            store.resolve_pr("owner/repo", 42).unwrap().as_deref(),
            Some("owner/repo#1")
        );
        let other = pr_workflow_id("owner/repo", 43).unwrap();
        store.register(&other, "second-fix", binding(), 31).unwrap();
        let other_lease = store
            .claim(&other, "second-worker", 32, 1000)
            .unwrap()
            .unwrap();
        store
            .attach_pr_in_repo(&other_lease, "owner/repo", 43, 33)
            .unwrap();
        assert!(store
            .attach_pr_in_repo(&other_lease, "owner/repo", 42, 34)
            .is_err());
        assert_eq!(store.resolve_pr("owner/repo", 43).unwrap(), Some(other));
    }
}

#[cfg(test)]
mod observation_accounting_tests {
    use super::*;
    fn binding() -> Binding { Binding {head:"head".into(),contract:"contract".into(),evidence_hash:"evidence".into()} }
    #[test]
    fn bounded_native_admission_rolls_back_quota_refusal_and_retains_started_calls() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("ledger.db");
        let mut store=WorkflowStore::open(&path).unwrap();let id="autoship-observation/bounded";
        store.register(id,"probe",binding(),1).unwrap();
        let lease=store.claim(id,"first",2,1000).unwrap().unwrap();
        for _ in 0..5 {assert!(store.charge_bounded_call(&lease,"refused",3,Some(0),"component",&binding(),2).is_err());}
        assert_eq!(store.snapshot(id).unwrap().unwrap().model_calls,0);
        store.charge_bounded_call(&lease,"started-lost-response",4,Some(10),"component",&binding(),2).unwrap();
        store.charge_bounded_call(&lease,"started-lost-response",5,Some(10),"component",&binding(),2).unwrap();
        store.release(&lease,6).unwrap();drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();let next=store.claim(id,"next",7,1000).unwrap().unwrap();
        store.charge_bounded_call(&next,"malformed-response",8,Some(10),"component",&binding(),2).unwrap();
        assert!(store.charge_bounded_call(&next,"exhausted",9,Some(10),"component",&binding(),2).is_err());
        assert_eq!(store.snapshot(id).unwrap().unwrap().model_calls,2);
        assert_eq!(store.events(id).unwrap().iter().filter(|(_,kind,_,_)|kind=="native_attempt_started").count(),2);
    }
    #[test]
    fn calibration_day_budget_counts_lost_dispatches_across_restart_and_rebinding() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("ledger.db");
        let id="autoship-observation/calibration-day";
        let mut store=WorkflowStore::open(&path).unwrap();store.register(id,"probe",binding(),1).unwrap();
        let lease=store.claim(id,"first",2,1000).unwrap().unwrap();
        assert!(store.charge_bounded_call(&lease,"not-admitted",3,Some(0),"triage-calibration-day:0",&binding(),2).is_err());
        assert_eq!(store.snapshot(id).unwrap().unwrap().model_calls,0);
        store.charge_bounded_call(&lease,"lost-response",4,Some(12),"triage-calibration-day:0",&binding(),2).unwrap();
        store.release(&lease,5).unwrap();drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();let lease=store.claim(id,"recovered",6,1000).unwrap().unwrap();
        let mut checkpoint=store.snapshot(id).unwrap().unwrap().checkpoint;
        checkpoint.binding.evidence_hash="recovered-audit-generation".into();
        store.checkpoint(&lease,&checkpoint,7).unwrap();
        store.charge_bounded_call(&lease,"second-lost-response",8,Some(12),"triage-calibration-day:0",&checkpoint.binding,2).unwrap();
        assert!(store.charge_bounded_call(&lease,"third-refused",9,Some(12),"triage-calibration-day:0",&checkpoint.binding,2).is_err());
        assert_eq!(store.snapshot(id).unwrap().unwrap().model_calls,2);
    }
    #[test]
    fn observations_are_charged_once_bounded_and_subordinate_to_shipping() {
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("ledger.db");
        let mut store=WorkflowStore::open(&path).unwrap();
        let observation="autoship-observation/replay";
        store.register(observation,"probe",binding(),1).unwrap();
        let lease=store.claim(observation,"probe-owner",2,1000).unwrap().unwrap();
        let cost=||ResourceCharge {model_calls:1,..Default::default()};
        store.charge_observation(&lease,"call1",cost(),3,2).unwrap();
        store.charge_observation(&lease,"call1",cost(),4,2).unwrap();
        assert_eq!(store.snapshot(observation).unwrap().unwrap().model_calls,1);
        store.register("owner/repo#1","shipping",binding(),5).unwrap();
        let shipping=store.claim("owner/repo#1","builder",6,1000).unwrap().unwrap();
        assert!(!store.observation_available(7,1,2).unwrap());
        assert!(store.charge_observation(&lease,"blocked",cost(),7,2).is_err());
        assert_eq!(store.snapshot(observation).unwrap().unwrap().model_calls,1);
        // Shipping work retains its own budget; diagnostic exhaustion cannot block it.
        store.charge(&shipping,"real-builder-call",cost(),8).unwrap();
        store.release(&shipping,9).unwrap();
        store.charge_observation(&lease,"call2",cost(),10,2).unwrap();
        assert!(store.charge_observation(&lease,"call3",cost(),11,2).is_err());
        store.release(&lease,12).unwrap();
        drop(store);
        let mut store=WorkflowStore::open(&path).unwrap();
        assert!(!store.observation_available(13,1,2).unwrap());
        assert!(store.observation_available(86_400_001,1,2).unwrap());
        let again=store.claim(observation,"next-day",86_400_001,1000).unwrap().unwrap();
        store.charge_observation(&again,"call3",cost(),86_400_002,2).unwrap();
        assert_eq!(store.snapshot(observation).unwrap().unwrap().model_calls,3);
        assert_eq!(store.events(observation).unwrap().iter().filter(|(_,kind,_,_)|kind=="resource_charged").count(),3);
    }
    #[test]
    fn complete_probe_reservation_survives_midflight_shipping_and_midnight() {
        let dir=tempfile::tempdir().unwrap(); let path=dir.path().join("ledger.db");
        let mut store=WorkflowStore::open(&path).unwrap();
        let id="autoship-canary/probe#840";
        store.register(id,"probe",binding(),1).unwrap();
        let probe=store.claim(id,"probe",2,100_000_000).unwrap().unwrap();
        store.register("owner/repo#1","shipping",binding(),3).unwrap();
        let shipping=store.claim("owner/repo#1","builder",4,100_000_000).unwrap().unwrap();
        assert!(!store.reserve_observation(&probe,11,12,5,false).unwrap());
        assert_eq!(store.snapshot(id).unwrap().unwrap().model_calls,0,"free deferral cannot charge or pass a probe");
        // After a controller-recorded full day of starvation, bounded parallel
        // admission may proceed without delaying or charging shipping capacity.
        assert!(store.reserve_observation(&probe,11,12,6,true).unwrap());
        let cost=||ResourceCharge {model_calls:1,..Default::default()};
        for i in 0..10 { store.charge_observation(&probe,&format!("call-{i}"),cost(),10+i,12).unwrap(); }
        store.charge_observation(&probe,"call-last",cost(),86_400_001,12).unwrap();
        assert!(store.charge_observation(&probe,"overflow",cost(),86_400_002,12).is_err());
        assert_eq!(store.snapshot(id).unwrap().unwrap().model_calls,11);
        store.charge(&shipping,"shipping-call",cost(),86_400_003).unwrap();
        store.release(&shipping,86_400_004).unwrap();
        store.release(&probe,86_400_005).unwrap();
        assert!(store.observation_available(86_400_006,11,12).unwrap());
    }

}

#[path = "autoship_pr_readoption.rs"]
mod pr_readoption;
