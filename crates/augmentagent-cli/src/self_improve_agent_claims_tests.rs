use super::*;
use crate::autoship_workflow::{Binding, Checkpoint, NextAction, Stage, WorkflowStore};
use std::sync::Mutex;

fn issue(number: u64, labels: &[&str], assignees: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "number": number, "state": "open", "title": "Synthetic", "body": "Synthetic request.",
        "labels": labels.iter().map(|l| serde_json::json!({"name": l})).collect::<Vec<_>>(),
        "assignees": assignees.iter().map(|a| serde_json::json!({"login": a})).collect::<Vec<_>>(),
        "user": {"login": "fixture-owner"}, "author_association": "OWNER",
    })
}

// --- labels ----------------------------------------------------------------

#[test]
fn ci_agent_issues_are_never_taken() {
    for label in ["ci-agent", "ci-agent-fixing", "CI-Agent"] {
        assert!(label_skip(&issue(1, &[label], &[])).is_some(), "{label}");
        assert!(
            label_skip(&issue(1, &[label, OPT_IN_LABEL], &[])).is_some(),
            "{label}: opt-in does not override CI-Agent"
        );
    }
}

#[test]
fn qa_agent_issues_need_the_autoship_opt_in() {
    assert!(label_skip(&issue(1, &["qa-agent"], &[])).is_some());
    assert!(label_skip(&issue(1, &["qa-agent", "bug"], &[])).is_some());
    assert_eq!(label_skip(&issue(1, &["qa-agent", "autoship"], &[])), None);
    assert_eq!(label_skip(&issue(1, &["QA-Agent", "Autoship"], &[])), None);
}

#[test]
fn both_routing_labels_and_the_ci_agent_branch_route_away() {
    let pr = |labels: &[&str], branch: &str| {
        let mut row = issue(1, labels, &[]);
        row["headRefName"] = branch.into();
        row
    };
    assert_eq!(routed_away(&issue(1, &["bug"], &[])), None);
    assert_eq!(routed_away(&pr(&[], "feat/ci-agent/x")), None);
    assert_eq!(
        routed_away(&issue(1, &["Autoship-Manual"], &[])),
        Some(RoutedAway::Manual)
    );
    for owned in [
        issue(1, &["ci-agent"], &[]),
        pr(&["CI-Agent"], "feat/x"),
        pr(&[], "ci-agent/issue-7-1"),
        // The CI agent's claim is never weakened by the manual label.
        pr(&["autoship-manual"], "ci-agent/issue-7-1"),
        issue(1, &["autoship-manual", "ci-agent-fixing"], &[]),
    ] {
        assert_eq!(routed_away(&owned), Some(RoutedAway::CiAgent), "{owned}");
    }
}

#[test]
fn ordinary_issues_have_no_label_skip() {
    assert_eq!(label_skip(&issue(1, &[], &[])), None);
    assert_eq!(label_skip(&issue(1, &["bug", "autoship"], &[])), None);
    // Our own working label is not another agent's claim.
    assert_eq!(label_skip(&issue(1, &[WORKING_LABEL], &[])), None);
    assert_eq!(label_skip(&serde_json::json!({"number": 1})), None);
}

#[test]
fn the_picker_inventory_drops_other_agents_issues() {
    let rows = serde_json::json!([
        issue(6, &["ci-agent"], &[]),
        issue(5, &["ci-agent-fixing"], &[]),
        issue(4, &["qa-agent"], &[]),
        issue(3, &["qa-agent", "autoship"], &[]),
        issue(2, &[], &[]),
    ]);
    let kept: Vec<u64> = rest_issue_candidates(&rows)
        .into_iter()
        .map(|i| i.number)
        .collect();
    assert_eq!(kept, vec![3, 2]);
}

// --- assignees -------------------------------------------------------------

#[test]
fn an_issue_assigned_to_someone_else_is_taken() {
    assert_eq!(
        foreign_assignees(&issue(1, &[], &["teammate"]), Some("autoship-bot")),
        vec!["teammate".to_string()]
    );
    assert_eq!(
        foreign_assignees(
            &issue(1, &[], &["autoship-bot", "teammate"]),
            Some("autoship-bot")
        ),
        vec!["teammate".to_string()]
    );
}

