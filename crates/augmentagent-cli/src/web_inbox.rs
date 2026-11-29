//! #2873 — the Jarvis Dashboard notifications inbox.
//!
//! **Fan-out.** Owner notifications reach Discord through two chokepoints:
//! the approval broker (flags, digests, owner alerts, autonomy and trust
//! notices) and [`crate::notify::NotifyRouter`] (routed digests, research,
//! reminders, audit, health and review notices). [`InboxBroker`] wraps the
//! surfaces broker and the router calls [`record_routed`], so each
//! notification is written to `web_notifications` exactly once, beside its
//! Discord leg. Autoship progress and phone transcripts are written where
//! their Discord delivery is claimed or queued; autoship progress updates
//! one row per workflow in place, as its Discord message is edited.
//!
//! **Ops.** `notifications.list`, `notifications.mark_read` and
//! `notifications.act` ([`dispatch`]). `act` runs the control the row
//! carries through the existing handlers, as a decision taken on `web`:
//! owner alerts through `owner_alerts::control` (then the Discord card is
//! redrawn), autonomy through `autonomy::handle_control`.
//!
//! Recording never fails a delivery: a store error is logged and the
//! Discord leg goes ahead.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use augmentagent_approval_discord::autonomy::{self, AutonomyNotice, Control, TrustNotice};
use augmentagent_approval_discord::interaction::{local_decision, DecisionContext};
use augmentagent_approval_discord::{owner_alerts, ApprovalBroker, ApprovalError};
use augmentagent_store::alert_schedule::AlertNotice;
use augmentagent_store::owner_alerts::OwnerAlert;
use augmentagent_store::web_notifications::{
    NewWebNotification, WebNotification, WebNotificationAction,
};
use augmentagent_store::{Email, Store};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::notify::{NotifyClass, ResolvedNotice};
use crate::web_surface_transport::OpError;

pub const DEFAULT_PAGE: i64 = 50;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn write(store: &Store, n: &NewWebNotification<'_>, now: i64) {
    if let Err(error) = store.web_notify(n, now) {
        tracing::warn!(kind = n.kind, "dashboard inbox row not written: {error}");
    }
}

fn plain<'a>(kind: &'a str, title: &'a str, body: &'a str) -> NewWebNotification<'a> {
    NewWebNotification {
        key: None,
        kind,
        title,
        body,
        actions: Vec::new(),
        link: None,
        reopen: false,
    }
}

// ---------------------------------------------------------------------------
// Fan-out
// ---------------------------------------------------------------------------

/// A routed notice ([`crate::notify::NotifyRouter::deliver`]). Keyed by its
/// dedupe key, so a producer run twice is one row, as on Slack.
pub fn record_routed(store: &Store, n: &ResolvedNotice, now: i64) {
    let title = match n.class {
        NotifyClass::Digest => "Digest",
        NotifyClass::Research => "Research",
        NotifyClass::Reminder => "Reminder",
        NotifyClass::Audit => "Tool audit",
        NotifyClass::Health => "Health alert",
        NotifyClass::Review => "Review",
    };
    let key = format!("notify:{}:{}", n.producer, n.dedupe_key);
    let mut row = plain(n.class.as_str(), title, &n.body);
    row.key = Some(&key);
    write(store, &row, now);
}

/// Autoship progress for `workflow`: one row, updated in place.
pub fn record_autoship_progress(store: &Store, workflow: &str, content: &str, now: i64) {
    let key = format!("autoship:{workflow}");
    let body = strip_autoship_marker(content);
    let mut row = plain("autoship", "Autoship", &body);
    row.key = Some(&key);
    write(store, &row, now);
}

/// Drops the `[autoship:<nonce>]` delivery marker Discord needs for recovery.
fn strip_autoship_marker(content: &str) -> String {
    let mut out = content.to_string();
    while let Some(start) = out.find("[autoship:") {
        let Some(len) = out[start..].find(']') else {
            break;
        };
        out.replace_range(start..start + len + 1, "");
    }
    out.trim().to_string()
}

fn owner_alert_actions(alert: &OwnerAlert) -> Vec<WebNotificationAction> {
    [
        ("ack", "Mark as seen"),
        ("snooze", "Snooze 10 min"),
        ("resolve", "Mark done / stop reminders"),
    ]
    .into_iter()
    .map(|(verb, label)| {
        WebNotificationAction::new(verb, label, &format!("oa:{verb}:{}", alert.id))
    })
    .collect()
}

