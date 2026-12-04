//! Jarvis Dashboard `action.resolve` (spec web-dashboard-v2 D5, §5.2.2):
//! decided through the daemon's real `ReplyApprover` wrapped for origin
//! `web`, exactly once against a simulated Discord button, and redrawing the
//! Discord card. The Slack send API is a local mock; data is synthetic.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_approval_discord::{
    ApprovalActionHandler, ApprovalActionOutcome, ApprovalCardSurface, CardSurfaces,
    SyncingActionHandler,
};
use serde_json::json;

use crate::slack_approval_tests::{
    approver, pending_slack_reply, pending_slack_reply_numbered, send_mock, status, store,
};
use crate::web_surface::{refine_action, resolve_action, web_outcome_json, web_send_at};

/// Stands in for the Discord bot's card surface: records redraw requests.
struct DiscordCards(Mutex<Vec<(String, String)>>);

#[async_trait]
impl ApprovalCardSurface for DiscordCards {
    fn surface_name(&self) -> &'static str {
        "discord"
    }
    async fn redraw_cards(&self, action_id: &str, origin: &str) {
        self.0
            .lock()
            .unwrap()
            .push((action_id.into(), origin.into()));
    }
}

#[tokio::test]
async fn web_and_discord_racing_on_one_action_resolve_it_once_and_redraw_discord() {
    let (_d, store) = store();
    let id = pending_slack_reply(&store);
    let mut server = mockito::Server::new_async().await;
    let sends = send_mock(&mut server, 1).await;
    let approver: Arc<dyn ApprovalActionHandler> =
        Arc::new(approver(Arc::clone(&store), &server.url()));
    let cards = Arc::new(DiscordCards(Mutex::default()));
    let surfaces = CardSurfaces::new();
    let card: Arc<dyn ApprovalCardSurface> = cards.clone();
    surfaces.register(&card);
    let web = SyncingActionHandler::new("web", Arc::clone(&approver), surfaces.clone());
    let discord = SyncingActionHandler::new("discord", Arc::clone(&approver), surfaces.clone());

    let (from_web, from_discord) = tokio::join!(
        resolve_action(&web, &id, "approve", None, None),
        discord.approve(&id)
    );
    sends.assert_async().await;
    let web_won = from_web.is_ok();
    let discord_won = matches!(from_discord, ApprovalActionOutcome::Approved);
    assert!(web_won ^ discord_won, "{from_web:?} / {from_discord:?}");
    if web_won {
        assert_eq!(
            from_web.unwrap(),
            json!({"outcome": {"kind": "approved", "summary": "Approved and sent."}})
        );
        assert!(matches!(
            from_discord,
            ApprovalActionOutcome::AlreadyResolved { .. }
        ));
        assert_eq!(
            store.action_status_source(&id).unwrap().as_deref(),
            Some("web")
        );
    } else {
        assert_eq!(from_web.unwrap_err().code, "already_resolved");
    }
    assert_eq!(status(&store, &id), "sent");
    // The web-origin resolve redrew the Discord card (it always redraws,
    // win or lose); Discord's own click redraws nothing on itself.
    assert_eq!(
        *cards.0.lock().unwrap(),
        vec![(id.clone(), "web".to_string())]
    );

    // A later web resolve gets already_resolved and sends nothing.
    assert_eq!(
        resolve_action(&web, &id, "skip", None, None)
            .await
            .unwrap_err()
            .code,
        "already_resolved"
    );
    sends.assert_async().await;
}

#[tokio::test]
async fn web_resolve_validates_verbs_and_notes() {
    let (_d, store) = store();
    let id = pending_slack_reply(&store);
    let approver = approver(Arc::clone(&store), "http://127.0.0.1:9");
    let code =
        |r: Result<serde_json::Value, crate::web_surface_transport::OpError>| r.unwrap_err().code;
    assert_eq!(
        code(resolve_action(&approver, &id, "revise", None, None).await),
        "bad_request"
    );
    assert_eq!(
        code(resolve_action(&approver, &id, "revise", Some("  "), None).await),
        "bad_request"
    );
    assert_eq!(
        code(resolve_action(&approver, &id, "explode", None, None).await),
        "bad_request"
    );
    // #2816 — schedule needs a send time the owner's clock can read.
    assert_eq!(
        code(resolve_action(&approver, &id, "schedule", None, None).await),
        "bad_request"
    );
    assert_eq!(
        code(resolve_action(&approver, &id, "schedule", None, Some(" ")).await),
        "bad_request"
    );
    let unreadable = resolve_action(&approver, &id, "schedule", None, Some("whenever")).await;
    assert_eq!(unreadable.as_ref().unwrap_err().code, "bad_request");
    assert!(
        !unreadable.unwrap_err().error.is_empty(),
        "the parser says why"
    );
    assert_eq!(
        code(resolve_action(&approver, &id, "schedule", None, Some("in 1m")).await),
        "bad_request",
        "too soon is refused before the handler"
    );
    assert_eq!(
        code(resolve_action(&approver, "", "approve", None, None).await),
        "bad_request"
    );
    assert_eq!(
        code(resolve_action(&approver, "missing", "approve", None, None).await),
        "action_not_found"
    );
    assert_eq!(status(&store, &id), "pending", "nothing was decided");
}

