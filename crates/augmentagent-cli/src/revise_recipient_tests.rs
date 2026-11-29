//! #2859: a Revise note that re-addresses a Gmail card, through the real
//! approver's revise path (shared by Discord and the web), a private SQLite
//! store, a local Composio HTTP mock and a stand-in redraft model.
use super::*;
use augmentagent_channel_core::revise_recipient::RECIPIENT_UNCHANGED;

struct Redraft;

#[async_trait::async_trait]
impl augmentagent_channel_core::Reasoner for Redraft {
    async fn call(
        &self,
        opts: &augmentagent_channel_core::ReasonerOpts,
        _prompt: &str,
    ) -> anyhow::Result<String> {
        if opts.system_prompt.contains("You select evidence") {
            return Ok(r#"{"action":"ready","facts":[],"gaps":[]}"#.into());
        }
        Ok("Hi, here is the revised note.".into())
    }
}

/// A pending new-email card To a@example.com, cc c@example.com, whose Gmail
/// draft is `r-old`.
fn compose_card(store: &Store) -> String {
    let email = augmentagent_store::Email {
        message_id: "compose:r-2859".into(),
        thread_id: None,
        from: "owner@example.com".into(),
        to: String::new(),
        cc: String::new(),
        attachments: Vec::new(),
        subject: "Recipient override".into(),
        body: String::new(),
        date: "2026-11-28T10:00:00-08:00".into(),
        account_entity_id: Some("acct-2859".into()),
        platform: "gmail".into(),
        kind: "email".into(),
    };
    store.upsert_email(&email).unwrap();
    let id = store
        .log_action_with_envelope(
            &email.message_id,
            None,
            &email.from,
            &email.subject,
            None,
            Some("Hi, here is the note."),
            ActionStatus::Pending,
            Some("a@example.com"),
            Some("c@example.com"),
            None,
        )
        .unwrap();
    store.set_action_draft_id(&id, "r-old").unwrap();
    id
}

async fn revise(
    note: &str,
    draft_to: &str,
) -> (tempfile::TempDir, Arc<Store>, String, ApprovalActionOutcome) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("qa.db")).unwrap());
    let id = compose_card(&store);
    let mut server = mockito::Server::new_async().await;
    let create = server
        .mock("POST", "/api/v3/tools/execute/GMAIL_CREATE_EMAIL_DRAFT")
        .match_body(mockito::Matcher::PartialJson(serde_json::json!({
            "user_id": "acct-2859",
            "arguments": {"recipient_email": draft_to, "cc": ["c@example.com"]},
        })))
        .with_status(200)
        .with_body(
            serde_json::json!({"successful": true, "data": {"response_data": {"id": "r-new"}}})
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _delete = server
        .mock("POST", "/api/v3/tools/execute/GMAIL_DELETE_DRAFT")
        .with_status(200)
        .with_body(r#"{"successful":true,"data":{}}"#)
        .create_async()
        .await;
    let mut approver = test_support::approver_with_store(Arc::clone(&store));
    approver.gmail = Arc::new(ComposioClient::new("test".into()).with_base_url(server.url()));
    approver.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![(
            augmentagent_channel_core::ProviderKind::Claude,
            Arc::new(Redraft) as Arc<dyn augmentagent_channel_core::Reasoner>,
        )],
        augmentagent_channel_core::cooldown::CooldownLatch::at(dir.path().join("latch.json")),
    ));
    let outcome = approver.revise(&id, note).await;
    create.assert_async().await;
    (dir, store, id, outcome)
}

#[tokio::test]
async fn a_send_to_instead_note_re_addresses_the_row_and_the_gmail_draft() {
    let (_dir, store, id, outcome) = revise("send to b@example.com instead", "b@example.com").await;
    assert!(matches!(outcome, ApprovalActionOutcome::Revised { .. }), "{outcome:?}");
    let envelope = store.get_action_envelope(&id).unwrap().unwrap();
    assert_eq!(envelope.to.as_deref(), Some("b@example.com"));
    assert_eq!(envelope.cc.as_deref(), Some("c@example.com"), "cc is kept");
    let row = store.get_action_with_email(&id).unwrap().unwrap();
    assert_eq!(row.draft_id.as_deref(), Some("r-new"));
    // The card re-renders its To from the envelope.
    let card = augmentagent_approval_discord::append_envelope_markers(
        row.action.draft_body.clone().unwrap_or_default(),
        Some(store.as_ref()),
        &id,
        &row.email.from,
        None,
    );
    assert!(card.contains("b@example.com"), "{card}");
    assert!(!card.contains("a@example.com"), "{card}");
}

#[tokio::test]
async fn an_ambiguous_recipient_note_keeps_the_old_to_and_says_so() {
    let (_dir, store, id, outcome) = revise("send it to Sarah instead", "a@example.com").await;
    let ApprovalActionOutcome::Revised { draft, .. } = &outcome else {
        panic!("{outcome:?}")
    };
    let envelope = store.get_action_envelope(&id).unwrap().unwrap();
    assert_eq!(envelope.to.as_deref(), Some("a@example.com"));
    let (body, facts) = augmentagent_approval_discord::split_assumes(draft);
    assert_eq!(body, "Hi, here is the revised note.");
    assert!(
        facts.iter().any(|f| f.starts_with(RECIPIENT_UNCHANGED) && f.contains("a@example.com")),
        "{facts:?}"
    );
    let saved = store.get_action_with_email(&id).unwrap().unwrap().action.draft_body.unwrap();
    assert_eq!(&saved, draft, "the card note is persisted with the draft");
}

#[tokio::test]
async fn a_body_only_note_keeps_the_recipient_without_a_note() {
    let (_dir, store, id, outcome) = revise("make it shorter", "a@example.com").await;
    let ApprovalActionOutcome::Revised { draft, .. } = &outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(draft, "Hi, here is the revised note.");
    let envelope = store.get_action_envelope(&id).unwrap().unwrap();
    assert_eq!(envelope.to.as_deref(), Some("a@example.com"));
}
