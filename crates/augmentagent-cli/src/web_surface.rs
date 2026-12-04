//! Jarvis Dashboard socket ops (spec web-dashboard-v2 §5.2): thread and turn
//! writes, each mapped to the store / runner and to the §5.2.1 codes. The
//! daemon is the only writer (D3); the dashboard reads on its own.
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_approval_discord::{timeparse, ApprovalActionHandler, ApprovalActionOutcome};
use augmentagent_channel_core::conversation_view::{
    ConversationSources, ConversationViewer, ViewError,
};
use augmentagent_store::web_chat::{WebChatError, WebThread};
use augmentagent_store::Store;
use chrono::{DateTime, TimeZone};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::web_surface_transport::{socket_path, Listener, OpError, WebOps};
use crate::web_turn_runner::WebTurnRunner;

pub struct WebSurface {
    store: Arc<Store>,
    runner: Arc<WebTurnRunner>,
    /// `SyncingActionHandler::new("web", …)` around serve's approver; `None`
    /// when serve has no approver (approvals then answer `internal`).
    actions: Option<Arc<dyn ApprovalActionHandler>>,
    /// #3106 — the conversation an approval card answers.
    conversations: Arc<ConversationViewer>,
}

#[derive(Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
enum Op {
    #[serde(rename = "thread.create")]
    ThreadCreate { title: Option<String> },
    #[serde(rename = "thread.rename")]
    ThreadRename { thread_id: String, title: String },
    #[serde(rename = "thread.set")]
    ThreadSet {
        thread_id: String,
        pinned: Option<bool>,
        archived: Option<bool>,
    },
    #[serde(rename = "thread.reset_session")]
    ThreadResetSession { thread_id: String },
    #[serde(rename = "turn.submit")]
    TurnSubmit {
        thread_id: String,
        turn_id: String,
        text: String,
        /// Staged composer uploads (`web_attachments`), in order.
        #[serde(default)]
        attachments: Vec<String>,
    },
    #[serde(rename = "turn.cancel")]
    TurnCancel { turn_id: String },
    #[serde(rename = "action.resolve")]
    ActionResolve {
        action_id: String,
        verb: String,
        note: Option<String>,
        /// `fill_ask` only (#2818): one answer per open ask, in order.
        answers: Option<Vec<String>>,
        when: Option<String>,
        /// `quick_refine` only (#3234): a quick-refine preset id.
        preset: Option<String>,
    },
    /// #3106 — read-only: the full conversation behind a pending card.
    #[serde(rename = "conversation.read")]
    ConversationRead {
        action_id: String,
        before: Option<i64>,
        limit: Option<usize>,
    },
    /// #2817 — a web reminder's Acknowledge (`ack`) / Dismiss (`dismiss`).
    #[serde(rename = "loop.resolve")]
    LoopResolve { turn_id: String, verb: String },
    /// #3233 — an owner alert's Mark as seen (`ack`), Snooze (`snooze`) or
    /// Mark done (`resolve`), exactly as the Discord buttons.
    #[serde(rename = "alert.control")]
    AlertControl { alert_id: String, verb: String },
}

/// The thread object the dashboard client expects (`WebThread` in
/// `src/web/daemonClient.ts`).
pub fn thread_json(thread: &WebThread) -> Value {
    json!({
        "id": thread.id,
        "title": thread.title,
        "created_at": thread.created_at,
        "updated_at": thread.updated_at,
        "changed_at": thread.changed_at,
        "pinned": thread.pinned,
        "archived": thread.archived,
    })
}

fn refusal(error: WebChatError) -> OpError {
    match error {
        WebChatError::Store(inner) => {
            tracing::error!(error = %inner, "web surface store error");
            OpError::new("internal", "Jarvis could not complete the request")
        }
        other => OpError::new(other.code(), other.to_string()),
    }
}

impl WebSurface {
    pub fn new(
        store: Arc<Store>,
        runner: Arc<WebTurnRunner>,
        actions: Option<Arc<dyn ApprovalActionHandler>>,
    ) -> Self {
        Self::with_sources(store, runner, actions, ConversationSources::default())
    }