/// #2816 — every schedule verb from the web goes through the real approver
/// and maps to its outcome JSON: a preset id and free text both arm the
/// schedule, Back to queue disarms it, Cancel retires it and Send now sends
/// once, from `scheduled` only.
#[tokio::test]
async fn web_schedule_verbs_arm_disarm_cancel_and_send_now() {
    let (_d, store) = store();
    let mut server = mockito::Server::new_async().await;
    let sends = send_mock(&mut server, 1).await;
    let approver: Arc<dyn ApprovalActionHandler> =
        Arc::new(approver(Arc::clone(&store), &server.url()));
    let web = SyncingActionHandler::new("web", Arc::clone(&approver), CardSurfaces::new());
    let id = pending_slack_reply(&store);
    let resolve = |verb: &'static str, when: Option<&'static str>| {
        let (web, id) = (&web, id.clone());
        async move { resolve_action(web, &id, verb, None, when).await }
    };

    let preset = resolve("schedule", Some("in1h")).await.unwrap();
    assert_eq!(preset["outcome"]["kind"], "scheduled", "{preset}");
    let local = preset["outcome"]["local"].as_str().unwrap().to_string();
    assert!(!local.is_empty());
    assert_eq!(
        preset["outcome"]["summary"],
        format!("Scheduled for {local}.")
    );
    assert_eq!(status(&store, &id), "scheduled");

    assert_eq!(
        resolve("back_to_queue", None).await.unwrap(),
        json!({"outcome": {"kind": "unscheduled", "summary": "Back in the queue."}})
    );
    assert_eq!(status(&store, &id), "pending");
    assert_eq!(
        resolve("send_now", None).await.unwrap_err().code,
        "already_resolved",
        "send now only fires an armed schedule"
    );
    assert_eq!(status(&store, &id), "pending");

    let free = resolve("schedule", Some("in 3h")).await.unwrap();
    assert_eq!(free["outcome"]["kind"], "scheduled", "{free}");
    assert_eq!(
        resolve("send_now", None).await.unwrap(),
        json!({"outcome": {"kind": "approved", "summary": "Approved and sent."}})
    );
    assert_eq!(status(&store, &id), "sent");
    sends.assert_async().await;

    let other = pending_slack_reply_numbered(&store, 2);
    let armed = resolve_action(&web, &other, "schedule", None, Some("next-0900"))
        .await
        .unwrap();
    assert_eq!(armed["outcome"]["kind"], "scheduled", "{armed}");
    assert_eq!(
        resolve_action(&web, &other, "cancel_schedule", None, None)
            .await
            .unwrap(),
        json!({"outcome": {"kind": "cancelled_schedule", "summary": "Scheduled send cancelled."}})
    );
    assert_eq!(status(&store, &other), "rejected");
    sends.assert_async().await;
}

