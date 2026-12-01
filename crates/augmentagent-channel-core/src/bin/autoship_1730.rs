use augmentagent_channel_core::{draft_workflow, Reasoner, ReasonerOpts};
use augmentagent_store::{ActionStatus, Email, Store};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;

struct Scripted(Mutex<VecDeque<anyhow::Result<String>>>);

#[async_trait::async_trait]
impl Reasoner for Scripted {
    async fn call(&self, _opts: &ReasonerOpts, _prompt: &str) -> anyhow::Result<String> {
        self.0.lock().unwrap().pop_front().unwrap()
    }
}

fn scripted(values: Vec<anyhow::Result<Value>>) -> Scripted {
    Scripted(Mutex::new(values.into_iter().map(|value| value.map(|v| v.to_string())).collect()))
}

fn email(id: &str, body: &str) -> Email {
    Email {
        message_id: id.into(),
        thread_id: Some("synthetic-thread".into()),
        from: "synthetic-peer@example.invalid".into(),
        to: String::new(),
        cc: String::new(),
        attachments: vec![],
        subject: "Synthetic benchmark".into(),
        body: body.into(),
        date: "2026-01-01T00:00:00Z".into(),
        account_entity_id: Some("synthetic-account".into()),
        platform: "imessage".into(),
        kind: "dm".into(),
    }
}

fn receipt(store: &Store, context: &draft_workflow::PreparedDraftContext, incoming: &Email) -> Value {
    let action = store.log_action(
        &incoming.message_id,
        incoming.thread_id.as_deref(),
        &incoming.from,
        &incoming.subject,
        Some(&incoming.body),
        Some("synthetic draft"),
        ActionStatus::Pending,
    ).unwrap();
    context.attach(store, &action).unwrap();
    serde_json::from_str(&store.draft_context_receipts(&action).unwrap().pop().unwrap()).unwrap()
}

fn timing_partition(record: &Value) -> (bool, bool, bool) {
    let baseline = record["baseline_elapsed_ms"].as_u64().unwrap_or(0);
    let workflow = record["workflow_elapsed_ms"].as_u64().unwrap_or(0);
    let steps = record["step_timings"].as_array().cloned().unwrap_or_default();
    let has_model = steps.iter().any(|step| step["kind"] == "model_decision");
    let has_retrieval_field = record.get("retrieval_elapsed_ms").and_then(Value::as_u64).is_some()
        || steps.iter().any(|step| step["kind"] == "retrieval")
        || record.get("retrieval_operations").is_some();
    (baseline > 0 && workflow > 0 && baseline != workflow, has_model, has_retrieval_field)
}

#[tokio::main]
async fn main() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    let wiki = dir.path().join("wiki");
    std::fs::create_dir_all(wiki.join("projects")).unwrap();
    std::fs::write(wiki.join("projects/synthetic.md"), "SYNTHETIC_WIKI_BODY: verified schedule").unwrap();

    let acknowledgment = email("synthetic-ack", "SYNTHETIC_PRIVATE_ACK_BODY");
    let ack = draft_workflow::prepare(
        &store,
        &scripted(vec![Ok(json!({"action":"ready","facts":[],"gaps":[]}))]),
        &acknowledgment,
        "Acknowledge this message without lookup.",
        Some(&wiki),
    ).await.unwrap();
    let ack_receipt = receipt(&store, &ack, &acknowledgment);
    let (partitioned, has_model, has_retrieval_field) = timing_partition(&ack_receipt);
    let ack_steps = ack_receipt["step_timings"].as_array().cloned().unwrap_or_default();
    let ack_has_retrieval = ack_steps.iter().any(|step| step["kind"] == "retrieval");
    let ack_source_free = !ack_receipt.to_string().contains("SYNTHETIC_PRIVATE_ACK_BODY");

    let present = email("synthetic-present", "Please verify the synthetic schedule.");
    let present_context = draft_workflow::prepare(
        &store,
        &scripted(vec![
            Ok(json!({"action":"read_wiki","path":"projects/synthetic.md","reason":"verify synthetic schedule"})),
            Ok(json!({"action":"ready","facts":[{"text":"Synthetic schedule is verified","source_ids":["projects/synthetic.md"]}],"gaps":[]})),
        ]),
        &present,
        "Verify the synthetic schedule.",
        Some(&wiki),
    ).await.unwrap();
    let present_receipt = receipt(&store, &present_context, &present);
    let present_read = present_context.evidence.reads.iter().any(|read| read.operation == "read_wiki");
    let present_cited = present_context.evidence.facts.iter().any(|fact| fact.source_ids == vec!["projects/synthetic.md"]);
    let present_source_free = !present_receipt.to_string().contains("SYNTHETIC_WIKI_BODY");

    let missing = email("synthetic-missing", "Please verify an unavailable synthetic schedule.");
    let missing_context = draft_workflow::prepare(
        &store,
        &scripted(vec![Ok(json!({"action":"ready","facts":[{"text":"Unsupported synthetic claim","source_ids":["projects/not-read.md"]}],"gaps":[]}))]),
        &missing,
        "Verify the unavailable synthetic schedule.",
        Some(&wiki),
    ).await.unwrap();
    let missing_gap = missing_context.evidence.gaps.iter().any(|gap| gap.contains("not read"));
    let missing_guarded = !augmentagent_approval_discord::split_needs_input(&missing_context.guard_draft("Synthetic draft.")).1.is_empty();

    let unavailable = email("synthetic-unavailable", "Please verify a synthetic unavailable provider.");
    let unavailable_context = draft_workflow::prepare(
        &store,
        &scripted(vec![Err(anyhow::anyhow!("synthetic provider unavailable"))]),
        &unavailable,
        "Verify with the synthetic unavailable provider.",
        Some(&wiki),
    ).await.unwrap();
    let unavailable_gap = unavailable_context.evidence.gaps.iter().any(|gap| gap.contains("unavailable"));
    let unavailable_guarded = !augmentagent_approval_discord::split_needs_input(&unavailable_context.guard_draft("Synthetic draft.")).1.is_empty();

    println!("{}", json!([
        [ack.evidence.complete, ack.evidence.reads.is_empty(), partitioned, has_model, has_retrieval_field, !ack_has_retrieval, ack_source_free],
        [present_context.evidence.complete, present_read, present_cited, present_source_free],
        [!missing_context.evidence.complete, missing_context.evidence.facts.is_empty(), missing_gap, missing_guarded],
        [unavailable_gap, unavailable_guarded]
    ]));
}