#[test]
fn an_issue_assigned_to_autoship_or_nobody_is_free() {
    assert!(foreign_assignees(&issue(1, &[], &[]), Some("autoship-bot")).is_empty());
    assert!(foreign_assignees(&issue(1, &[], &["Autoship-Bot"]), Some("autoship-bot")).is_empty());
    assert!(foreign_assignees(&serde_json::json!({"number": 1}), Some("autoship-bot")).is_empty());
    assert!(
        foreign_assignees(&serde_json::json!({"number": 1, "assignees": null}), None).is_empty()
    );
}

#[test]
fn with_the_autoship_account_unknown_every_assignee_is_foreign() {
    assert_eq!(
        foreign_assignees(&issue(1, &[], &["autoship-bot"]), None),
        vec!["autoship-bot".to_string()]
    );
}

#[test]
fn the_legacy_single_assignee_field_counts() {
    let row = serde_json::json!({"number": 1, "assignee": {"login": "teammate"}});
    assert_eq!(
        foreign_assignees(&row, Some("autoship-bot")),
        vec!["teammate".to_string()]
    );
}

#[test]
fn foreign_assigned_maps_open_issues_only() {
    let mut pr = issue(9, &[], &["teammate"]);
    pr["pull_request"] = serde_json::json!({});
    let rows = serde_json::json!([
        issue(3, &[], &["teammate"]),
        issue(2, &[], &["autoship-bot"]),
        issue(1, &[], &[]),
        pr
    ]);
    let taken = foreign_assigned(&rows, Some("autoship-bot"));
    assert_eq!(taken.keys().copied().collect::<Vec<_>>(), vec![3]);
}

// --- closing keywords --------------------------------------------------------

#[test]
fn every_closing_keyword_closes_the_issue_case_insensitively() {
    for keyword in [
        "fix", "fixes", "fixed", "close", "closes", "closed", "resolve", "resolves", "resolved",
    ] {
        for spelled in [
            keyword.to_string(),
            keyword.to_ascii_uppercase(),
            format!("{}{}", keyword[..1].to_ascii_uppercase(), &keyword[1..]),
        ] {
            assert!(
                closes_issue(&format!("{spelled} #42"), "owner/repo", 42),
                "{spelled}"
            );
            assert!(
                closes_issue(&format!("Some text.\n\n{spelled}: #42\n"), "owner/repo", 42),
                "{spelled}:"
            );
        }
    }
}

#[test]
fn qualified_and_url_references_close_only_this_repository() {
    assert!(closes_issue("Fixes owner/repo#42", "owner/repo", 42));
    assert!(closes_issue("fixes Owner/Repo#42", "owner/repo", 42));
    assert!(closes_issue(
        "Closes https://github.com/owner/repo/issues/42",
        "owner/repo",
        42
    ));
    assert!(!closes_issue("Fixes elsewhere/repo#42", "owner/repo", 42));
    assert!(!closes_issue(
        "Closes https://github.com/elsewhere/repo/issues/42",
        "owner/repo",
        42
    ));
}

#[test]
fn mentions_without_a_closing_keyword_do_not_close() {
    for text in [
        "See #42",
        "Related to #42",
        "prefix #42",
        "suffix #42",
        "fixing #42",
        "hotfix #42",
        "Fixes #421",
        "Fixes #4",
        "Fixes # 42",
        "fixes#42",
        "",
    ] {
        assert!(!closes_issue(text, "owner/repo", 42), "{text:?}");
    }
    assert!(closes_issue("Fixes #4, fixes #42.", "owner/repo", 42));
    assert!(closes_issue("(fixes #42)", "owner/repo", 42));
}

fn pr(number: u64, branch: &str, title: &str, body: &str) -> serde_json::Value {
    serde_json::json!({"number": number, "headRefName": branch, "isCrossRepository": false, "title": title, "body": body,
        "author": {"login": "someone"}})
}

#[test]
fn an_open_pr_from_another_branch_that_closes_the_issue_claims_it() {
    let prs = serde_json::json!([
        pr(77, "fix/widget", "Widget", "Fixes #42"),
        pr(78, "feature/x", "Closes #42 too", "")
    ]);
    assert_eq!(
        closing_pr_claims(&prs, "owner/repo", 42, None).unwrap(),
        BTreeSet::from([77, 78])
    );
    assert!(closing_pr_claims(&prs, "owner/repo", 43, None)
        .unwrap()
        .is_empty());
}