/// The buttons the Discord notice carries: Undo (only while a reversible
/// step is executed), Pause this person, Pause all.
pub fn autonomy_actions(notice: &AutonomyNotice) -> Vec<WebNotificationAction> {
    let mut actions = Vec::new();
    if notice.undo_available() {
        let undo = Control::Undo {
            plan_id: notice.plan.id,
        };
        actions.push(WebNotificationAction::new(
            "undo",
            "Undo",
            &undo.custom_id(),
        ));
    }
    let pause = Control::Pause {
        slug: notice.plan.contact_slug.clone(),
    };
    actions.push(WebNotificationAction::new(
        "pause",
        "Pause this person",
        &pause.custom_id(),
    ));
    actions.push(WebNotificationAction::new(
        "pauseall",
        "Pause all",
        &Control::PauseAll.custom_id(),
    ));
    actions
}

fn trust_actions(notice: &TrustNotice) -> Vec<WebNotificationAction> {
    notice
        .newly_pending
        .iter()
        .map(|(slug, hash)| {
            let confirm = Control::Confirm {
                slug: slug.clone(),
                entry_hash_prefix: hash.chars().take(16).collect(),
            };
            WebNotificationAction::new(
                &format!("confirm:{slug}"),
                &format!("Confirm {slug}"),
                &confirm.custom_id(),
            )
        })
        .collect()
}

/// Wraps the surfaces broker: every owner notice is forwarded unchanged and
/// written to the inbox once. Approval cards are not inbox rows (they have
/// their own pane).
pub struct InboxBroker {
    inner: Arc<dyn ApprovalBroker>,
    store: Arc<Store>,
}

impl InboxBroker {
    pub fn new(inner: Arc<dyn ApprovalBroker>, store: Arc<Store>) -> Self {
        Self { inner, store }
    }

    fn flag(&self, email: &Email, reason: &str) {
        let title = if email.subject.trim().is_empty() {
            email.from.clone()
        } else {
            email.subject.clone()
        };
        let body = if email.from.trim().is_empty() {
            reason.to_string()
        } else {
            format!("{reason}\nFrom {}", email.from)
        };
        write(&self.store, &plain("flag", &title, &body), now_ms());
    }
}