    pub fn with_sources(
        store: Arc<Store>,
        runner: Arc<WebTurnRunner>,
        actions: Option<Arc<dyn ApprovalActionHandler>>,
        sources: ConversationSources,
    ) -> Self {
        let conversations = Arc::new(ConversationViewer::new(Arc::clone(&store), sources));
        Self::with_viewer(store, runner, actions, conversations)
    }

    /// #3108 — share one viewer (and its cache) with the Discord card's
    /// "Show conversation".
    pub fn with_viewer(
        store: Arc<Store>,
        runner: Arc<WebTurnRunner>,
        actions: Option<Arc<dyn ApprovalActionHandler>>,
        conversations: Arc<ConversationViewer>,
    ) -> Self {
        Self {
            store,
            runner,
            actions,
            conversations,
        }
    }

    fn run(&self, op: Op) -> Result<Value, WebChatError> {
        let thread = |t: WebThread| json!({"thread": thread_json(&t)});
        Ok(match op {
            Op::ThreadCreate { title } => thread(self.store.web_create_thread(title.as_deref())?),
            Op::ThreadRename { thread_id, title } => {
                thread(self.store.web_rename_thread(&thread_id, &title)?)
            }
            Op::ThreadSet {
                thread_id,
                pinned,
                archived,
            } => thread(self.store.web_set_thread(&thread_id, pinned, archived)?),
            Op::ThreadResetSession { thread_id } => thread(self.runner.reset_session(&thread_id)?),
            Op::TurnSubmit {
                thread_id,
                turn_id,
                text,
                attachments,
            } => {
                let submitted = self.runner.submit_with(&thread_id, &turn_id, &text, &attachments)?;
                json!({"turn_id": turn_id, "status": submitted.status.as_str()})
            }
            Op::TurnCancel { turn_id } => {
                let status = self.runner.cancel(&turn_id)?;
                json!({"turn_id": turn_id, "status": status.as_str()})
            }
            Op::LoopResolve { turn_id, verb } => resolve_loop(&self.store, &turn_id, &verb)?,
            Op::ActionResolve { .. } | Op::ConversationRead { .. } | Op::AlertControl { .. } => {
                unreachable!("dispatched async")
            }
        })
    }
}

#[async_trait]
impl WebOps for WebSurface {
    async fn dispatch(&self, op: &str, mut args: Value) -> Result<Value, OpError> {
        if let Value::Object(fields) = &mut args {
            fields.insert("op".into(), Value::String(op.into()));
        }
        let op: Op = serde_json::from_value(args)
            .map_err(|_| OpError::new("bad_request", "unknown op or invalid arguments"))?;
        if let Op::ConversationRead {
            action_id,
            before,
            limit,
        } = op
        {
            return read_conversation(&self.conversations, &action_id, before, limit).await;
        }
        if let Op::AlertControl { alert_id, verb } = op {
            return control_alert(&self.store, &alert_id, &verb);
        }
        if let Op::ActionResolve {
            action_id,
            verb,
            note,
            answers,
            when,
            preset,
        } = op
        {
            let Some(actions) = &self.actions else {
                return Err(OpError::new("internal", "approvals are not available"));
            };
            if verb == "quick_refine" {
                return refine_action(&self.store, actions.as_ref(), &action_id, preset.as_deref())
                    .await;
            }
            if verb == "fill_ask" {
                let answers = answers.unwrap_or_default();
                return crate::web_fill_ask::fill_ask(
                    &self.store,
                    actions.as_ref(),
                    &action_id,
                    &answers,
                )
                .await;
            }
            return resolve_action(
                actions.as_ref(),
                &action_id,
                &verb,
                note.as_deref(),
                when.as_deref(),
            )
            .await;
        }
        self.run(op).map_err(refusal)
    }
}