#[test]
fn autoship_branches_and_the_issues_own_pr_are_not_claims() {
    let prs = serde_json::json!([
        pr(70, "agent-fix/issue-42", "Fix", "Fixes #42"),
        pr(71, "agent-baseline/current", "Baseline", "fixes #42"),
        pr(72, "autoship-canary/probe", "Canary", "fixes #42"),
        pr(73, "fix/adopted", "Adopted", "Fixes #42"),
    ]);
    assert!(closing_pr_claims(&prs, "owner/repo", 42, Some(73))
        .unwrap()
        .is_empty());
    assert_eq!(
        closing_pr_claims(&prs, "owner/repo", 42, None).unwrap(),
        BTreeSet::from([73])
    );
}

#[test]
fn a_fork_using_an_autoship_branch_name_still_claims() {
    let mut fork = pr(80, "agent-fix/issue-42", "Fix", "Fixes #42");
    fork["isCrossRepository"] = true.into();
    assert_eq!(
        closing_pr_claims(&serde_json::json!([fork]), "owner/repo", 42, None).unwrap(),
        BTreeSet::from([80])
    );
}

#[test]
fn a_malformed_pr_inventory_is_an_error_not_an_empty_answer() {
    assert!(closing_pr_claims(
        &serde_json::json!({"message": "rate limited"}),
        "owner/repo",
        42,
        None
    )
    .is_err());
    assert!(closing_pr_claims(
        &serde_json::json!([{"headRefName": "x"}]),
        "owner/repo",
        42,
        None
    )
    .is_err());
    // A null body is an ordinary empty body.
    let mut empty = pr(81, "fix/x", "Fixes #42", "");
    empty["body"] = serde_json::Value::Null;
    assert_eq!(
        closing_pr_claims(&serde_json::json!([empty]), "owner/repo", 42, None).unwrap(),
        BTreeSet::from([81])
    );
}

// --- `autoship-working` ------------------------------------------------------

fn checkpoint(stage: Stage, reason: &str, action: &str) -> Checkpoint {
    Checkpoint {
        stage,
        binding: Binding {
            head: "a".repeat(40),
            contract: "contract".into(),
            evidence_hash: "evidence".into(),
        },
        evidence: vec![],
        next: NextAction {
            reason: reason.into(),
            action: action.into(),
            eligible_at_ms: 0,
        },
    }
}

#[test]
fn working_follows_the_workflow_stage() {
    for stage in [
        Stage::Intake,
        Stage::Scope,
        Stage::Build,
        Stage::Verify,
        Stage::Review,
        Stage::Reconcile,
        Stage::Publish,
        Stage::AwaitChecks,
        Stage::Merge,
    ] {
        assert!(
            working(&checkpoint(stage, "in_progress", "continue")),
            "{stage:?}"
        );
    }
    for stage in [Stage::Merged, Stage::Retired] {
        assert!(
            !working(&checkpoint(stage, "complete", "complete")),
            "{stage:?}"
        );
    }
    assert!(
        !working(&checkpoint(Stage::Held, "owner-triage", "await_owner_reply")),
        "held for a person"
    );
    assert!(
        working(&checkpoint(
            Stage::Held,
            "review-recovery-required",
            "resume_preserved_work"
        )),
        "self-resuming review hold"
    );
    assert!(
        !working(&checkpoint(
            Stage::Scope,
            "readiness_assessment_invalid",
            "await_readiness_input_change"
        )),
        "parked until the issue changes"
    );
}

/// The store refuses symlinked paths, and macOS temp directories are behind one.
fn db() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("workflow.db");
    (dir, path)
}

fn workflow(path: &Path, issue: u64, stage: Stage, reason: &str, action: &str) {
    let id = crate::autoship_workflow::workflow_id("owner/repo", issue).unwrap();
    let mut store = WorkflowStore::open(path).unwrap();
    if store.snapshot(&id).unwrap().is_none() {
        let binding = Binding {
            head: "a".repeat(40),
            contract: "contract".into(),
            evidence_hash: "evidence".into(),
        };
        store
            .register(&id, &format!("agent-fix/issue-{issue}"), binding, 1)
            .unwrap();
    }
    drop(store);
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "UPDATE workflow SET checkpoint=?1 WHERE id=?2",
        rusqlite::params![
            serde_json::to_string(&checkpoint(stage, reason, action)).unwrap(),
            id
        ],
    )
    .unwrap();
}

