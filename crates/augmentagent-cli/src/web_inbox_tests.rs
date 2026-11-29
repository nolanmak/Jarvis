//! #2873 — the notifications inbox: one row per owner notification at the
//! broker and router chokepoints, and `notifications.*` acting through the
//! existing owner-alert and autonomy handlers with origin `web`. Temporary
//! stores and fake clocks only; data is synthetic.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_approval_discord::autonomy::{AutonomyNotice, TrustNotice};
use augmentagent_approval_discord::{ApprovalBroker, ApprovalError};
use augmentagent_store::alert_schedule::AlertNotice;
use augmentagent_store::autonomy::{NoticeStatus, PlanRow, PlanStatus, StepRow, StepStatus};
use augmentagent_store::owner_alerts::{AlertState, NewOwnerAlert, OwnerAlert, Urgency};
use augmentagent_store::web_notifications::{NewWebNotification, WebNotificationAction};
use augmentagent_store::{Email, Store};
use serde_json::{json, Value};

use crate::notify::{
    Delivered, DiscordTarget, Notice, NotificationSink, NotifyRouter, ResolvedNotice, Routes,
    Surface,
};
use crate::web_inbox::{act, autonomy_actions, dispatch, record_autoship_progress, InboxBroker};

const T0: i64 = 1_700_000_000_000;
const URL: &str = "https://discord.com/channels/1/2/3";

fn store() -> (tempfile::TempDir, Arc<Store>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    (dir, store)
}

fn rows(store: &Store) -> i64 {
    store
        .with_conn(|c| c.query_row("SELECT COUNT(*) FROM web_notifications", [], |r| r.get(0)))
        .unwrap()
}

fn email() -> Email {
    Email {
        attachments: Vec::new(),
        to: String::new(),
        cc: String::new(),
        message_id: "m-1".into(),
        thread_id: None,
        from: "contact@example.com".into(),
        subject: "Quarterly numbers".into(),
        body: "hi".into(),
        date: String::new(),
        account_entity_id: None,
        platform: "email".into(),
        kind: "inbox".into(),
    }
}

/// The surfaces broker stand-in: counts posts, returns a Discord URL for
/// owner alerts, and records card refreshes.
#[derive(Default)]
struct Surfaces {
    calls: Mutex<Vec<String>>,
    refreshed: Mutex<Vec<(String, AlertState)>>,
}