/// `loop.resolve` (#2817): close the nag cycle a web reminder was posted
/// for, exactly as the Discord Acknowledge / Dismiss buttons do.
fn resolve_loop(store: &Store, turn_id: &str, verb: &str) -> Result<Value, WebChatError> {
    use augmentagent_approval_discord::{resolve_web_reminder, WebReminderOutcome};
    let dismissed = match verb {
        "ack" => false,
        "dismiss" => true,
        _ => return Err(WebChatError::BadRequest("verb must be ack or dismiss".into())),
    };
    // A post without controls is refused before anything is recorded.
    store.web_loop_control(turn_id)?;
    let outcome = resolve_web_reminder(store, turn_id, dismissed).map_err(|error| {
        match error.downcast::<WebChatError>() {
            Ok(refusal) => refusal,
            Err(error) => WebChatError::Store(augmentagent_store::StoreError::InvalidInput(
                format!("{error:#}"),
            )),
        }
    })?;
    let outcome = match outcome {
        WebReminderOutcome::Acknowledged => "acknowledged",
        WebReminderOutcome::Dismissed => "dismissed",
        WebReminderOutcome::AlreadyHandled => "already_handled",
    };
    Ok(json!({"turn_id": turn_id, "outcome": outcome}))
}

/// `alert.control` (#3233): run an owner alert control through the same
/// store transitions as its Discord button, then report the alert's state.
fn control_alert(store: &Store, alert_id: &str, verb: &str) -> Result<Value, OpError> {
    if !matches!(verb, "ack" | "snooze" | "resolve") {
        return Err(OpError::new("bad_request", "verb must be ack, snooze or resolve"));
    }
    let internal = |error: &dyn std::fmt::Display| {
        tracing::error!(alert_id, verb, error = %error, "web alert control failed");
        OpError::new("internal", "Jarvis could not update the alert")
    };
    let read = |store: &Store| match store.owner_alert(alert_id) {
        Ok(Some(alert)) => Ok(alert),
        Ok(None) => Err(OpError::new("alert_not_found", "no such alert")),
        Err(error) => Err(internal(&error)),
    };
    read(store)?;
    let now = chrono::Utc::now().timestamp_millis();
    let message = augmentagent_approval_discord::owner_alerts::control(
        store,
        &format!("oa:{verb}:{alert_id}"),
        now,
    )
    .map_err(|error| internal(&format!("{error:#}")))?;
    let alert = read(store)?;
    Ok(json!({
        "alert_id": alert_id,
        "state": alert.state.as_str(),
        "snoozed_until_ms": alert.snoozed_until_ms,
        "message": message,
    }))
}

/// `conversation.read` (#3106): one page of the conversation an approval
/// answers, oldest first. A live channel failure is `partial`, not an error.
pub async fn read_conversation(
    viewer: &ConversationViewer,
    action_id: &str,
    before: Option<i64>,
    limit: Option<usize>,
) -> Result<Value, OpError> {
    if action_id.is_empty() {
        return Err(OpError::new("bad_request", "action_id is required"));
    }
    match viewer.read(action_id, before, limit).await {
        Ok(view) => serde_json::to_value(view)
            .map(|conversation| json!({ "conversation": conversation }))
            .map_err(|_| OpError::new("internal", "Jarvis could not read the conversation")),
        Err(ViewError::NotFound) => Err(OpError::new("action_not_found", "no such action")),
        Err(ViewError::Store(error)) => {
            tracing::error!(%error, "conversation view store error");
            Err(OpError::new(
                "internal",
                "Jarvis could not read the conversation",
            ))
        }
    }
}

/// `action.resolve` (§5.2.2): approve, skip or revise (with a non-empty
/// note), and (#2816) schedule (with a `when`), send now, cancel schedule or
/// back to queue, through the real handler; exactly-once is the store's CAS.
pub async fn resolve_action(
    actions: &dyn ApprovalActionHandler,
    action_id: &str,
    verb: &str,
    note: Option<&str>,
    when: Option<&str>,
) -> Result<Value, OpError> {
    if action_id.is_empty() {
        return Err(OpError::new("bad_request", "action_id is required"));
    }
    let outcome = match verb {
        "approve" => actions.approve(action_id).await,
        "skip" => actions.skip(action_id).await,
        "revise" => match note.map(str::trim).filter(|n| !n.is_empty()) {
            Some(note) => actions.revise(action_id, note).await,
            None => return Err(OpError::new("bad_request", "revise needs a note")),
        },
        "schedule" => {
            let Some(when) = when.map(str::trim).filter(|w| !w.is_empty()) else {
                return Err(OpError::new("bad_request", "schedule needs a send time"));
            };
            let now = chrono::Utc::now().with_timezone(&timeparse::owner_zone());
            let at_ms = web_send_at(when, now).map_err(|m| OpError::new("bad_request", m))?;
            actions.schedule(action_id, at_ms).await
        }
        "send_now" => actions.send_now(action_id).await,
        "cancel_schedule" => actions.cancel_schedule(action_id).await,
        "back_to_queue" => actions.back_to_queue(action_id).await,
        // #3234 — the Discord recovery button: restore a superseded draft.
        "recompose" => actions.recompose(action_id).await,
        // #3234 — Decline on a calendar auto-accept notice.
        "cal_decline" => actions.calendar_decline(action_id).await,
        _ => {
            return Err(OpError::new(
                "bad_request",
                "verb must be approve, skip, revise, schedule, send_now, cancel_schedule, \
                 back_to_queue, recompose or cal_decline",
            ))
        }
    };
    web_outcome_json(&outcome).map(|outcome| json!({ "outcome": outcome }))
}