#[test]
fn issue_workflows_reads_this_repositorys_issue_workflows() {
    let (_dir, path) = db();
    assert_eq!(
        issue_workflows(&path, "owner/repo").unwrap(),
        (BTreeSet::new(), BTreeSet::new()),
        "no store yet"
    );
    workflow(&path, 1, Stage::Build, "building", "build");
    workflow(&path, 2, Stage::Merged, "merged", "complete");
    workflow(&path, 3, Stage::Held, "owner-triage", "await_owner_reply");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE workflow SET checkpoint='{broken' WHERE id='owner/repo#3'",
        [],
    )
    .unwrap();
    let mut store = WorkflowStore::open(&path).unwrap();
    let binding = Binding {
        head: "a".repeat(40),
        contract: "contract".into(),
        evidence_hash: "evidence".into(),
    };
    store
        .register("elsewhere/repo#4", "agent-fix/issue-4", binding.clone(), 1)
        .unwrap();
    store
        .register("owner/repo/pr/5", "fix/x", binding, 1)
        .unwrap();
    assert_eq!(
        issue_workflows(&path, "Owner/Repo").unwrap(),
        (BTreeSet::from([1]), BTreeSet::from([3]))
    );
}

#[derive(Default)]
struct Fake {
    rows: Mutex<Vec<serde_json::Value>>,
    ensured: Mutex<u32>,
    adds: Mutex<Vec<u64>>,
    removes: Mutex<Vec<u64>>,
    fail_add: std::sync::atomic::AtomicBool,
    unavailable: std::sync::atomic::AtomicBool,
}
impl Fake {
    fn open(&self, number: u64, labelled: bool) {
        let mut rows = self.rows.lock().unwrap();
        rows.retain(|r| r["number"] != number);
        rows.push(issue(
            number,
            if labelled { &[WORKING_LABEL] } else { &[] },
            &[],
        ));
    }
    fn close(&self, number: u64) {
        self.rows.lock().unwrap().retain(|r| r["number"] != number);
    }
    fn labelled(&self, number: u64) -> bool {
        self.rows
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["number"] == number && labelled(r, WORKING_LABEL))
    }
    fn writes(&self) -> (Vec<u64>, Vec<u64>) {
        (
            self.adds.lock().unwrap().clone(),
            self.removes.lock().unwrap().clone(),
        )
    }
}
#[async_trait::async_trait]
impl Github for Fake {
    async fn issues(&self) -> Option<gh_budget::OpenIssues> {
        if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        gh_budget::OpenIssues::from_rows(self.rows.lock().unwrap().clone())
    }
    async fn ensure_label(&self) -> Result<()> {
        *self.ensured.lock().unwrap() += 1;
        Ok(())
    }
    async fn add(&self, issue: u64) -> Result<()> {
        if self.fail_add.load(std::sync::atomic::Ordering::SeqCst) {
            bail!("lost reply");
        }
        self.adds.lock().unwrap().push(issue);
        if self
            .rows
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["number"] == issue)
        {
            self.open(issue, true);
        }
        Ok(())
    }
    async fn remove(&self, issue: u64) -> Result<()> {
        self.removes.lock().unwrap().push(issue);
        if self
            .rows
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["number"] == issue)
        {
            self.open(issue, false);
        }
        Ok(())
    }
}