/// #2816 — the owner taps Send now on the web while the same scheduled
/// send's Discord notice gets its Send now click: one send, one winner, and
/// the web-origin call redraws Discord.
#[tokio::test]
async fn web_and_discord_send_now_racing_on_one_schedule_send_once() {
    let (_d, store) = store();
    let id = pending_slack_reply(&store);
    let mut server = mockito::Server::new_async().await;
    let sends = send_mock(&mut server, 1).await;
    let approver: Arc<dyn ApprovalActionHandler> =
        Arc::new(approver(Arc::clone(&store), &server.url()));
    let cards = Arc::new(DiscordCards(Mutex::default()));
    let surfaces = CardSurfaces::new();
    let card: Arc<dyn ApprovalCardSurface> = cards.clone();
    surfaces.register(&card);
    let web = SyncingActionHandler::new("web", Arc::clone(&approver), surfaces.clone());
    let discord = SyncingActionHandler::new("discord", Arc::clone(&approver), surfaces.clone());

    let armed = resolve_action(&web, &id, "schedule", None, Some("in2h"))
        .await
        .unwrap();
    assert_eq!(armed["outcome"]["kind"], "scheduled", "{armed}");
    cards.0.lock().unwrap().clear();

    let (from_web, from_discord) = tokio::join!(
        resolve_action(&web, &id, "send_now", None, None),
        discord.send_now(&id)
    );
    sends.assert_async().await;
    // The loser is refused without repeating anything: already resolved, or
    // the handler's in-flight guard when it arrives mid-send.
    let web_kind = match &from_web {
        Ok(v) => v["outcome"]["kind"].as_str().unwrap().to_string(),
        Err(e) => e.code.to_string(),
    };
    let web_won = web_kind == "approved";
    let discord_won = matches!(from_discord, ApprovalActionOutcome::Approved);
    assert!(web_won ^ discord_won, "{from_web:?} / {from_discord:?}");
    if web_won {
        assert!(
            matches!(
                &from_discord,
                ApprovalActionOutcome::AlreadyResolved { .. }
                    | ApprovalActionOutcome::Failed { .. }
            ),
            "{from_discord:?}"
        );
    } else {
        assert!(
            ["already_resolved", "already_in_progress"].contains(&web_kind.as_str()),
            "{from_web:?}"
        );
    }
    assert_eq!(status(&store, &id), "sent");
    assert_eq!(
        *cards.0.lock().unwrap(),
        vec![(id.clone(), "web".to_string())]
    );
}

#[test]
fn web_outcome_json_covers_every_outcome_variant() {
    use ApprovalActionOutcome as O;
    let email = augmentagent_store::Email {
        message_id: "m".into(),
        thread_id: None,
        from: "a@example.com".into(),
        to: String::new(),
        cc: String::new(),
        attachments: Vec::new(),
        subject: "s".into(),
        body: "b".into(),
        date: String::new(),
        account_entity_id: None,
        platform: "gmail".into(),
        kind: "email".into(),
    };
    let cases = vec![
        (
            O::Approved,
            json!({"kind": "approved", "summary": "Approved and sent."}),
        ),
        (
            O::CalendarCreated {
                organizer_account: "a".into(),
                event_id: "e".into(),
                html_link: None,
                join_url: None,
                already_existed: false,
            },
            json!({"kind": "calendar_created", "summary": "Calendar event created."}),
        ),
        (
            O::CalendarResponded {
                account: "a".into(),
                response: "accepted".into(),
                summary: "Lunch".into(),
            },
            json!({"kind": "calendar_responded", "summary": "Responded accepted to Lunch."}),
        ),
        (
            O::CalendarRescheduled {
                account: "a".into(),
                summary: "Lunch".into(),
                when: "Tue 15:00".into(),
                notified: true,
                already_there: false,
            },
            json!({"kind": "calendar_rescheduled", "summary": "Lunch moved to Tue 15:00."}),
        ),
        (
            O::DocumentSigned {
                receipt: "r".into(),
                already_existed: false,
                output: None,
            },
            json!({"kind": "document_signed", "summary": "Document signed."}),
        ),
        (
            O::ManualSendReady {
                text: "hi".into(),
                link: Some("https://wa.me/1".into()),
            },
            json!({"kind": "manual_send_ready", "summary": "Not sent: send this yourself.",
                "text": "hi", "link": "https://wa.me/1"}),
        ),
        (
            O::Skipped,
            json!({"kind": "skipped", "summary": "Skipped."}),
        ),
        (
            O::Revised {
                email,
                draft: "new".into(),
            },
            json!({"kind": "revised", "summary": "Draft revised: the card shows the new version, still waiting for your approval."}),
        ),
        (
            O::Scheduled {
                at_ms: 1,
                local: "Tue 09:00".into(),
            },
            json!({"kind": "scheduled", "summary": "Scheduled for Tue 09:00.", "local": "Tue 09:00"}),
        ),
        (
            O::Unscheduled,
            json!({"kind": "unscheduled", "summary": "Back in the queue."}),
        ),
        (
            O::CancelledSchedule,
            json!({"kind": "cancelled_schedule", "summary": "Scheduled send cancelled."}),
        ),
        (
            O::Recomposed,
            json!({"kind": "recomposed", "summary": "Draft restored for approval."}),
        ),
        (
            O::Failed {
                message: "boom".into(),
            },
            json!({"kind": "failed", "summary": "Failed: the action is still pending.", "message": "boom"}),
        ),
        // #2816 — the loser of a double click hit the in-flight guard: the
        // other click is sending it, so this is not a failure.
        (
            O::Failed {
                message: crate::approval_context::IN_FLIGHT_GUARD_MESSAGE.into(),
            },
            json!({"kind": "already_in_progress",
                "summary": "Already being handled elsewhere — no duplicate was sent."}),
        ),
    ];
    for (outcome, expected) in cases {
        assert_eq!(web_outcome_json(&outcome).unwrap(), expected, "{outcome:?}");
    }
    assert_eq!(
        web_outcome_json(&O::NotFound).unwrap_err().code,
        "action_not_found"
    );
    let resolved = O::AlreadyResolved {
        status: "sent".into(),
        detail: None,
    };
    assert_eq!(
        web_outcome_json(&resolved).unwrap_err().code,
        "already_resolved"
    );
}