impl Surfaces {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ApprovalBroker for Surfaces {
    async fn post_approval(&self, _: &str, _: &Email, _: &str) -> Result<(), ApprovalError> {
        self.calls.lock().unwrap().push("approval".into());
        Ok(())
    }
    async fn post_flag_notice(&self, _: &Email, _: &str) -> Result<(), ApprovalError> {
        self.calls.lock().unwrap().push("flag".into());
        Ok(())
    }
    async fn post_digest(&self, _: &str, _: &str) -> Result<(), ApprovalError> {
        self.calls.lock().unwrap().push("digest".into());
        Ok(())
    }
    async fn post_owner_alert(&self, _: &AlertNotice) -> Result<String, ApprovalError> {
        self.calls.lock().unwrap().push("owner_alert".into());
        Ok(URL.into())
    }
    fn can_post_autonomy_notice(&self) -> bool {
        true
    }
    async fn post_autonomy_notice(&self, _: &AutonomyNotice) -> Result<String, ApprovalError> {
        self.calls.lock().unwrap().push("autonomy".into());
        Ok("42".into())
    }
    async fn post_trust_notice(&self, _: &TrustNotice) -> Result<(), ApprovalError> {
        self.calls.lock().unwrap().push("trust".into());
        Ok(())
    }
    async fn refresh_owner_alert(
        &self,
        url: &str,
        alert: &OwnerAlert,
    ) -> Result<(), ApprovalError> {
        self.refreshed
            .lock()
            .unwrap()
            .push((url.into(), alert.state));
        Ok(())
    }
}

fn new_alert(store: &Store, id: &str) -> AlertNotice {
    store
        .insert_owner_alert(
            &NewOwnerAlert {
                id,
                source_url: "https://example.test/email/1",
                sender: "Test Sender",
                action: "Review the meeting brief",
                reason: "Preparation required before meeting",
                urgency: Urgency::Critical,
                due_at_ms: Some(T0 + 3_600_000),
                timezone: "America/New_York",
                meeting_id: None,
                expires_at_ms: T0 + 7_200_000,
                text_after_ms: T0 + 600_000,
            },
            T0,
        )
        .unwrap();
    AlertNotice {
        id: 1,
        alert: store.owner_alert(id).unwrap().unwrap(),
        details: None,
        triggers: 1,
        attempt: 1,
    }
}

fn notice(plan_id: i64, undo: bool) -> AutonomyNotice {
    let plan = PlanRow {
        id: plan_id,
        idem_key: "k".into(),
        contact_slug: "sam-rivera".into(),
        tier: "trusted".into(),
        inbound_message_id: None,
        thread_key: "t".into(),
        action_id: "a".into(),
        plan_json: "{}".into(),
        status: PlanStatus::Executed,
        notice_status: NoticeStatus::Pending,
        notice_message_id: None,
        created_at: T0,
        updated_at: T0,
    };
    let step = StepRow {
        id: 1,
        plan_id,
        seq: 1,
        kind: if undo { "calendar.add_guest" } else { "send" }.into(),
        target_handle: "sam@example.com".into(),
        account: None,
        event_ref: None,
        payload_json: "{}".into(),
        status: StepStatus::Executed,
        undo_json: None,
        created_at: T0,
        updated_at: T0,
    };
    AutonomyNotice {
        plan,
        steps: vec![step],
        contact_display: "Sam Rivera".into(),
        channel: "email".into(),
        event: None,
        note: None,
    }
}

// -- Fan-out ------------------------------------------------------------------

#[tokio::test]
async fn each_broker_notice_writes_exactly_one_row_and_still_reaches_the_surfaces() {
    let (_d, store) = store();
    let surfaces = Arc::new(Surfaces::default());
    let broker = InboxBroker::new(surfaces.clone(), Arc::clone(&store));

    broker
        .post_flag_notice(&email(), "Asked for the numbers by Friday")
        .await
        .unwrap();
    assert_eq!(rows(&store), 1);
    broker
        .post_digest("Drive digest", "3 files changed")
        .await
        .unwrap();
    assert_eq!(rows(&store), 2);
    broker
        .post_trust_notice(&TrustNotice {
            newly_pending: vec![("sam-rivera".into(), "0123456789abcdef".into())],
            alerts: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(rows(&store), 3);
    // Approval cards have their own pane; they are not inbox rows.
    broker
        .post_approval("act-1", &email(), "draft")
        .await
        .unwrap();
    assert_eq!(rows(&store), 3);
    assert_eq!(surfaces.calls(), ["flag", "digest", "trust", "approval"]);

    let page = store.web_notifications(10, 0).unwrap();
    let flag = page.iter().find(|n| n.kind == "flag").unwrap();
    assert!(flag.title.contains("Quarterly numbers"), "{}", flag.title);
    assert!(flag.body.contains("Asked for the numbers by Friday"));
    let digest = page.iter().find(|n| n.kind == "digest").unwrap();
    assert_eq!(
        (digest.title.as_str(), digest.body.as_str()),
        ("Drive digest", "3 files changed")
    );
    let trust = page.iter().find(|n| n.kind == "trust").unwrap();
    assert_eq!(
        trust.actions,
        [WebNotificationAction::new(
            "confirm:sam-rivera",
            "Confirm sam-rivera",
            "au:confirm:sam-rivera@0123456789abcdef"
        )]
    );
}

#[tokio::test]
async fn an_owner_alert_is_one_row_with_its_controls_even_when_it_escalates_again() {
    let (_d, store) = store();
    let surfaces = Arc::new(Surfaces::default());
    let broker = InboxBroker::new(surfaces.clone(), Arc::clone(&store));
    let alert = new_alert(&store, "alert-1");

    assert_eq!(broker.post_owner_alert(&alert).await.unwrap(), URL);
    let id = store.web_notifications(10, 0).unwrap()[0].id;
    store
        .web_notifications_mark_read(Some(&[id]), T0 + 1)
        .unwrap();
    broker.post_owner_alert(&alert).await.unwrap();
    assert_eq!(rows(&store), 1);
    let row = store.web_notification(id).unwrap().unwrap();
    assert_eq!(row.kind, "owner_alert");
    assert!(row.read_at.is_none(), "a re-escalation is unread again");
    assert_eq!(row.link.as_deref(), Some(URL));
    assert!(row.title.contains("Review the meeting brief"));
    assert!(row.body.contains("Test Sender"));
    let verbs: Vec<_> = row
        .actions
        .iter()
        .map(|a| (a.verb.as_str(), a.control.as_str()))
        .collect();
    assert_eq!(
        verbs,
        [
            ("ack", "oa:ack:alert-1"),
            ("snooze", "oa:snooze:alert-1"),
            ("resolve", "oa:resolve:alert-1")
        ]
    );
}

#[tokio::test]
async fn autonomy_notices_carry_undo_only_while_reversible() {
    let (_d, store) = store();
    let surfaces = Arc::new(Surfaces::default());
    let broker = InboxBroker::new(surfaces.clone(), Arc::clone(&store));
    assert!(broker.can_post_autonomy_notice());
    assert_eq!(
        broker.post_autonomy_notice(&notice(7, true)).await.unwrap(),
        "42"
    );
    let row = &store.web_notifications(10, 0).unwrap()[0];
    assert_eq!(row.kind, "autonomy");
    let verbs: Vec<_> = row.actions.iter().map(|a| a.control.as_str()).collect();
    assert_eq!(verbs, ["au:undo:7", "au:pause:sam-rivera", "au:pauseall:-"]);
    let verbs: Vec<_> = autonomy_actions(&notice(8, false))
        .into_iter()
        .map(|a| a.verb)
        .collect();
    assert_eq!(verbs, ["pause", "pauseall"]);
}

struct Posted(Mutex<usize>);

#[async_trait]
impl NotificationSink for Posted {
    fn surface(&self) -> Surface {
        Surface::Discord
    }
    async fn deliver(&self, _: &ResolvedNotice, _: i64) -> anyhow::Result<Delivered> {
        *self.0.lock().unwrap() += 1;
        Ok(Delivered::Posted)
    }
}

#[tokio::test]
async fn one_routed_notify_call_writes_exactly_one_row() {
    let (_d, store) = store();
    let map: BTreeMap<String, String> = [(
        "AUGMENTAGENT_NOTIFY_SURFACES".to_string(),
        "discord".to_string(),
    )]
    .into();
    let (routes, errors) = Routes::from_lookup(|k| map.get(k).cloned());
    assert!(errors.is_empty());
    let discord = Arc::new(Posted(Mutex::new(0)));
    let router = NotifyRouter::new(routes)
        .with_discord(
            DiscordTarget::Channel,
            discord.clone() as Arc<dyn NotificationSink>,
        )
        .with_inbox(Arc::clone(&store));

    router
        .deliver(Notice::new("email_digest", "Five new emails"), None)
        .await;
    assert_eq!(rows(&store), 1);
    assert_eq!(*discord.0.lock().unwrap(), 1);
    // The same notice again (a producer run twice) stays one row.
    router
        .deliver(Notice::new("email_digest", "Five new emails"), None)
        .await;
    assert_eq!(rows(&store), 1);
    let row = &store.web_notifications(10, 0).unwrap()[0];
    assert_eq!(
        (row.kind.as_str(), row.body.as_str()),
        ("digest", "Five new emails")
    );
}

#[test]
fn autoship_progress_updates_one_row_in_place() {
    let (_d, store) = store();
    record_autoship_progress(&store, "wf-1", "Working on #12 [autoship:abc123]", T0);
    record_autoship_progress(&store, "wf-1", "Opened PR #13 [autoship:abc123]", T0 + 5);
    record_autoship_progress(&store, "wf-2", "Working on #14 [autoship:def456]", T0 + 9);
    assert_eq!(rows(&store), 2);
    let page = store.web_notifications(10, 0).unwrap();
    let wf1 = page.iter().find(|n| n.body.contains("#13")).unwrap();
    assert_eq!(wf1.kind, "autoship");
    assert_eq!(
        wf1.body, "Opened PR #13",
        "the delivery marker is not shown"
    );
    assert_eq!(wf1.created_at, T0);
}

// -- notifications.act ----------------------------------------------------------

async fn alert_row(store: &Arc<Store>, id: &str) -> (Arc<Surfaces>, i64) {
    let surfaces = Arc::new(Surfaces::default());
    let broker = InboxBroker::new(surfaces.clone(), Arc::clone(store));
    broker
        .post_owner_alert(&new_alert(store, id))
        .await
        .unwrap();
    let row = store.web_notifications(10, 0).unwrap()[0].id;
    (surfaces, row)
}

#[tokio::test]
async fn act_ack_runs_the_owner_alert_control_as_web_and_refreshes_the_discord_card() {
    let (_d, store) = store();
    let (surfaces, row) = alert_row(&store, "alert-ack").await;
    let out = act(&store, Some(surfaces.as_ref()), row, "ack", T0 + 1_000)
        .await
        .unwrap();
    assert!(
        out["summary"].as_str().unwrap().contains("Marked as seen"),
        "{out}"
    );
    assert_eq!(out["notification"]["acted_verb"], "ack");
    assert_eq!(
        store.owner_alert("alert-ack").unwrap().unwrap().state,
        AlertState::Acknowledged
    );
    assert_eq!(
        *surfaces.refreshed.lock().unwrap(),
        [(URL.to_string(), AlertState::Acknowledged)]
    );
    let surface: String = store
        .with_conn(|c| {
            c.query_row(
                "SELECT surface FROM approval_history WHERE action_id='alert-ack'",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
    assert_eq!(surface, "web");
    let acted = store.web_notification(row).unwrap().unwrap();
    assert_eq!(
        (acted.acted_verb.as_deref(), acted.read_at),
        (Some("ack"), Some(T0 + 1_000))
    );

    // Resolve, then a second resolve answers from the real handler.
    act(&store, Some(surfaces.as_ref()), row, "resolve", T0 + 2_000)
        .await
        .unwrap();
    assert_eq!(
        store.owner_alert("alert-ack").unwrap().unwrap().state,
        AlertState::Resolved
    );
    let again = act(&store, None, row, "resolve", T0 + 3_000).await.unwrap();
    assert!(
        again["summary"]
            .as_str()
            .unwrap()
            .contains("Already resolved"),
        "{again}"
    );
}

#[tokio::test]
async fn act_snooze_uses_the_given_clock() {
    let (_d, store) = store();
    let (_surfaces, row) = alert_row(&store, "alert-snooze").await;
    let now = T0 + 60_000;
    act(&store, None, row, "snooze", now).await.unwrap();
    assert_eq!(
        store
            .owner_alert("alert-snooze")
            .unwrap()
            .unwrap()
            .snoozed_until_ms,
        Some(now + 600_000)
    );
}

#[tokio::test]
async fn act_refuses_unknown_rows_and_verbs() {
    let (_d, store) = store();
    let (_surfaces, row) = alert_row(&store, "alert-bad").await;
    assert_eq!(
        act(&store, None, 9_999, "ack", T0).await.unwrap_err().code,
        "notification_not_found"
    );
    assert_eq!(
        act(&store, None, row, "undo", T0).await.unwrap_err().code,
        "bad_request"
    );
    let plain = store
        .web_notify(
            &NewWebNotification {
                key: None,
                kind: "digest",
                title: "Digest",
                body: "b",
                actions: Vec::new(),
                link: None,
                reopen: false,
            },
            T0,
        )
        .unwrap();
    assert_eq!(
        act(&store, None, plain, "ack", T0).await.unwrap_err().code,
        "bad_request"
    );
    assert_eq!(
        store.owner_alert("alert-bad").unwrap().unwrap().state,
        AlertState::Open
    );
}

#[tokio::test]
async fn act_pauseall_runs_the_installed_autonomy_controls() {
    let (dir, store) = store();
    augmentagent_approval_discord::autonomy::set_autonomy_control(Arc::new(
        augmentagent_autonomy::control::Controls {
            store: Arc::clone(&store),
            calendar: None,
            config_path: dir.path().join("trusted.toml"),
        },
    ));
    let broker = InboxBroker::new(Arc::new(Surfaces::default()), Arc::clone(&store));
    broker
        .post_autonomy_notice(&notice(3, false))
        .await
        .unwrap();
    let row = store.web_notifications(10, 0).unwrap()[0].id;
    assert!(!store.autonomy_global_pause().unwrap());
    let out = act(&store, None, row, "pauseall", T0).await.unwrap();
    assert!(
        out["summary"]
            .as_str()
            .unwrap()
            .contains("Paused all autonomy"),
        "{out}"
    );
    assert!(store.autonomy_global_pause().unwrap());
}

// -- Socket ops ---------------------------------------------------------------

async fn op(store: &Store, op: &str, args: Value) -> Result<Value, String> {
    dispatch(store, op, &args)
        .await
        .expect("a notifications op")
        .map_err(|e| e.code.to_string())
}

#[tokio::test]
async fn list_and_mark_read_ops() {
    let (_d, store) = store();
    let broker = InboxBroker::new(Arc::new(Surfaces::default()), Arc::clone(&store));
    broker.post_digest("One", "1").await.unwrap();
    broker.post_digest("Two", "2").await.unwrap();
    broker.post_digest("Three", "3").await.unwrap();

    assert!(dispatch(&store, "thread.create", &json!({}))
        .await
        .is_none());
    let page = op(&store, "notifications.list", json!({"limit": 2}))
        .await
        .unwrap();
    assert_eq!(page["unread"], 3);
    let items = page["notifications"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["title"], "Three");
    assert_eq!(items[0]["read_at"], Value::Null);
    assert_eq!(page["next_offset"], 2);
    let rest = op(
        &store,
        "notifications.list",
        json!({"limit": 2, "offset": 2}),
    )
    .await
    .unwrap();
    assert_eq!(rest["notifications"].as_array().unwrap().len(), 1);
    assert_eq!(rest["next_offset"], Value::Null);

    let id = items[0]["id"].as_i64().unwrap();
    let marked = op(&store, "notifications.mark_read", json!({"ids": [id]}))
        .await
        .unwrap();
    assert_eq!(
        (marked["marked"].clone(), marked["unread"].clone()),
        (json!(1), json!(2))
    );
    let all = op(&store, "notifications.mark_read", json!({"all": true}))
        .await
        .unwrap();
    assert_eq!(
        (all["marked"].clone(), all["unread"].clone()),
        (json!(2), json!(0))
    );

    assert_eq!(
        op(&store, "notifications.mark_read", json!({}))
            .await
            .unwrap_err(),
        "bad_request"
    );
    assert_eq!(
        op(&store, "notifications.list", json!({"limit": "x"}))
            .await
            .unwrap_err(),
        "bad_request"
    );
    assert_eq!(
        op(&store, "notifications.act", json!({"id": 1}))
            .await
            .unwrap_err(),
        "bad_request"
    );
    assert_eq!(
        op(&store, "notifications.nope", json!({}))
            .await
            .unwrap_err(),
        "bad_request"
    );
}