/// `action.resolve` verb `quick_refine` (#3234): the Discord select's quick
/// refine, through the shared [`augmentagent_approval_discord::quick_refine`].
pub async fn refine_action(
    store: &Store,
    actions: &dyn ApprovalActionHandler,
    action_id: &str,
    preset: Option<&str>,
) -> Result<Value, OpError> {
    use augmentagent_approval_discord::{quick_refine as refine, Refine};
    if action_id.is_empty() {
        return Err(OpError::new("bad_request", "action_id is required"));
    }
    let Some(preset) = preset.map(str::trim).filter(|p| !p.is_empty()) else {
        return Err(OpError::new("bad_request", "quick_refine needs a preset"));
    };
    match refine(store, actions, action_id, preset).await {
        Refine::UnknownPreset => Err(OpError::new("bad_request", "Unknown refine preset.")),
        Refine::LimitReached => Err(OpError::new(
            "bad_request",
            "Refine limit reached for this draft. Approve, Skip, or use Revise for a free-form edit.",
        )),
        Refine::Ran(outcome) => web_outcome_json(&outcome).map(|outcome| json!({ "outcome": outcome })),
    }
}

/// #2816 — a web `when` as epoch-ms, read in `now`'s zone (the owner's): a
/// Schedule preset token resolves exactly like Discord's select, anything
/// else is free text in the grammar Slack's custom time uses. Unreadable,
/// ambiguous, too soon or too far out is refused with the parser's message.
pub fn web_send_at<Tz: TimeZone>(when: &str, now: DateTime<Tz>) -> Result<i64, String> {
    let when = when.trim();
    if timeparse::SCHEDULE_PRESETS
        .iter()
        .any(|(_, token)| *token == when)
    {
        let now_ms = now.timestamp_millis();
        let at_ms = timeparse::resolve_token_in(when, now)?;
        timeparse::validate_send_at(at_ms, now_ms)?;
        return Ok(at_ms);
    }
    timeparse::resolve_send_at_in(when, now)
        .map(|resolved| resolved.at_ms)
        .map_err(|e| e.message().to_string())
}

