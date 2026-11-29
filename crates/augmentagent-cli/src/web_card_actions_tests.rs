//! #2875 — `action.resolve` verbs `quick_refine`, `recompose` and
//! `calendar_decline`. Data is synthetic; no provider is reached.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_approval_discord::{
    ApprovalActionHandler, ApprovalActionOutcome, ApprovalCardSurface, CardSurfaces,
    SyncingActionHandler, MAX_REDRAFT_ITERATIONS, PRESETS,
};
use serde_json::json;

use super::resolve;
use crate::slack_approval_tests::{approver, pending_slack_reply, status, store};

/// Records each revise call and answers `Revised` with a new draft.
#[derive(Default)]
struct Reviser(Mutex<Vec<String>>);

#[async_trait]
impl ApprovalActionHandler for Reviser {
    async fn approve(&self, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn revise(&self, _: &str, feedback: &str) -> ApprovalActionOutcome {
        self.0.lock().unwrap().push(feedback.to_string());
        ApprovalActionOutcome::Revised {
            email: augmentagent_store::Email {
                message_id: "m".into(),
                thread_id: None,
                from: String::new(),
                to: String::new(),
                cc: String::new(),
                attachments: Vec::new(),
                subject: String::new(),
                body: String::new(),
                date: String::new(),
                account_entity_id: None,
                platform: "slack".into(),
                kind: "dm".into(),
            },
            draft: "Sure, Tuesday.".into(),
        }
    }
    async fn skip(&self, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn is_resolved(&self, _: &str) -> bool {
        false
    }
}

struct DiscordCards(Mutex<Vec<String>>);

#[async_trait]
impl ApprovalCardSurface for DiscordCards {
    fn surface_name(&self) -> &'static str {
        "discord"
    }
    async fn redraw_cards(&self, action_id: &str, _origin: &str) {
        self.0.lock().unwrap().push(action_id.into());
    }
}

fn last_preset(store: &augmentagent_store::Store, id: &str) -> Option<String> {
    store
        .with_conn(|c| {
            c.query_row("SELECT lastPresetId FROM actions WHERE id = ?1", [id], |r| r.get(0))
        })
        .unwrap()
}

#[tokio::test]
async fn other_verbs_are_left_to_the_base_resolver() {
    let (_d, store) = store();
    let handler = Reviser::default();
    for verb in ["approve", "skip", "revise", "schedule", ""] {
        assert!(resolve(&handler, &store, "a1", verb, None).await.is_none(), "{verb}");
    }
}

#[tokio::test]
async fn quick_refine_sends_the_discord_preset_feedback_and_counts_the_redraft() {
    let (_d, store) = store();
    let id = pending_slack_reply(&store);
    for (n, preset) in PRESETS.iter().take(2).enumerate() {
        let handler = Reviser::default();
        let out = resolve(&handler, &store, &id, "quick_refine", Some(preset.id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out["outcome"]["kind"], "revised");
        assert_eq!(*handler.0.lock().unwrap(), vec![preset.feedback.to_string()]);
        assert_eq!(store.redraft_count(&id).unwrap(), n as i64 + 1);
        assert_eq!(last_preset(&store, &id).as_deref(), Some(preset.id));
    }
}

#[tokio::test]
async fn quick_refine_refuses_unknown_presets_and_the_iteration_cap_without_revising() {
    let (_d, store) = store();
    let id = pending_slack_reply(&store);
    let handler = Reviser::default();
    for preset in [None, Some(""), Some("louder")] {
        let err = resolve(&handler, &store, &id, "quick_refine", preset)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.code, "bad_request", "{preset:?}");
    }
    for _ in 0..MAX_REDRAFT_ITERATIONS {
        store.record_redraft(&id, None).unwrap();
    }
    let err = resolve(&handler, &store, &id, "quick_refine", Some("shorter"))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code, "bad_request");
    assert!(err.message.contains("limit"), "{}", err.message);
    assert!(handler.0.lock().unwrap().is_empty(), "nothing reached revise");
}

#[tokio::test]
async fn quick_refine_through_the_real_handler_counts_nothing_when_no_redraft_lands() {
    let (_d, store) = store();
    let id = pending_slack_reply(&store);
    store
        .mark_pending_superseded_by_ids(&[id.clone()], "superseded: stale")
        .unwrap();
    let real: Arc<dyn ApprovalActionHandler> =
        Arc::new(approver(Arc::clone(&store), "http://127.0.0.1:9"));
    let web = SyncingActionHandler::new("web", real, CardSurfaces::new());
    let err = resolve(&web, &store, &id, "quick_refine", Some("shorter"))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code, "already_resolved");
    assert_eq!(store.redraft_count(&id).unwrap(), 0);
}

#[tokio::test]
async fn recompose_restores_a_superseded_draft_through_the_real_handler_and_redraws_discord() {
    let (_d, store) = store();
    let id = pending_slack_reply(&store);
    store
        .mark_pending_superseded_by_ids(&[id.clone()], "superseded: you already replied on this thread")
        .unwrap();
    let real: Arc<dyn ApprovalActionHandler> =
        Arc::new(approver(Arc::clone(&store), "http://127.0.0.1:9"));
    let cards = Arc::new(DiscordCards(Mutex::default()));
    let surfaces = CardSurfaces::new();
    let card: Arc<dyn ApprovalCardSurface> = cards.clone();
    surfaces.register(&card);
    let web = SyncingActionHandler::new("web", real, surfaces);
    let out = resolve(&web, &store, &id, "recompose", None).await.unwrap().unwrap();
    assert_eq!(
        out,
        json!({"outcome": {"kind": "recomposed", "summary": "Draft restored for approval."}})
    );
    assert_eq!(status(&store, &id), "pending");
    assert_eq!(*cards.0.lock().unwrap(), vec![id.clone()]);
    // A second click finds it pending: a refusal, not a second restore.
    let again = resolve(&web, &store, &id, "recompose", None).await.unwrap();
    assert_eq!(again.unwrap_err().code, "already_resolved");
}

#[tokio::test]
async fn calendar_decline_refuses_a_non_calendar_card_through_the_real_handler() {
    let (_d, store) = store();
    let id = pending_slack_reply(&store);
    let real: Arc<dyn ApprovalActionHandler> =
        Arc::new(approver(Arc::clone(&store), "http://127.0.0.1:9"));
    let web = SyncingActionHandler::new("web", real, CardSurfaces::new());
    let out = resolve(&web, &store, &id, "calendar_decline", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out["outcome"]["kind"], "failed");
    assert_eq!(
        out["outcome"]["message"],
        "Decline only applies to a calendar auto-accept notice"
    );
    assert_eq!(status(&store, &id), "pending");
}
