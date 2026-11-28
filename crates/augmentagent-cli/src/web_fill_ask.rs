//! Jarvis Dashboard `action.resolve` verb `fill_ask` (#2818): the owner
//! answers a draft's open needs-input asks from the web card. Same path as
//! Discord's FillAsk modal and Slack's fill modal: re-derive the asks from the
//! persisted draft, pair the answers to them by position, turn them into
//! `fill_feedback`, and redraft through the handler's `revise`.
use augmentagent_approval_discord::{fill_feedback, split_needs_input, ApprovalActionHandler};
use augmentagent_store::Store;
use serde_json::{json, Value};

use crate::web_surface::web_outcome_json;
use crate::web_surface_transport::OpError;

/// `answers[i]` answers the draft's i-th ask; blank entries are skipped.
pub async fn fill_ask(
    store: &Store,
    actions: &dyn ApprovalActionHandler,
    action_id: &str,
    answers: &[String],
) -> Result<Value, OpError> {
    if action_id.is_empty() {
        return Err(OpError::new("bad_request", "action_id is required"));
    }
    let draft = match store.get_action_with_email(action_id) {
        Ok(Some(found)) => found.action.draft_body.unwrap_or_default(),
        Ok(None) => return Err(OpError::new("action_not_found", "no such action")),
        Err(error) => {
            tracing::error!(%error, "fill_ask could not read the action");
            return Err(OpError::new(
                "internal",
                "Jarvis could not complete the request",
            ));
        }
    };
    let asks = split_needs_input(&draft).1;
    if asks.len() != answers.len() {
        return Err(OpError::new(
            "bad_request",
            "The draft's questions changed. Reload and try again.",
        ));
    }
    let filled: Vec<_> = asks
        .into_iter()
        .zip(answers)
        .filter(|(_, answer)| !answer.trim().is_empty())
        .map(|(ask, answer)| (ask, answer.clone()))
        .collect();
    if filled.is_empty() {
        return Err(OpError::new("bad_request", "Answer at least one question"));
    }
    let outcome = actions.revise(action_id, &fill_feedback(&filled)).await;
    web_outcome_json(&outcome).map(|outcome| json!({ "outcome": outcome }))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use augmentagent_approval_discord::{ApprovalActionOutcome, NeedsInput};
    use augmentagent_store::{ActionStatus, Email};

    use super::*;
    use crate::slack_approval_tests::store;

    /// Records each `revise` call and answers `Revised`, standing in for the
    /// daemon's approver (its redraft is covered by the revise tests).
    #[derive(Default)]
    struct Recorder(Mutex<Vec<(String, String)>>);

    #[async_trait]
    impl ApprovalActionHandler for Recorder {
        async fn approve(&self, _: &str) -> ApprovalActionOutcome {
            panic!("fill_ask must not approve")
        }
        async fn revise(&self, id: &str, feedback: &str) -> ApprovalActionOutcome {
            self.0.lock().unwrap().push((id.into(), feedback.into()));
            ApprovalActionOutcome::Revised {
                email: email(),
                draft: "Here is the deck: https://docs.example.com/q4".into(),
            }
        }
        async fn skip(&self, _: &str) -> ApprovalActionOutcome {
            panic!("fill_ask must not skip")
        }
        async fn is_resolved(&self, _: &str) -> bool {
            false
        }
    }

    fn email() -> Email {
        Email {
            message_id: "msg-2818@example.com".into(),
            thread_id: Some("thread-2818".into()),
            from: "Contact Example <contact@example.com>".into(),
            to: "owner@example.com".into(),
            cc: String::new(),
            attachments: Vec::new(),
            subject: "Q4 deck".into(),
            body: "Can you send the deck and intro me to Sam?".into(),
            date: String::new(),
            account_entity_id: None,
            platform: "gmail".into(),
            kind: "email".into(),
        }
    }

    fn pending_with_asks(store: &Store) -> String {
        let email = email();
        store.upsert_email(&email).unwrap();
        let draft = "Happy to help.\n\n<!--aa:needs-input\nshare_doc|the Q4 board deck\nintro|Sam Example\n-->";
        store
            .log_action(
                &email.message_id,
                email.thread_id.as_deref(),
                &email.from,
                &email.subject,
                Some(&email.body),
                Some(draft),
                ActionStatus::Pending,
            )
            .unwrap()
    }

    #[tokio::test]
    async fn fill_ask_redrafts_with_the_answers_paired_to_the_asks() {
        let (_d, store) = store();
        let id = pending_with_asks(&store);
        let handler = Recorder::default();

        let result = fill_ask(
            &store,
            &handler,
            &id,
            &["https://docs.example.com/q4".into(), "  ".into()],
        )
        .await
        .unwrap();

        assert_eq!(result["outcome"]["kind"], "revised");
        let expected = fill_feedback(&[(
            NeedsInput {
                kind: "share_doc".into(),
                text: "the Q4 board deck".into(),
            },
            "https://docs.example.com/q4".into(),
        )]);
        assert_eq!(*handler.0.lock().unwrap(), vec![(id, expected)]);
    }

    #[tokio::test]
    async fn fill_ask_refuses_blank_stale_or_missing_answers_without_redrafting() {
        let (_d, store) = store();
        let id = pending_with_asks(&store);
        let handler = Recorder::default();
        let code = |r: Result<Value, OpError>| r.unwrap_err().code;

        let blank = fill_ask(&store, &handler, &id, &["".into(), " ".into()]).await;
        assert_eq!(code(blank), "bad_request");
        // The card was rendered against a different set of asks.
        let stale = fill_ask(&store, &handler, &id, &["only one".into()]).await;
        assert_eq!(code(stale), "bad_request");
        let missing = fill_ask(&store, &handler, "missing", &["x".into()]).await;
        assert_eq!(code(missing), "action_not_found");
        let empty_id = fill_ask(&store, &handler, "", &["x".into()]).await;
        assert_eq!(code(empty_id), "bad_request");
        assert!(
            handler.0.lock().unwrap().is_empty(),
            "nothing was redrafted"
        );
    }
}