#[tokio::test]
async fn the_label_is_added_while_working_and_removed_when_the_workflow_ends() {
    let (_dir, path) = db();
    let fake = Fake::default();
    fake.open(7, false);
    workflow(&path, 7, Stage::Build, "building", "build");

    let first = pass_with(&path, "owner/repo", &fake).await.unwrap();
    assert_eq!(
        first,
        Pass {
            added: vec![7],
            removed: vec![]
        }
    );
    assert!(fake.labelled(7));
    assert_eq!(
        *fake.ensured.lock().unwrap(),
        1,
        "the label is created (or found) before it is added"
    );
    assert_eq!(
        pass_with(&path, "owner/repo", &fake).await.unwrap(),
        Pass::default(),
        "idempotent"
    );

    for (stage, reason, action) in [
        (Stage::Merged, "merged", "complete"),
        (Stage::Retired, "target_closed", "complete"),
        (Stage::Held, "owner-triage", "await_owner_reply"),
    ] {
        workflow(&path, 7, Stage::Build, "building", "build");
        pass_with(&path, "owner/repo", &fake).await.unwrap();
        assert!(fake.labelled(7));
        workflow(&path, 7, stage, reason, action);
        assert_eq!(
            pass_with(&path, "owner/repo", &fake).await.unwrap(),
            Pass {
                added: vec![],
                removed: vec![7]
            },
            "{stage:?}"
        );
        assert!(!fake.labelled(7), "{stage:?}");
        assert_eq!(
            pass_with(&path, "owner/repo", &fake).await.unwrap(),
            Pass::default(),
            "{stage:?}: idempotent"
        );
    }
}

#[tokio::test]
async fn a_closed_issue_loses_the_label_even_though_the_listing_no_longer_shows_it() {
    let (_dir, path) = db();
    let fake = Fake::default();
    fake.open(8, false);
    workflow(&path, 8, Stage::AwaitChecks, "ci_pending", "await_checks");
    assert_eq!(
        pass_with(&path, "owner/repo", &fake).await.unwrap().added,
        vec![8]
    );
    // Merged by a closing keyword: the issue closes, and only open issues are listed.
    fake.close(8);
    workflow(&path, 8, Stage::Merged, "merged", "complete");
    assert_eq!(
        pass_with(&path, "owner/repo", &fake).await.unwrap().removed,
        vec![8]
    );
    assert_eq!(
        pass_with(&path, "owner/repo", &fake).await.unwrap(),
        Pass::default()
    );
}

#[tokio::test]
async fn a_label_left_by_a_crash_is_swept() {
    let (_dir, path) = db();
    let fake = Fake::default();
    // Labelled at selection, then the process died before any workflow existed.
    fake.open(9, false);
    mark_with(&path, 9, &fake).await.unwrap();
    assert!(fake.labelled(9));
    assert_eq!(
        pass_with(&path, "owner/repo", &fake).await.unwrap().removed,
        vec![9]
    );
    // A label found on an open issue with no working workflow comes off too.
    fake.open(10, true);
    assert_eq!(
        pass_with(&path, "owner/repo", &fake).await.unwrap().removed,
        vec![10]
    );
}

#[tokio::test]
async fn an_add_whose_reply_was_lost_is_recorded_and_retried() {
    let (_dir, path) = db();
    let fake = Fake::default();
    fake.open(11, false);
    fake.fail_add
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(mark_with(&path, 11, &fake).await.is_err());
    assert!(
        load_record(&record_path(&path)).contains(&11),
        "intent is recorded before the write"
    );
    // The workflow ended before the next sweep: the possibly-added label is removed.
    fake.close(11);
    fake.fail_add
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        pass_with(&path, "owner/repo", &fake).await.unwrap().removed,
        vec![11]
    );
    assert!(!load_record(&record_path(&path)).contains(&11));
}

#[tokio::test]
async fn unreadable_workflows_and_an_unavailable_listing_change_nothing() {
    let (_dir, path) = db();
    let fake = Fake::default();
    fake.open(12, true);
    workflow(&path, 12, Stage::Build, "building", "build");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE workflow SET checkpoint='{broken' WHERE id='owner/repo#12'",
            [],
        )
        .unwrap();
    assert_eq!(
        pass_with(&path, "owner/repo", &fake).await.unwrap(),
        Pass::default()
    );
    assert!(fake.labelled(12));
    fake.open(13, false);
    workflow(&path, 13, Stage::Build, "building", "build");
    fake.unavailable
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        pass_with(&path, "owner/repo", &fake).await.unwrap(),
        Pass::default()
    );
    assert_eq!(fake.writes(), (vec![], vec![]));
}