/// #2816 — `when` reads in the owner's zone: preset tokens like Discord's
/// select, free text like Slack's custom time, and a bare hour asks which.
#[test]
fn web_send_at_reads_presets_and_free_text_in_the_owner_zone() {
    use chrono::TimeZone;
    use chrono_tz::America::New_York;
    let now = New_York.with_ymd_and_hms(2026, 11, 28, 10, 0, 0).unwrap();
    let at = |y, mo, d, h| {
        New_York
            .with_ymd_and_hms(y, mo, d, h, 0, 0)
            .unwrap()
            .timestamp_millis()
    };
    assert_eq!(web_send_at("next-0900", now), Ok(at(2026, 11, 29, 9)));
    assert_eq!(web_send_at(" in1h ", now), Ok(at(2026, 11, 28, 11)));
    assert_eq!(web_send_at("tomorrow 2pm", now), Ok(at(2026, 11, 29, 14)));
    assert!(web_send_at("tomorrow 9", now)
        .unwrap_err()
        .contains("9am or 9pm"));
    assert!(web_send_at("in 1m", now).unwrap_err().contains("too soon"));
    assert!(web_send_at("in 90d", now).unwrap_err().contains("too far"));
    assert!(web_send_at("whenever", now).is_err());
}

/// #3234 — a superseded draft is an outcome the owner can act on, with
/// Discord's #1199 copy and its Recompose offer; other terminal states stay
/// `already_resolved`.
#[test]
fn web_superseded_outcomes_carry_the_reason_and_the_recompose_offer() {
    use augmentagent_approval_discord::outcome::resolved_message;
    use ApprovalActionOutcome as O;
    let superseded = |detail: Option<&str>| O::AlreadyResolved {
        status: "superseded".into(),
        detail: detail.map(Into::into),
    };
    let manual = "superseded by manual reply";
    assert_eq!(
        web_outcome_json(&superseded(Some(manual))).unwrap(),
        json!({"kind": "superseded", "summary": resolved_message("superseded", Some(manual)), "recompose": true})
    );
    let empty = "superseded: no draft to approve (empty draft body)";
    assert_eq!(web_outcome_json(&superseded(Some(empty))).unwrap()["recompose"], false);
    assert_eq!(web_outcome_json(&superseded(None)).unwrap()["recompose"], false);
    let sent = O::AlreadyResolved { status: "sent".into(), detail: None };
    assert_eq!(web_outcome_json(&sent).unwrap_err().code, "already_resolved");
}

struct Recomposer(Mutex<Vec<String>>);