#[async_trait]
impl ApprovalBroker for InboxBroker {
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    fn can_post_notices(&self) -> bool {
        self.inner.can_post_notices()
    }
    async fn post_imessage_owner_health(&self, id: i64, status: &str) -> Result<(), ApprovalError> {
        let body = augmentagent_approval_discord::imessage_owner::health_description(id, status);
        write(
            &self.store,
            &plain("health", "iMessage delivery needs attention", &body),
            now_ms(),
        );
        self.inner.post_imessage_owner_health(id, status).await
    }
    async fn post_owner_alert(&self, notice: &AlertNotice) -> Result<String, ApprovalError> {
        let posted = self.inner.post_owner_alert(notice).await;
        let alert = &notice.alert;
        let key = format!("owner_alert:{}", alert.id);
        let title = format!("Owner alert: {}", alert.action);
        let body = format!("{}\nFrom {}", alert.reason, alert.sender);
        let row = NewWebNotification {
            key: Some(&key),
            kind: "owner_alert",
            title: &title,
            body: &body,
            actions: owner_alert_actions(alert),
            link: posted.as_ref().ok().map(String::as_str),
            reopen: true,
        };
        write(&self.store, &row, now_ms());
        posted
    }
    async fn refresh_owner_alert(
        &self,
        url: &str,
        alert: &OwnerAlert,
    ) -> Result<(), ApprovalError> {
        self.inner.refresh_owner_alert(url, alert).await
    }
    async fn post_approval(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
    ) -> Result<(), ApprovalError> {
        self.inner.post_approval(action_id, email, draft).await
    }
    async fn note_compose_activity(
        &self,
        action_id: &str,
        email: &Email,
    ) -> Result<(), ApprovalError> {
        self.flag(
            email,
            "You texted this person since composing. Approve still sends the composed text.",
        );
        self.inner.note_compose_activity(action_id, email).await
    }
    async fn post_flag_notice(&self, email: &Email, reason: &str) -> Result<(), ApprovalError> {
        self.flag(email, reason);
        self.inner.post_flag_notice(email, reason).await
    }
    async fn post_digest(&self, title: &str, body: &str) -> Result<(), ApprovalError> {
        write(&self.store, &plain("digest", title, body), now_ms());
        self.inner.post_digest(title, body).await
    }
    async fn post_scheduled_notice(
        &self,
        action_id: &str,
        email: &Email,
        sends_at_local: &str,
        sends_at_ms: i64,
        to_display: &str,
    ) -> Result<Option<(u64, u64)>, ApprovalError> {
        self.inner
            .post_scheduled_notice(action_id, email, sends_at_local, sends_at_ms, to_display)
            .await
    }
    async fn post_approval_card(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
        redraft_count: u32,
    ) -> Result<Option<(u64, u64)>, ApprovalError> {
        self.inner
            .post_approval_card(action_id, email, draft, redraft_count)
            .await
    }
    async fn delete_message(&self, channel_id: u64, message_id: u64) -> Result<(), ApprovalError> {
        self.inner.delete_message(channel_id, message_id).await
    }
    async fn post_approval_noted(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
        note: &str,
    ) -> Result<(), ApprovalError> {
        self.inner
            .post_approval_noted(action_id, email, draft, note)
            .await
    }
    fn can_post_autonomy_notice(&self) -> bool {
        self.inner.can_post_autonomy_notice()
    }
    async fn post_autonomy_notice(&self, notice: &AutonomyNotice) -> Result<String, ApprovalError> {
        let key = format!("autonomy:{}", notice.plan.id);
        let title = format!("Acted for {} without a click", notice.contact_display);
        let body = notice.text();
        let row = NewWebNotification {
            key: Some(&key),
            kind: "autonomy",
            title: &title,
            body: &body,
            actions: autonomy_actions(notice),
            link: None,
            reopen: false,
        };
        write(&self.store, &row, now_ms());
        self.inner.post_autonomy_notice(notice).await
    }
    async fn post_trust_notice(&self, notice: &TrustNotice) -> Result<(), ApprovalError> {
        let body = notice.text();
        let row = NewWebNotification {
            actions: trust_actions(notice),
            ..plain("trust", "Trusted contacts changed", &body)
        };
        write(&self.store, &row, now_ms());
        self.inner.post_trust_notice(notice).await
    }
}

// ---------------------------------------------------------------------------
// Socket ops
// ---------------------------------------------------------------------------

/// The broker whose Discord owner-alert cards a web decision redraws.
static CARDS: OnceLock<Arc<dyn ApprovalBroker>> = OnceLock::new();

/// `serve`: install the surfaces broker (once; later calls are ignored).
pub fn set_card_refresher(broker: Arc<dyn ApprovalBroker>) {
    let _ = CARDS.set(broker);
}

fn bad_request(message: &str) -> OpError {
    OpError::new("bad_request", message)
}

fn internal(error: impl std::fmt::Display) -> OpError {
    tracing::error!("dashboard inbox store error: {error}");
    OpError::new("internal", "Jarvis could not complete the request")
}