/// The one mapping from a handler outcome to the dashboard's
/// `{kind, summary}` (plus `text`/`link`, `local` or `message` where §5.2.2
/// allows). `AlreadyResolved` and `NotFound` are refusals.
pub fn web_outcome_json(outcome: &ApprovalActionOutcome) -> Result<Value, OpError> {
    use ApprovalActionOutcome as O;
    let plain = |kind: &str, summary: String| Ok(json!({"kind": kind, "summary": summary}));
    match outcome {
        O::NotFound => Err(OpError::new("action_not_found", "no such action")),
        // #3234 — a superseded draft says why, with Discord's #1199 copy, and
        // whether Recompose can restore it.
        O::AlreadyResolved { status, detail } if status == "superseded" => Ok(json!({
            "kind": "superseded",
            "summary": augmentagent_approval_discord::outcome::resolved_message(status, detail.as_deref()),
            "recompose": augmentagent_approval_discord::outcome::offers_recompose(status, detail.as_deref()),
        })),
        O::AlreadyResolved { status, .. } => Err(OpError::new(
            "already_resolved",
            format!("already resolved ({status})"),
        )),
        O::Approved => plain("approved", "Approved and sent.".into()),
        O::CalendarCreated {
            already_existed, ..
        } => plain(
            "calendar_created",
            if *already_existed {
                "The calendar event already existed.".into()
            } else {
                "Calendar event created.".into()
            },
        ),
        O::CalendarResponded {
            response, summary, ..
        } => plain(
            "calendar_responded",
            format!("Responded {response} to {summary}."),
        ),
        O::CalendarRescheduled {
            summary,
            when,
            already_there,
            ..
        } => plain(
            "calendar_rescheduled",
            if *already_there {
                format!("{summary} was already at {when}.")
            } else {
                format!("{summary} moved to {when}.")
            },
        ),
        O::DocumentSigned { .. } => plain("document_signed", "Document signed.".into()),
        O::ManualSendReady { text, link } => Ok(json!({
            "kind": "manual_send_ready",
            "summary": "Not sent: send this yourself.",
            "text": text,
            "link": link,
        })),
        O::Skipped => plain("skipped", "Skipped.".into()),
        O::Revised { .. } => plain(
            "revised",
            "Draft revised: the card shows the new version, still waiting for your approval."
                .into(),
        ),
        O::Scheduled { local, .. } => Ok(json!({
            "kind": "scheduled",
            "summary": format!("Scheduled for {local}."),
            "local": local,
        })),
        O::Unscheduled => plain("unscheduled", "Back in the queue.".into()),
        O::CancelledSchedule => plain("cancelled_schedule", "Scheduled send cancelled.".into()),
        O::Recomposed => plain("recomposed", "Draft restored for approval.".into()),
        // #2816 — another click's operation is in flight (or already
        // recorded); nothing ran here, so this is not a failure.
        O::Failed { message } if message == crate::approval_context::IN_FLIGHT_GUARD_MESSAGE => {
            plain(
                "already_in_progress",
                "Already being handled elsewhere — no duplicate was sent.".into(),
            )
        }
        O::Failed { message } => Ok(json!({
            "kind": "failed",
            "summary": "Failed: the action is still pending.",
            "message": message,
        })),
    }
}