#[async_trait]
impl ApprovalActionHandler for Recomposer {
    async fn approve(&self, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn revise(&self, _: &str, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn skip(&self, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn is_resolved(&self, _: &str) -> bool {
        false
    }
    async fn recompose(&self, action_id: &str) -> ApprovalActionOutcome {
        self.0.lock().unwrap().push(action_id.into());
        ApprovalActionOutcome::Recomposed
    }
}

/// #3234 — Recompose from the app runs the Discord button's handler.
#[tokio::test]
async fn web_recompose_restores_a_superseded_draft_through_the_shared_handler() {
    let handler = Recomposer(Mutex::default());
    let out = resolve_action(&handler, "a-9", "recompose", None, None).await.unwrap();
    assert_eq!(out["outcome"]["kind"], "recomposed");
    assert_eq!(*handler.0.lock().unwrap(), vec!["a-9".to_string()]);
}

/// Records the feedback each revise got and returns a fixed redraft, so quick
/// refine can be checked without a model call.
struct FakeRedrafter {
    store: Arc<augmentagent_store::Store>,
    feedback: Mutex<Vec<String>>,
}

#[async_trait]
impl ApprovalActionHandler for FakeRedrafter {
    async fn approve(&self, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn revise(&self, action_id: &str, feedback: &str) -> ApprovalActionOutcome {
        self.feedback.lock().unwrap().push(feedback.into());
        let email = self.store.get_action_with_email(action_id).unwrap().unwrap().email;
        ApprovalActionOutcome::Revised { email, draft: "Shorter draft.".into() }
    }
    async fn skip(&self, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn is_resolved(&self, _: &str) -> bool {
        false
    }
}

/// #3234 — Quick refine from the app: the preset's canned feedback goes
/// through revise with the Discord select's cap, counter and revision triple.
#[tokio::test]
async fn web_quick_refine_runs_the_preset_through_revise_with_the_cap() {
    use augmentagent_approval_discord::{MAX_REDRAFT_ITERATIONS, PRESETS};
    let (_d, store) = store();
    let id = pending_slack_reply(&store);
    let fake = FakeRedrafter { store: Arc::clone(&store), feedback: Mutex::default() };
    let code = |r: Result<serde_json::Value, crate::web_surface_transport::OpError>| r.unwrap_err();

    let refined = refine_action(&store, &fake, &id, Some("shorter")).await.unwrap();
    assert_eq!(refined["outcome"]["kind"], "revised", "{refined}");
    let shorter = PRESETS.iter().find(|p| p.id == "shorter").unwrap();
    assert_eq!(*fake.feedback.lock().unwrap(), vec![shorter.feedback.to_string()]);
    assert_eq!(store.redraft_count(&id).unwrap(), 1);
    let (preset, triples): (Option<String>, i64) = store
        .with_conn(|c| {
            c.query_row(
                "SELECT lastPresetId, (SELECT COUNT(*) FROM draft_revisions WHERE actionId = ?1) FROM actions WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .unwrap();
    assert_eq!(preset.as_deref(), Some("shorter"));
    assert_eq!(triples, 2, "original and revised rows");

    let unknown = code(refine_action(&store, &fake, &id, Some("explode")).await);
    assert_eq!(unknown.code, "bad_request");
    let missing = code(refine_action(&store, &fake, &id, None).await);
    assert_eq!(missing.code, "bad_request");

    store
        .with_conn(|c| c.execute("UPDATE actions SET redraftCount = ?2 WHERE id = ?1", rusqlite::params![id, MAX_REDRAFT_ITERATIONS]))
        .unwrap();
    let capped = code(refine_action(&store, &fake, &id, Some("warmer")).await);
    assert_eq!(capped.code, "bad_request");
    assert!(capped.error.contains("limit"), "{}", capped.error);
    assert_eq!(fake.feedback.lock().unwrap().len(), 1, "no revise past the cap or for a bad preset");
}

struct Decliner(Mutex<Vec<String>>);

#[async_trait]
impl ApprovalActionHandler for Decliner {
    async fn approve(&self, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn revise(&self, _: &str, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn skip(&self, _: &str) -> ApprovalActionOutcome {
        unreachable!()
    }
    async fn is_resolved(&self, _: &str) -> bool {
        false
    }
    async fn calendar_decline(&self, action_id: &str) -> ApprovalActionOutcome {
        self.0.lock().unwrap().push(action_id.into());
        ApprovalActionOutcome::CalendarResponded {
            account: "owner@example.test".into(),
            response: "declined".into(),
            summary: "Weekly sync".into(),
        }
    }
}

/// #3234 — Decline invite from the app runs the Discord notice's handler.
#[tokio::test]
async fn web_cal_decline_runs_the_discord_notice_handler() {
    let handler = Decliner(Mutex::default());
    let out = resolve_action(&handler, "r-1", "cal_decline", None, None).await.unwrap();
    assert_eq!(out["outcome"]["kind"], "calendar_responded");
    assert_eq!(*handler.0.lock().unwrap(), vec!["r-1".to_string()]);
}