/// The row as the dashboard sees it (controls stay in the daemon).
pub fn notification_json(n: &WebNotification) -> Value {
    json!({
        "id": n.id,
        "kind": n.kind,
        "title": n.title,
        "body": n.body,
        "actions": n.actions.iter().map(|a| json!({"verb": a.verb, "label": a.label})).collect::<Vec<_>>(),
        "link": n.link,
        "created_at": n.created_at,
        "updated_at": n.updated_at,
        "read_at": n.read_at,
        "acted_verb": n.acted_verb,
        "acted_summary": n.acted_summary,
        "acted_at": n.acted_at,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkReadArgs {
    ids: Option<Vec<i64>>,
    all: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActArgs {
    id: i64,
    verb: String,
}

fn parse<T: for<'de> Deserialize<'de>>(args: &Value) -> Result<T, OpError> {
    serde_json::from_value(args.clone()).map_err(|_| bad_request("unknown op or invalid arguments"))
}

/// The `notifications.*` ops; `None` for any other op.
pub async fn dispatch(store: &Store, op: &str, args: &Value) -> Option<Result<Value, OpError>> {
    let name = op.strip_prefix("notifications.")?;
    Some(match name {
        "list" => parse::<ListArgs>(args).and_then(|a| list(store, a)),
        "mark_read" => match parse::<MarkReadArgs>(args) {
            Ok(a) => mark_read(store, a),
            Err(e) => Err(e),
        },
        "act" => match parse::<ActArgs>(args) {
            Ok(a) => {
                act(
                    store,
                    CARDS.get().map(|b| b.as_ref()),
                    a.id,
                    &a.verb,
                    now_ms(),
                )
                .await
            }
            Err(e) => Err(e),
        },
        _ => Err(bad_request("unknown op or invalid arguments")),
    })
}

fn list(store: &Store, args: ListArgs) -> Result<Value, OpError> {
    let limit = args.limit.unwrap_or(DEFAULT_PAGE);
    let offset = args.offset.unwrap_or(0);
    if !(1..=augmentagent_store::web_notifications::MAX_PAGE).contains(&limit) || offset < 0 {
        return Err(bad_request("limit must be 1-100 and offset at least 0"));
    }
    let page = store.web_notifications(limit, offset).map_err(internal)?;
    let next = offset + page.len() as i64;
    let more = page.len() as i64 == limit
        && !store
            .web_notifications(1, next)
            .map_err(internal)?
            .is_empty();
    Ok(json!({
        "notifications": page.iter().map(notification_json).collect::<Vec<_>>(),
        "unread": store.web_notifications_unread().map_err(internal)?,
        "next_offset": more.then_some(next),
    }))
}

fn mark_read(store: &Store, args: MarkReadArgs) -> Result<Value, OpError> {
    let marked = match (args.ids, args.all) {
        (Some(ids), None) if !ids.is_empty() => {
            store.web_notifications_mark_read(Some(&ids), now_ms())
        }
        (None, Some(true)) => store.web_notifications_mark_read(None, now_ms()),
        _ => return Err(bad_request("pass ids (non-empty) or all: true")),
    }
    .map_err(internal)?;
    Ok(json!({"marked": marked, "unread": store.web_notifications_unread().map_err(internal)?}))
}

/// Run the control row `id` carries for `verb`, through the existing
/// handler, as a decision taken on `web` at `now`. `cards` redraws the
/// Discord owner-alert card afterwards.
pub async fn act(
    store: &Store,
    cards: Option<&dyn ApprovalBroker>,
    id: i64,
    verb: &str,
    now: i64,
) -> Result<Value, OpError> {
    let row = store
        .web_notification(id)
        .map_err(internal)?
        .ok_or_else(|| OpError::new("notification_not_found", "no such notification"))?;
    let control = row
        .action(verb)
        .ok_or_else(|| bad_request("this notification has no such action"))?
        .control
        .clone();
    let summary = if let Some(rest) = control.strip_prefix("oa:") {
        let (oa_verb, alert_id) = rest
            .split_once(':')
            .ok_or_else(|| bad_request("invalid owner alert control"))?;
        let ctx = DecisionContext {
            surface: "web".into(),
            actor: "owner".into(),
            conversation: "web".into(),
            interaction_id: format!("web:{id}:{verb}:{now}"),
            revision: None,
        };
        let text = local_decision(
            store,
            &ctx,
            alert_id,
            oa_verb,
            "owner_alert",
            "Owner alert control",
            || owner_alerts::control(store, &control, now),
        )
        .map_err(|e| {
            OpError::new(
                "internal",
                format!("Alert outcome unconfirmed: {e}; check its state before repeating"),
            )
        })?;
        if let (Some(cards), Some(link)) = (cards, row.link.as_deref()) {
            match store.owner_alert(alert_id) {
                Ok(Some(alert)) => {
                    if let Err(error) = cards.refresh_owner_alert(link, &alert).await {
                        tracing::warn!(
                            alert_id,
                            "owner alert card refresh after a web decision failed: {error}"
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    alert_id,
                    "could not read owner alert for card refresh: {error}"
                ),
            }
        }
        text
    } else if control.starts_with(autonomy::CUSTOM_ID_PREFIX) {
        augmentagent_approval_discord::deciding("web", autonomy::handle_control(&control)).await
    } else {
        return Err(bad_request("this notification has no such action"));
    };
    store
        .web_notification_acted(id, verb, &summary, now)
        .map_err(internal)?;
    let row = store
        .web_notification(id)
        .map_err(internal)?
        .ok_or_else(|| OpError::new("notification_not_found", "no such notification"))?;
    Ok(json!({
        "summary": summary,
        "notification": notification_json(&row),
        "unread": store.web_notifications_unread().map_err(internal)?,
    }))
}