/// `serve` startup: with `AUGMENTAGENT_WEB_SOCKET` set, sweep interrupted web
/// turns, then open the socket. Unset → disabled, logged once.
pub fn start(
    wiki: Option<&PathBuf>,
    store: Arc<Store>,
    query: impl FnOnce(PathBuf) -> Arc<dyn augmentagent_approval_discord::QueryHandler>,
    actions: Option<Arc<dyn ApprovalActionHandler>>,
    commands: Vec<Arc<dyn crate::web_turn_runner::WebCommand>>,
    conversations: Arc<ConversationViewer>,
    stop: CancellationToken,
) -> Option<tokio::task::JoinHandle<anyhow::Result<()>>> {
    let Some(value) = std::env::var_os("AUGMENTAGENT_WEB_SOCKET") else {
        tracing::info!("Jarvis Dashboard web surface disabled: AUGMENTAGENT_WEB_SOCKET is unset");
        return None;
    };
    let path = match socket_path(&value) {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!("Jarvis Dashboard web surface disabled: {error:#}");
            return None;
        }
    };
    let Some(wiki) = wiki else {
        tracing::warn!("Jarvis Dashboard web surface disabled: no wiki directory");
        return None;
    };
    match store.web_restart_sweep() {
        Ok(0) => {}
        Ok(n) => tracing::warn!(
            turns = n,
            "web turns interrupted by a restart marked failed"
        ),
        Err(error) => {
            tracing::error!("Jarvis Dashboard web surface disabled: restart sweep failed: {error}");
            return None;
        }
    }
    let listener = match Listener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            tracing::warn!("Jarvis Dashboard web surface disabled: {error:#}");
            return None;
        }
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let handler = query(wiki.clone());
    let runner = WebTurnRunner::with_commands_and_uploads(
        Arc::clone(&store),
        handler,
        cwd.display().to_string(),
        commands,
        Some(crate::web_attachments::upload_dir(&path)),
    );
    let surface = Arc::new(WebSurface::with_viewer(store, runner, actions, conversations));
    tracing::info!(socket = %path.display(), "Jarvis Dashboard web surface listening");
    Some(tokio::spawn(async move {
        if let Err(error) = listener.serve(surface, stop.clone()).await {
            tracing::warn!("Jarvis Dashboard web surface stopped: {error:#}");
            // An optional listener failing must not stop the daemon.
            stop.cancelled().await;
        }
        Ok(())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface_conformance_tests::{isolated, querier};
    use crate::web_surface_transport::respond;
    use augmentagent_channel_core::providers::ProviderKind;
    use augmentagent_channel_core::surface_conformance::RecordingNativeProvider;

    async fn call(surface: &WebSurface, request: Value) -> Value {
        respond(request.to_string().as_bytes(), surface).await
    }

    #[tokio::test]
    async fn web_surface_round_trips_every_op() {
        let Some(root) = isolated(
            "web_surface::tests::web_surface_round_trips_every_op",
            "WEB_SURFACE_OPS_ROOT",
        ) else {
            return;
        };
        let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
        let handler = querier(&root, &provider);
        let store = handler.conversation_store.clone().unwrap();
        let runner = WebTurnRunner::new(
            Arc::clone(&store),
            Arc::new(handler),
            root.display().to_string(),
        );
        let surface = WebSurface::new(Arc::clone(&store), runner, None);

        let created = call(&surface, json!({"v":1,"op":"thread.create"})).await;
        assert_eq!(created["ok"], true);
        let thread = created["thread"].clone();
        let keys: Vec<&String> = thread.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "archived",
                "changed_at",
                "created_at",
                "id",
                "pinned",
                "title",
                "updated_at"
            ]
        );
        assert_eq!(thread["title"], "New thread");
        assert_eq!(thread["pinned"], false);
        let id = thread["id"].as_str().unwrap().to_string();

        let titled = call(
            &surface,
            json!({"v":1,"op":"thread.create","title":"Plans"}),
        )
        .await;
        assert_eq!(titled["thread"]["title"], "Plans");
        let renamed = call(
            &surface,
            json!({"v":1,"op":"thread.rename","thread_id":id,"title":"Trip"}),
        )
        .await;
        assert_eq!(renamed["thread"]["title"], "Trip");
        let set = call(
            &surface,
            json!({"v":1,"op":"thread.set","thread_id":id,"pinned":true}),
        )
        .await;
        assert_eq!(
            (
                set["thread"]["pinned"].clone(),
                set["thread"]["archived"].clone()
            ),
            (json!(true), json!(false))
        );

        let submit = json!({"v":1,"op":"turn.submit","thread_id":id,"turn_id":"t1","text":"hello"});
        let submitted = call(&surface, submit.clone()).await;
        assert_eq!(
            submitted,
            json!({"ok":true,"turn_id":"t1","status":"queued"})
        );
        for _ in 0..500 {
            if store.web_turn("t1").unwrap().status.as_str() == "done" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            call(&surface, submit).await["status"],
            "done",
            "idempotent replay"
        );
        let cancel = call(&surface, json!({"v":1,"op":"turn.cancel","turn_id":"t1"})).await;
        assert_eq!(cancel, json!({"ok":true,"turn_id":"t1","status":"done"}));
        let reset = call(
            &surface,
            json!({"v":1,"op":"thread.reset_session","thread_id":id}),
        )
        .await;
        assert_eq!(reset["thread"]["id"], id.as_str());

        let code = |v: Value| v["code"].as_str().unwrap().to_string();
        let changed =
            json!({"v":1,"op":"turn.submit","thread_id":id,"turn_id":"t1","text":"other"});
        assert_eq!(code(call(&surface, changed).await), "turn_conflict");
        let missing = json!({"v":1,"op":"thread.rename","thread_id":"nope","title":"x"});
        assert_eq!(code(call(&surface, missing).await), "thread_not_found");
        let big = json!({"v":1,"op":"turn.submit","thread_id":id,"turn_id":"t2","text":"x".repeat(32 * 1024 + 1)});
        assert_eq!(code(call(&surface, big).await), "text_too_large");
        let gone = json!({"v":1,"op":"turn.cancel","turn_id":"nope"});
        assert_eq!(code(call(&surface, gone).await), "turn_not_found");
        let no_action = json!({"v":1,"op":"conversation.read","action_id":"nope"});
        assert_eq!(code(call(&surface, no_action).await), "action_not_found");
        let blank = json!({"v":1,"op":"conversation.read","action_id":""});
        assert_eq!(code(call(&surface, blank).await), "bad_request");
        let action = store
            .log_action(
                "m1",
                Some("T"),
                "peer",
                "subj",
                Some("hi"),
                Some("hello"),
                augmentagent_store::ActionStatus::Pending,
            )
            .unwrap();
        let read = call(
            &surface,
            json!({"v":1,"op":"conversation.read","action_id":action,"limit":10}),
        )
        .await;
        assert_eq!(read["ok"], true, "{read}");
        assert_eq!(read["conversation"]["action_id"], action.as_str());
        assert_eq!(read["conversation"]["draft_body"], "hello");
        let attached = json!({"v":1,"op":"turn.submit","thread_id":id,"turn_id":"t4","text":"hi",
            "attachments":["0f8fad5b-d9cb-469f-a165-70867728950e"]});
        assert_eq!(code(call(&surface, attached).await), "bad_request", "no upload dir, no attachments");
        let extra = json!({"v":1,"op":"thread.create","colour":"red"});
        assert_eq!(code(call(&surface, extra).await), "bad_request");
        let archived = json!({"v":1,"op":"thread.set","thread_id":id,"archived":true});
        call(&surface, archived).await;
        let late = json!({"v":1,"op":"turn.submit","thread_id":id,"turn_id":"t3","text":"hi"});
        assert_eq!(code(call(&surface, late).await), "thread_archived");
    }
}