#[tokio::test]
async fn writes_per_pass_are_bounded() {
    let (_dir, path) = db();
    let fake = Fake::default();
    for n in 1..=(PER_PASS as u64 + 3) {
        fake.open(n, false);
        workflow(&path, n, Stage::Build, "building", "build");
    }
    assert_eq!(
        pass_with(&path, "owner/repo", &fake)
            .await
            .unwrap()
            .added
            .len(),
        PER_PASS
    );
    assert_eq!(
        pass_with(&path, "owner/repo", &fake)
            .await
            .unwrap()
            .added
            .len(),
        3
    );
}

#[test]
fn creating_an_existing_label_is_success() {
    assert!(label_create_ok(true, ""));
    assert!(label_create_ok(false, "label with name \"autoship-working\" already exists; use `--force` to update its color and description"));
    assert!(label_create_ok(
        false,
        "HTTP 422: Validation Failed (already_exists)"
    ));
    assert!(!label_create_ok(
        false,
        "HTTP 403: Resource not accessible by integration"
    ));
}

// --- wiring ------------------------------------------------------------------

/// The picker applies every claim before it returns a candidate, labels the
/// issue it selects, and the worker's sweep tick runs the label sweep.
#[test]
fn the_picker_and_the_sweep_tick_are_wired() {
    let src = include_str!("self_improve.rs");
    let start = src
        .find("async fn pick_issue(repo_root: &Path")
        .expect("pick_issue");
    let body = &src[start..];
    let body = &body[..body.find("\n}\n").expect("end of pick_issue")];
    let ret = body
        .find("return Ok(Some(candidate));")
        .expect("candidate return");
    for call in [
        "agent_claims::foreign_assigned(",
        "agent_claims::claimed_by_pr(",
        "agent_claims::mark(",
    ] {
        let at = body
            .find(call)
            .unwrap_or_else(|| panic!("pick_issue calls {call}"));
        assert!(at < ret, "{call} runs before the candidate is returned");
    }
    let multi = src
        .find("async fn pick_issue_for_repo(")
        .expect("pick_issue_for_repo");
    let multi = &src[multi..];
    let multi = &multi[..multi.find("\n}\n").unwrap()];
    for call in [
        "agent_claims::label_skip(",
        "agent_claims::foreign_assignees(",
        "agent_claims::claimed_by_pr(",
    ] {
        assert!(multi.contains(call), "pick_issue_for_repo calls {call}");
    }
    assert!(
        src.contains("agent_claims::sweep(root,&workflow::path())"),
        "the sweep tick runs the label sweep"
    );
}

/// The real `gh` seam creates `autoship-working` once per process. A failed
/// create is not remembered, so the next label attempt creates it again.
#[cfg(unix)]
#[tokio::test]
async fn the_working_label_is_created_once_per_process_and_a_failure_is_retried() {
    const CHILD: &str = "JARVIS_TEST_AGENT_CLAIMS_LABEL_ONCE";
    let Some(root) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let gh = root.join("gh.py");
        augmentagent_test_support::write_executable(
            &gh,
            r#"#!/usr/bin/env python3
import os,pathlib,sys
r=pathlib.Path(os.environ['JARVIS_TEST_AGENT_CLAIMS_LABEL_ONCE']);a=sys.argv[1:]
if a[:2]==['label','create']:
 calls=r/'label-creates';n=len(calls.read_text().splitlines()) if calls.exists() else 0
 with calls.open('a') as f:f.write('x\n')
 if n==0:
  sys.stderr.write('HTTP 502\n');sys.exit(1)
elif a[:2]==['issue','edit']:pass
else:sys.exit(2)
"#,
        )
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "self_improve::agent_claims::tests::the_working_label_is_created_once_per_process_and_a_failure_is_retried",
                "--nocapture",
            ])
            .env(CHILD, &root)
            .env("GH_BIN", &gh)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let path = root.join("workflow.db");
    let github = Production {
        root: &root,
        repository: "owner/repo",
    };
    let creates = || {
        std::fs::read_to_string(root.join("label-creates"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    assert!(mark_with(&path, 7, &github).await.is_err(), "failed create");
    assert_eq!(creates(), 1);
    for issue in [7, 8, 9] {
        mark_with(&path, issue, &github).await.unwrap();
    }
    assert_eq!(
        creates(),
        2,
        "the label is created again only after a failure"
    );
}