#[cfg(test)]
mod loop_resolve_tests {
    use super::*;
    use crate::surface_conformance_tests::{isolated, querier};
    use crate::web_surface_transport::respond;
    use augmentagent_approval_discord::{web_loop_ref, LoopPoster, WebAwareLoopPoster};
    use augmentagent_channel_core::providers::ProviderKind;
    use augmentagent_channel_core::surface_conformance::RecordingNativeProvider;

    async fn call(surface: &WebSurface, request: Value) -> Value {
        respond(request.to_string().as_bytes(), surface).await
    }

    /// #2817 — a web reminder's Acknowledge / Dismiss buttons.
    #[tokio::test]
    async fn loop_resolve_acks_and_dismisses_web_reminders_once() {
        let Some(root) = isolated(
            "web_surface::loop_resolve_tests::loop_resolve_acks_and_dismisses_web_reminders_once",
            "WEB_SURFACE_LOOP_ROOT",
        ) else {
            return;
        };
        let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
        let handler = querier(&root, &provider);
        let store = handler.conversation_store.clone().unwrap();
        let runner = WebTurnRunner::new(Arc::clone(&store), Arc::new(handler), root.display().to_string());
        let surface = WebSurface::new(Arc::clone(&store), runner, None);
        let thread = store.web_create_thread(None).unwrap().id;
        let channel_ref = web_loop_ref(&thread);
        let loop_id = store
            .create_user_loop_with_model("owner", "web", &channel_ref, 3600, "meds", None, None, None, None, true)
            .unwrap();
        store.open_nag_cycle(&loop_id, 1_000).unwrap();
        let poster = WebAwareLoopPoster::new(Arc::clone(&store), None);
        poster.post_reminder(&channel_ref, "take meds", &loop_id, 1_000).await.unwrap();
        let turn_id: String = store
            .with_conn(|c| c.query_row("SELECT turn_id FROM web_loop_controls", [], |r| r.get(0)))
            .unwrap();

        let acked = call(&surface, json!({"v":1,"op":"loop.resolve","turn_id":turn_id,"verb":"ack"})).await;
        assert_eq!(acked, json!({"ok":true,"turn_id":turn_id,"outcome":"acknowledged"}));
        let again = call(&surface, json!({"v":1,"op":"loop.resolve","turn_id":turn_id,"verb":"dismiss"})).await;
        assert_eq!(again["outcome"], "already_handled");
        assert!(store.list_user_loops("owner").unwrap()[0].nag_cycle_ms.is_none());

        store.open_nag_cycle(&loop_id, 2_000).unwrap();
        poster.post_reminder(&channel_ref, "take meds", &loop_id, 2_000).await.unwrap();
        let second: String = store
            .with_conn(|c| c.query_row("SELECT turn_id FROM web_loop_controls WHERE cycle_ms = 2000", [], |r| r.get(0)))
            .unwrap();
        let dismissed = call(&surface, json!({"v":1,"op":"loop.resolve","turn_id":second,"verb":"dismiss"})).await;
        assert_eq!(dismissed["outcome"], "dismissed");

        let code = |v: Value| v["code"].as_str().unwrap().to_string();
        let bad = json!({"v":1,"op":"loop.resolve","turn_id":second,"verb":"approve"});
        assert_eq!(code(call(&surface, bad).await), "bad_request");
        let missing = json!({"v":1,"op":"loop.resolve","turn_id":"nope","verb":"ack"});
        assert_eq!(code(call(&surface, missing).await), "turn_not_found");
    }
}

#[cfg(test)]
mod alert_control_tests {
    use super::*;
    use crate::surface_conformance_tests::{isolated, querier};
    use crate::web_surface_transport::respond;
    use augmentagent_channel_core::providers::ProviderKind;
    use augmentagent_channel_core::surface_conformance::RecordingNativeProvider;
    use augmentagent_store::owner_alerts::{AlertState, NewOwnerAlert, Urgency};

    async fn call(surface: &WebSurface, request: Value) -> Value {
        respond(request.to_string().as_bytes(), surface).await
    }

    fn alert(store: &Store, id: &str, now: i64) {
        store
            .insert_owner_alert(
                &NewOwnerAlert {
                    id,
                    source_url: "https://mail.example/thread",
                    sender: "Landlord",
                    action: "Sign the lease renewal",
                    reason: "Due Friday",
                    urgency: Urgency::High,
                    due_at_ms: Some(now + 86_400_000),
                    timezone: "America/New_York",
                    meeting_id: None,
                    expires_at_ms: now + 2 * 86_400_000,
                    text_after_ms: now + 3_600_000,
                },
                now,
            )
            .unwrap();
    }

    /// #3233 — the app's Mark as seen / Snooze / Mark done run the same store
    /// transitions as the Discord buttons (`owner_alerts::control`).
    #[tokio::test]
    async fn alert_control_runs_the_discord_button_transitions() {
        let Some(root) = isolated(
            "web_surface::alert_control_tests::alert_control_runs_the_discord_button_transitions",
            "WEB_SURFACE_ALERT_ROOT",
        ) else {
            return;
        };
        let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
        let handler = querier(&root, &provider);
        let store = handler.conversation_store.clone().unwrap();
        let runner = WebTurnRunner::new(Arc::clone(&store), Arc::new(handler), root.display().to_string());
        let surface = WebSurface::new(Arc::clone(&store), runner, None);
        let now = chrono::Utc::now().timestamp_millis();
        alert(&store, "lease", now);

        let snoozed = call(&surface, json!({"v":1,"op":"alert.control","alert_id":"lease","verb":"snooze"})).await;
        assert_eq!(snoozed["ok"], true, "{snoozed}");
        assert_eq!(snoozed["state"], "open");
        let until = store.owner_alert("lease").unwrap().unwrap().snoozed_until_ms.unwrap();
        assert!(until >= now + 590_000 && until <= now + 700_000, "ten minutes: {until}");
        assert!(snoozed["message"].as_str().unwrap().contains("Snoozed"));

        let seen = call(&surface, json!({"v":1,"op":"alert.control","alert_id":"lease","verb":"ack"})).await;
        assert_eq!(seen["state"], "acknowledged");
        assert_eq!(store.owner_alert("lease").unwrap().unwrap().state, AlertState::Acknowledged);

        let done = call(&surface, json!({"v":1,"op":"alert.control","alert_id":"lease","verb":"resolve"})).await;
        assert_eq!(done["state"], "resolved");
        let again = call(&surface, json!({"v":1,"op":"alert.control","alert_id":"lease","verb":"ack"})).await;
        assert_eq!(again["state"], "resolved", "a resolved alert stays resolved");
        assert!(again["message"].as_str().unwrap().contains("Already resolved"));

        let code = |v: Value| v["code"].as_str().unwrap().to_string();
        let bad = json!({"v":1,"op":"alert.control","alert_id":"lease","verb":"delete"});
        assert_eq!(code(call(&surface, bad).await), "bad_request");
        let missing = json!({"v":1,"op":"alert.control","alert_id":"nope","verb":"ack"});
        assert_eq!(code(call(&surface, missing).await), "alert_not_found");
    }
}
