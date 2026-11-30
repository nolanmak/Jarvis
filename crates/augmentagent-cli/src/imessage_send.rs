//! iMessage replies through the approval card (#1303).
//!
//! Approve never touches Messages. It claims the action (`pending →
//! sending`) and queues one outbox row; the Mac-side sender claims that row,
//! sends it, verifies the result in `chat.db` and reports back through
//! `augmentagent imessage outbox complete`, which is what finally flips the
//! action to `sent` or `error` (#1304).

use std::path::PathBuf;

use augmentagent_approval_discord::ApprovalActionOutcome;
use augmentagent_store::rusqlite::{params, OptionalExtension};
use augmentagent_store::{
    ActionStatus, ActionWithEmail, ImessageOutboxItem, ImessageOutboxStatus, ImessageSendOutcome,
    NewImessageOutboxItem, Store, TriageResult,
};

use crate::ReplyApprover;

pub(crate) const PLATFORM: &str = "imessage";

/// Where approve reads conversations from and whether sends are armed.
/// Built from the environment in the daemon; tests set it directly.
#[derive(Debug, Clone, Default)]
pub(crate) struct ImessageSendConfig {
    pub bundle_dir: Option<PathBuf>,
    pub send_enabled: bool,
    /// #2283 — SMS/RCS threads may be sent (`AUGMENTAGENT_IMESSAGE_SMS_ENABLED`).
    pub phone_services: bool,
    /// SMS relay dispatch is separately opt-in.
    pub sms_send_enabled: bool,
}

impl ImessageSendConfig {
    pub(crate) fn from_env() -> Self {
        Self {
            bundle_dir: augmentagent_channel_imessage::ImessageConfig::load().map(|c| c.repo_dir),
            send_enabled: augmentagent_channel_imessage::send_enabled(),
            phone_services: augmentagent_channel_imessage::sms_enabled(),
            sms_send_enabled: augmentagent_channel_imessage::config::sms_send_enabled(),
        }
    }
}

/// How an iMessage send claims its action row (#1640).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImessageClaim {
    /// Approve on a pending card: `pending → sending`.
    Approve,
    /// The scheduled-send engine at fire time: `scheduled → sending`, only
    /// once the row is due.
    Due { now_ms: i64 },
    /// Send now on a scheduled card: `scheduled → sending` immediately.
    SendNow,
}

impl ReplyApprover {
    /// Approve on an iMessage card. A compose carrying a live `--send-at`
    /// proposal arms the schedule instead of sending, as Gmail does (#502,
    /// #1640). Otherwise every refusal happens before the claim, so a refused
    /// card stays `pending` and can be approved again once the cause is fixed.
    pub(crate) async fn approve_imessage(
        &self,
        action_id: &str,
        action: ActionWithEmail,
    ) -> ApprovalActionOutcome {
        if let Ok(Some(at_ms)) = self.store.action_scheduled_at(action_id) {
            if crate::send_at_proposal_is_live(at_ms, chrono::Utc::now().timestamp_millis()) {
                return self.run_schedule(action_id, at_ms).await;
            }
        }
        self.send_imessage(action_id, action, ImessageClaim::Approve).await
    }

    /// The checks every iMessage send needs, wherever it starts: sending is
    /// on, the thread resolves to a target, that conversation may receive
    /// sends, and the draft has text once card markers are removed. Schedule
    /// runs them before arming so the engine never claims a row it can only
    /// fail (#1640); the fire runs them again because any of them can change
    /// in between.
    pub(crate) fn imessage_preflight(
        &self,
        action: &ActionWithEmail,
    ) -> Result<(augmentagent_channel_imessage::ImessageTarget, String), String> {
        if !self.imessage.send_enabled {
            return Err(format!(
                "iMessage sending is off; set {}=1 on the agent to enable it",
                augmentagent_channel_imessage::ENV_SEND_ENABLED
            ));
        }
        let Some(bundle_dir) = self.imessage.bundle_dir.as_deref() else {
            return Err("no iMessage bundle configured; set AUGMENTAGENT_IMESSAGE_REPO_DIR".into());
        };
        let conversations = augmentagent_channel_imessage::Bundle::open(bundle_dir)
            .conversations()
            .map_err(|e| format!("reading the iMessage bundle: {e:#}"))?;
        let thread_id = action.email.thread_id.as_deref().unwrap_or_default();
        let target = augmentagent_channel_imessage::resolve_target_for(
            thread_id,
            &conversations,
            self.imessage.phone_services,
        )
            .map_err(|e| format!("cannot send: {e}"))?;
        if target.service == "SMS" && !self.imessage.sms_send_enabled {
            return Err(format!(
                "SMS sending is off; set {}=1 on the agent to enable it",
                augmentagent_channel_imessage::config::ENV_SMS_SEND_ENABLED
            ));
        }
        // Keyed on the chat identifier for groups too, so owner defaults and
        // denials apply the same way (#1738); the guid is only the target.
        match self.store.is_imessage_outbound_allowed(&target.conversation) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!(
                    "this conversation is not allowed to receive sends; run \
                     `augmentagent imessage allow-outbound {}` to allow it",
                    target.conversation
                ))
            }
            Err(e) => return Err(format!("checking the outbound allowlist: {e}")),
        }
        let Some(draft) = action.action.draft_body.as_deref() else {
            return Err("no draft body on action; cannot send".into());
        };
        let body = augmentagent_approval_discord::strip_assumes_for_send(draft);
        if body.trim().is_empty() {
            return Err("draft is empty after removing card markers; cannot send".into());
        }
        Ok((target, body))
    }

    /// Claim the row and queue exactly one outbox row for the Mac sender.
    /// Approve refuses before claiming. A scheduled send claims first and
    /// then re-checks: a refusal found at fire time (the conversation was
    /// denied, sending turned off) ends the schedule as a retry-exempt error
    /// that names the cause, with no outbox row (#1640 AC-2). Enqueueing
    /// happens only now, never when the schedule is armed: the outbox drops
    /// rows the Mac has not picked up within an hour.
    pub(crate) async fn send_imessage(
        &self,
        action_id: &str,
        action: ActionWithEmail,
        claim: ImessageClaim,
    ) -> ApprovalActionOutcome {
        let failed = |message: String| ApprovalActionOutcome::Failed { message };
        let (target, body) = match claim {
            ImessageClaim::Approve => {
                let checked = match self.imessage_preflight(&action) {
                    Ok(checked) => checked,
                    Err(message) => return failed(message),
                };
                match self.store.claim_action_for_send(
                    action_id,
                    ActionStatus::Pending,
                    crate::decision_source(),
                ) {
                    Ok(true) => {}
                    Ok(false) => return Self::resolved_outcome(&self.store, action_id),
                    Err(e) => return failed(format!("claim for send failed: {e}")),
                }
                checked
            }
            ImessageClaim::Due { .. } | ImessageClaim::SendNow => {
                if let Err(message) = self.imessage_preflight(&action) {
                    return failed(message);
                }
                let (source, claimed) = match claim {
                    ImessageClaim::Due { now_ms } => (
                        "scheduled-send-engine",
                        self.store.claim_due_action_for_send(action_id, now_ms, "scheduled-send-engine"),
                    ),
                    _ => (
                        crate::decision_source(),
                        self.store.claim_action_for_send(
                            action_id,
                            ActionStatus::Scheduled,
                            crate::decision_source(),
                        ),
                    ),
                };
                match claimed {
                    Ok(true) => {}
                    Ok(false) => return Self::resolved_outcome(&self.store, action_id),
                    Err(e) => return failed(format!("claim for send failed: {e}")),
                }
                // Re-read after the claim: Revise can change a scheduled
                // draft, and the fire must send the text the owner last saw.
                let fresh = self.handle_load(action_id).unwrap_or(action);
                match self.imessage_preflight(&fresh) {
                    Ok(checked) => checked,
                    Err(message) => {
                        let _ = self.store.finish_send_error(
                            action_id,
                            &message,
                            Some(augmentagent_channel_email::RETRY_EXEMPT_RETRY_COUNT),
                            source,
                        );
                        return failed(message);
                    }
                }
            }
        };
        let item = NewImessageOutboxItem {
            action_id,
            target: &target.target,
            target_kind: target.kind,
            service: &target.service,
            body: &body,
        };
        if let Err(e) = self.store.enqueue_imessage_outbox(&item) {
            let msg = format!("queueing the iMessage send failed: {e}");
            let _ =
                self.store
                    .update_action_status(action_id, ActionStatus::Error, None, Some(&msg));
            return failed(msg);
        }
        // Keep the text that will actually go out on the row.
        let _ = self.store.with_conn(|c| {
            c.execute(
                "UPDATE actions SET draftBody = ?2 WHERE id = ?1",
                augmentagent_store::rusqlite::params![action_id, body],
            )
        });
        tracing::info!(action_id, ?claim, "imessage send queued for the Mac sender");
        ApprovalActionOutcome::Approved
    }

    pub(crate) fn skip_imessage(
        &self,
        action_id: &str,
        action: ActionWithEmail,
    ) -> ApprovalActionOutcome {
        match self.store.try_resolve_action(
            action_id,
            ActionStatus::Rejected,
            crate::decision_source(),
            Some("skipped by approver"),
        ) {
            Ok(true) => {}
            Ok(false) => return Self::resolved_outcome(&self.store, action_id),
            Err(e) => {
                return ApprovalActionOutcome::Failed {
                    message: format!("skip: resolve failed: {e}"),
                }
            }
        }
        let _ = self
            .store
            .mark_email_processed(&action.email.message_id, TriageResult::Reply);
        ApprovalActionOutcome::Skipped
    }
}

/// How long a claimed row may go unreported before its outcome is unknown.
/// Must exceed the sender's worst case: the first Apple event after
/// Messages starts took 60.6 s in #1280, plus up to 30 s of verification.
pub(crate) const ENV_CLAIM_TIMEOUT_SECS: &str = "AUGMENTAGENT_IMESSAGE_CLAIM_TIMEOUT_SECS";
const DEFAULT_CLAIM_TIMEOUT_SECS: i64 = 600;
/// How long an approved reply may wait for the Mac before it is dropped.
pub(crate) const ENV_OUTBOX_MAX_AGE_SECS: &str = "AUGMENTAGENT_IMESSAGE_OUTBOX_MAX_AGE_SECS";
const DEFAULT_OUTBOX_MAX_AGE_SECS: i64 = 3600;

pub(crate) const UNKNOWN_OUTCOME: &str = "iMessage send outcome unknown: the Mac sender claimed \
     it but never reported back, so it may or may not have been sent. Check Messages before \
     resending.";
pub(crate) const EXPIRED: &str = "iMessage send expired before the Mac sender picked it up. \
     Is the Mac awake and the sender installed?";

fn env_secs(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

#[derive(clap::Subcommand, Debug, Clone)]
pub(crate) enum OutboxOp {
    /// Scheduler liveness and local permission diagnostics; never claims a send.
    Heartbeat {
        #[arg(long)] error: Option<String>,
    },
    Health,
    /// Hand the oldest queued reply to the calling sender. Prints one JSON
    /// line: `{"version":1,"item":null}` or the item to send.
    Claim {
        /// Accepted for clarity; output is always JSON.
        #[arg(long)]
        json: bool,
    },
    /// Report what the sender observed in chat.db for a claimed item.
    Complete {
        id: i64,
        #[arg(long, value_parser = ["sent", "failed", "unknown"])]
        status: String,
        /// `message.error` from chat.db.
        #[arg(long)]
        error_code: Option<i64>,
        #[arg(long)]
        reason: Option<String>,
        /// `message.guid` of the sent row.
        #[arg(long)]
        message_guid: Option<String>,
    },
    /// Recent outbox rows: id, status, age and action. Never bodies or targets.
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

/// Fail expired queued rows and stale claims, and flip their actions to
/// `error`. Returns the rows that changed so the daemon can notify.
pub(crate) fn reconcile_outbox(store: &Store) -> anyhow::Result<Vec<ImessageOutboxItem>> {
    let now = chrono::Utc::now().timestamp_millis();
    crate::owner_alerts::enqueue_digest(store,now)?;
    store.enqueue_owner_alert_texts(now)?;
    store.reconcile_owner_alert_texts(now)?;
    let claim_timeout_ms = env_secs(ENV_CLAIM_TIMEOUT_SECS, DEFAULT_CLAIM_TIMEOUT_SECS) * 1000;
    let max_age_ms = env_secs(ENV_OUTBOX_MAX_AGE_SECS, DEFAULT_OUTBOX_MAX_AGE_SECS) * 1000;
    let mut changed = store.expire_imessage_outbox_claims(claim_timeout_ms)?;
    for row in &changed {
        store.finish_send_error(&row.action_id, UNKNOWN_OUTCOME, None, "imessage")?;
    }
    let expired = store.expire_imessage_outbox_queued(max_age_ms)?;
    for row in &expired {
        store.finish_send_error(&row.action_id, EXPIRED, None, "imessage")?;
    }
    changed.extend(expired);
    Ok(changed)
}

fn claim_json(item: Option<&ImessageOutboxItem>, send_by_ms: Option<i64>) -> String {
    let item = item.map(|i| {
        let mut value = serde_json::json!({
            "id": i.id,
            "target": i.target,
            "target_kind": i.target_kind.as_str(),
            "service": i.service,
            "body": i.body,
        });
        if let Some(deadline) = send_by_ms { value["send_by_ms"] = deadline.into(); }
        value
    });
    // Fixed key order: the contract is one exact line (#1304 AC-1).
    format!(
        "{{\"version\":1,\"item\":{}}}",
        item.unwrap_or(serde_json::Value::Null)
    )
}

/// Apply a sender report to the outbox row and its action.
pub(crate) fn complete(
    store: &Store,
    id: i64,
    outcome: &ImessageSendOutcome,
) -> anyhow::Result<ImessageOutboxItem> {
    let Some(before) = store.get_imessage_outbox(id)? else {
        anyhow::bail!("no outbox item {id}");
    };
    // The report may have committed before SSH dropped its response. Accept
    // that exact report again so the Mac can retire its durable journal.
    let repeated = match outcome {
        ImessageSendOutcome::Sent { message_guid } => before.status == ImessageOutboxStatus::Sent
            && before.message_guid == *message_guid,
        ImessageSendOutcome::Failed { error_code, reason } => before.status == ImessageOutboxStatus::Failed
            && before.error_code == *error_code && before.error_detail.as_deref() == Some(reason.as_str()),
        ImessageSendOutcome::Unknown { reason } => before.status == ImessageOutboxStatus::Unknown
            && before.error_detail.as_deref() == Some(reason.as_str()),
    };
    if !repeated && !store.complete_imessage_outbox(id, outcome)? {
        anyhow::bail!(
            "outbox item {id} is {}, not claimed; nothing changed",
            before.status.as_str()
        );
    }
    let action = store.get_action_with_email(&before.action_id)?;
    match outcome {
        ImessageSendOutcome::Unknown { reason } => {
            store.finish_send_error(&before.action_id, &format!("{UNKNOWN_OUTCOME} {reason}"), None, "imessage")?;
        }
        ImessageSendOutcome::Sent { message_guid } => {
            // A late report for a claim that had already been marked unknown
            // moves the action from that error to sent: it did go out.
            if !store.finish_send_sent(&before.action_id, "imessage")?
                && before.status == ImessageOutboxStatus::Unknown
            {
                store.update_action_status(&before.action_id, ActionStatus::Sent, None, None)?;
            }
            if let Some(a) = &action {
                let _ = store.mark_email_processed(&a.email.message_id, TriageResult::Reply);
                let sent_id = message_guid
                    .clone()
                    .unwrap_or_else(|| format!("imessage-outbox:{id}"));
                crate::record_self_send(
                    store,
                    Some(&sent_id),
                    a.email.thread_id.as_deref(),
                    a.email.account_entity_id.as_deref(),
                    Some(&before.action_id),
                );
            }
        }
        ImessageSendOutcome::Failed { error_code, reason } => {
            let msg = match error_code {
                Some(code) => format!("imessage error {code}"),
                None => format!("imessage send failed: {reason}"),
            };
            store.finish_send_error(&before.action_id, &msg, None, "imessage")?;
        }
    }
    Ok(store.get_imessage_outbox(id)?.expect("row exists"))
}

fn claim_dispatchable_imessage_outbox(
    store: &Store,
    sms_send_enabled: bool,
) -> anyhow::Result<Option<ImessageOutboxItem>> {
    if sms_send_enabled {
        return Ok(store.claim_imessage_outbox()?);
    }
    let now = chrono::Utc::now().timestamp_millis();
    let id = store.with_conn(|c| {
        c.query_row(
            "UPDATE imessage_outbox SET status = 'claimed', claimed_at_ms = ?1 \
             WHERE id = (SELECT id FROM imessage_outbox WHERE status = 'queued' \
                 AND service != 'SMS' \
                 AND NOT EXISTS (SELECT 1 FROM owner_alert_texts WHERE outbox_id=imessage_outbox.id) \
                 AND NOT EXISTS (SELECT 1 FROM owner_alert_digests WHERE outbox_id=imessage_outbox.id) \
                 ORDER BY id LIMIT 1) AND status = 'queued' RETURNING id",
            params![now],
            |row| row.get(0),
        ).optional()
    })?;
    Ok(id.map(|id| store.get_imessage_outbox(id)).transpose()?.flatten())
}

pub(crate) fn run_outbox(store: &Store, op: &OutboxOp) -> anyhow::Result<()> {
    match op {
        OutboxOp::Heartbeat { error } => {
            store.record_owner_text_heartbeat(chrono::Utc::now().timestamp_millis(),error.as_deref())?;
            println!("{{\"version\":1,\"ok\":true}}");
            Ok(())
        }
        OutboxOp::Health => {
            let health = store.owner_text_health(chrono::Utc::now().timestamp_millis(),120_000)?;
            println!("{}",serde_json::json!({"enabled":health.enabled,"healthy":health.healthy,
                "detail":health.detail,"heartbeat_at_ms":health.heartbeat_at_ms,"last_success_at_ms":health.last_success_at_ms}));
            Ok(())
        }
        OutboxOp::Claim { .. } => {
            reconcile_outbox(store)?;
            let now = chrono::Utc::now().timestamp_millis();
            store.enqueue_owner_alert_texts(now)?;
            let item = if augmentagent_channel_imessage::send_enabled() {
                match store.claim_owner_alert_text(now)? {
                    Some(item) => Some(item),
                    None => match store.claim_owner_alert_digest(now)? { Some(item)=>Some(item),None=>claim_dispatchable_imessage_outbox(store, augmentagent_channel_imessage::config::sms_send_enabled())? },
                }
            } else {
                None
            };
            let send_by_ms = match item.as_ref() {
                Some(item) => store.owner_alert_for_outbox(item.id)?.map(|a|
                    (now + 5_000).min(a.expires_at_ms).min(a.due_at_ms.unwrap_or(i64::MAX)))
                    .or(store.owner_alert_digest_deadline(item.id)?.map(|d|(now+5_000).min(d))),
                None => None,
            };
            println!("{}", claim_json(item.as_ref(), send_by_ms));
            Ok(())
        }
        OutboxOp::Complete {
            id,
            status,
            error_code,
            reason,
            message_guid,
        } => {
            let outcome = if status == "sent" {
                ImessageSendOutcome::Sent {
                    message_guid: message_guid.clone(),
                }
            } else if status == "unknown" {
                ImessageSendOutcome::Unknown {
                    reason: reason.clone().unwrap_or_else(|| "sender could not verify delivery".into()),
                }
            } else {
                ImessageSendOutcome::Failed {
                    error_code: *error_code,
                    reason: reason.clone().unwrap_or_else(|| "no reason given".into()),
                }
            };
            let row = complete(store, *id, &outcome)?;
            println!(
                "{}",
                serde_json::json!({"version": 1, "id": row.id, "status": row.status.as_str()})
            );
            Ok(())
        }
        OutboxOp::List { limit } => {
            let now = chrono::Utc::now().timestamp_millis();
            println!("id\tstatus\tage_s\taction_id");
            for r in store.list_imessage_outbox(*limit)? {
                println!(
                    "{}\t{}\t{}\t{}",
                    r.id,
                    r.status.as_str(),
                    (now - r.created_at_ms) / 1000,
                    r.action_id
                );
            }
            Ok(())
        }
    }
}

pub(crate) fn set_allowlist(
    store: &Store,
    outbound: bool,
    allow: bool,
    identifier: &str,
) -> anyhow::Result<()> {
    let changed = match (outbound, allow) {
        (true, true) => store.allow_imessage_outbound(identifier)?,
        (true, false) => store.deny_imessage_outbound(identifier)?,
        (false, true) => store.allow_imessage_inbound(identifier)?,
        (false, false) => store.deny_imessage_inbound(identifier)?,
    };
    let list = if outbound { "outbound" } else { "inbound" };
    let verb = if allow { "enabled on" } else { "explicitly disabled on" };
    if changed {
        println!("{verb} the {list} allowlist");
    } else {
        println!(
            "no change: already {}",
            if allow { "listed" } else { "absent" }
        );
    }
    Ok(())
}

pub(crate) fn print_allowlists(store: &Store) -> anyhow::Result<()> {
    for (label, outbound) in [("outbound", true), ("inbound", false)] {
        println!("{label} defaults\t{}", if store.imessage_contact_default(outbound)? { "all iMessage conversations, groups included (approval required for sends)" } else { "explicit allowlist only" });
        for id in store.list_imessage_denials(outbound)? {
            println!("{label} denied\t{id}");
        }
        for id in store.list_imessage_allowlist(outbound)? {
            println!("{label}\t{id}");
        }
    }
    Ok(())
}

/// `imessage approve|skip <id>` — resolve one iMessage card through the
/// approver without a Discord session. The approver is built with only what
/// iMessage needs; any other platform is refused before it is touched.
pub(crate) async fn run_cli_resolve(
    store: std::sync::Arc<Store>,
    action_id: &str,
    approve: bool,
) -> anyhow::Result<()> {
    let Some(action) = store.get_action_with_email(action_id)? else {
        anyhow::bail!("no action {action_id}");
    };
    if action.email.platform != PLATFORM {
        anyhow::bail!(
            "action {action_id} is not an iMessage card (platform {}); resolve it from its own surface",
            action.email.platform
        );
    }
    let approver = crate::ReplyApprover {
        store: std::sync::Arc::clone(&store),
        gmail: std::sync::Arc::new(crate::ComposioClient::new(String::new())),
        calendar: std::sync::Arc::new(
            augmentagent_channel_calendar::ComposioCalendarClient::new(String::new()),
        ),
        linkedin: None,
        discord: None,
        slack: Default::default(),
        telegram: Default::default(),
        github: None,
        socialapi: None,
        reasoner: std::sync::Arc::new(augmentagent_channel_core::fallback::FallbackReasoner::claude_only()),
        draft_skill: String::new(),
        wiki_root: None,
        nudge: std::sync::OnceLock::new(),
        broker: std::sync::OnceLock::new(),
        imessage: ImessageSendConfig::from_env(),
    };
    let outcome = augmentagent_approval_discord::deciding("cli",async {
        use augmentagent_approval_discord::ApprovalActionHandler;
        if approve {approver.approve(action_id).await} else {approver.skip(action_id).await}
    }).await;
    match outcome {
        ApprovalActionOutcome::Approved => {
            println!("approved: queued for the Mac sender");
            Ok(())
        }
        ApprovalActionOutcome::Skipped => {
            println!("skipped");
            Ok(())
        }
        ApprovalActionOutcome::Failed { message } => anyhow::bail!(message),
        ApprovalActionOutcome::AlreadyResolved { status, .. } => {
            anyhow::bail!("already resolved ({status})")
        }
        other => anyhow::bail!("unexpected outcome: {other:?}"),
    }
}

/// Tell the operator about every failed or unknown send once, through the
/// same flag-notice surface as other channels. Returns how many were posted.
pub(crate) async fn notify_outbox_failures(
    store: &Store,
    broker: &dyn augmentagent_approval_discord::ApprovalBroker,
) -> anyhow::Result<usize> {
    let mut posted = 0;
    let now = chrono::Utc::now().timestamp_millis();
    let health = store.owner_text_health(now, 120_000)?;
    if health.enabled && !health.healthy && store.claim_owner_text_health_notice(now, 600_000)? {
        broker.post_digest("Owner text delivery degraded", &format!(
            "{}. Discord alert reminders remain active. Last confirmed send: {}.",
            health.detail, health.last_success_at_ms.map(|t| t.to_string()).unwrap_or_else(|| "none".into())
        )).await?;
        posted += 1;
    }
    for row in store.unnotified_imessage_outbox_failures()? {
        if row.action_id.starts_with("owner-surface:") {
            if matches!(row.error_detail.as_deref(),Some("owner surface disabled"|"owner binding changed")) {
                store.mark_imessage_outbox_notified(row.id)?;continue;
            }
            if !store.claim_owner_text_failure_notice(now,600_000)? {continue;}
            broker.post_imessage_owner_health(row.id,row.status.as_str()).await?;
            store.mark_imessage_outbox_notified(row.id)?;posted+=1;continue;
        }

        let Some(action) = store.get_action_with_email(&row.action_id)? else {
            if let Some(alert) = store.owner_alert_for_outbox(row.id)? {
                let status = store.owner_alert_text_status(&alert.id)?.unwrap_or_default();
                if status != "cancelled" {
                    // Separate ten-minute cap: health notices cannot starve
                    // alert-specific outcomes. Unposted failures remain eligible.
                    if !store.claim_owner_text_failure_notice(now, 600_000)? { continue; }
                    broker.post_digest("Owner alert text not confirmed", &format!(
                        "Alert {}: {}. {}. Discord reminders remain active. {}",
                        alert.id,status,row.error_detail.as_deref().unwrap_or("check sender health"),alert.source_url
                    )).await?;
                    posted += 1;
                }
            }
            store.mark_imessage_outbox_notified(row.id)?;
            continue;
        };
        let detail = action
            .action
            .error_message
            .clone()
            .or_else(|| row.error_detail.clone())
            .unwrap_or_else(|| row.status.as_str().to_string());
        let reason = format!("iMessage reply not delivered: {detail}");
        if let Err(e) = broker.post_flag_notice(&action.email, &reason).await {
            tracing::warn!(action_id = %row.action_id, "imessage failure notice failed: {e}");
            continue; // retried on the next tick
        }
        store.mark_imessage_outbox_notified(row.id)?;
        posted += 1;
    }
    Ok(posted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use augmentagent_channel_core::cooldown::CooldownLatch;
    use augmentagent_channel_core::fallback::FallbackReasoner;
    use augmentagent_channel_core::reasoner::{Reasoner, ReasonerOpts};
    use augmentagent_store::{Email, ImessageOutboxStatus, ImessageTargetKind};
    use tempfile::TempDir;

    const PHONE: &str = "+15555550100"; // pii-ok synthetic
    const SMS_PHONE: &str = "+15555550111"; // pii-ok synthetic

    struct Redraft;

    #[async_trait::async_trait]
    impl Reasoner for Redraft {
        async fn call(&self, opts: &ReasonerOpts, _m: &str) -> anyhow::Result<String> {
            if opts.system_prompt.contains("You select evidence") {
                return Ok(r#"{"action":"ready","facts":[],"gaps":[]}"#.into());
            }
            Ok("a better reply".into())
        }
    }

    struct Fixture {
        store: Arc<Store>,
        approver: ReplyApprover,
        _dir: TempDir,
    }

    fn fixture(send_enabled: bool) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("bundle");
        std::fs::create_dir_all(bundle.join("conversations")).unwrap();
        let index = serde_json::json!({
            PHONE: {"identifier": PHONE, "dir": "a", "title": "A",
                    "participants": [PHONE], "service": "iMessage"},
            SMS_PHONE: {"identifier": SMS_PHONE, "dir": "b", "title": "B",
                        "participants": [SMS_PHONE], "service": "SMS"},
            "chat900": {"identifier": "chat900", "dir": "c", "title": "G",
                        "participants": [PHONE, SMS_PHONE], "service": "iMessage"},
            "chat901": {"identifier": "chat901", "dir": "d", "title": "H",
                        "participants": [PHONE, SMS_PHONE], "service": "iMessage",
                        "chat_guid": "any;+;chat901"},
        });
        std::fs::write(
            bundle.join("conversations/index.json"),
            serde_json::to_string(&index).unwrap(),
        )
        .unwrap();
        let store = Arc::new(Store::open(&dir.path().join("data.db")).unwrap());
        let latch = CooldownLatch::at(dir.path().join("latch.json"));
        let reasoner = FallbackReasoner::for_tests(
            vec![(
                augmentagent_channel_core::ProviderKind::Claude,
                Arc::new(Redraft) as Arc<dyn Reasoner>,
            )],
            latch,
        );
        let mut approver = crate::test_support::approver_with_store(Arc::clone(&store));
        approver.reasoner = Arc::new(reasoner);
        approver.imessage = ImessageSendConfig {
            bundle_dir: Some(bundle),
            send_enabled,
            sms_send_enabled: false,
            ..Default::default()
        };
        Fixture {
            store,
            approver,
            _dir: dir,
        }
    }

    fn seed(store: &Store, identifier: &str, draft: &str) -> String {
        seed_at(store, identifier, 7, draft)
    }

    fn seed_at(store: &Store, identifier: &str, idx: usize, draft: &str) -> String {
        let msg = format!("imessage:{identifier}:{idx}");
        store
            .upsert_email(&Email {
                attachments: Vec::new(),
                to: String::new(),
                cc: String::new(),
                message_id: msg.clone(),
                thread_id: Some(format!("imessage:{identifier}")),
                from: identifier.into(),
                subject: "[iMessage] A".into(),
                body: "are you free tonight?".into(),
                date: "2026-09-29T12:00:00Z".into(),
                account_entity_id: Some(PLATFORM.into()),
                platform: PLATFORM.into(),
                kind: "dm".into(),
            })
            .unwrap();
        store
            .log_action(
                &msg,
                Some(&format!("imessage:{identifier}")),
                identifier,
                "[iMessage] A",
                Some("are you free tonight?"),
                Some(draft),
                ActionStatus::Pending,
            )
            .unwrap()
    }

    fn status(store: &Store, id: &str) -> String {
        store
            .get_action_with_email(id)
            .unwrap()
            .unwrap()
            .action
            .status
    }

    fn outbox_len(store: &Store) -> usize {
        store.list_imessage_outbox(100).unwrap().len()
    }

    fn failed_message(o: ApprovalActionOutcome) -> String {
        match o {
            ApprovalActionOutcome::Failed { message } => message,
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn approve_imessage_never_sends_private_context_warnings() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let draft = augmentagent_approval_discord::append_needs_input_marker(
            "Can you resend the email?", &[("context".into(), "PRIVATE_CONTEXT_WARNING".into())],
        );
        let id=seed(&f.store, PHONE, &draft);
        assert!(matches!(f.approver.run_approve(&id).await, ApprovalActionOutcome::Approved));
        let rows=f.store.list_imessage_outbox(10).unwrap();
        assert_eq!(rows.len(),1);
        assert_eq!(rows[0].body,"Can you resend the email?");
    }

    #[tokio::test]
    async fn approve_imessage_enqueues_once_and_never_reaches_gmail() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, PHONE, "yes! 8pm? [assumes: owner is free]");
        let out = f.approver.run_approve(&id).await;
        assert!(matches!(out, ApprovalActionOutcome::Approved), "{out:?}");
        let rows = f.store.list_imessage_outbox(10).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.status, ImessageOutboxStatus::Queued);
        assert_eq!(row.action_id, id);
        assert_eq!(row.target, PHONE);
        assert_eq!(row.target_kind, ImessageTargetKind::Handle);
        assert_eq!(row.service, "iMessage");
        assert_eq!(
            row.body,
            augmentagent_approval_discord::strip_assumes_for_send(
                "yes! 8pm? [assumes: owner is free]"
            )
        );
        assert_eq!(status(&f.store, &id), "sending");
    }

    // ---- #1640: scheduled iMessage sends ----

    fn in_an_hour() -> i64 {
        chrono::Utc::now().timestamp_millis() + 3_600_000
    }

    fn scheduled_at(store: &Store, id: &str) -> Option<i64> {
        store.action_scheduled_at(id).unwrap()
    }

    async fn fire(f: &Fixture, id: &str, now_ms: i64) -> augmentagent_channel_email::PlatformFire {
        use augmentagent_channel_email::ScheduledPlatformSender;
        assert!(f.approver.handles(PLATFORM), "the engine must route iMessage rows here");
        f.approver.fire_due(id, now_ms).await
    }

    /// AC-1: scheduling arms the row with no outbox row; nothing goes out
    /// before it is due; when due exactly one outbox row appears and the
    /// action goes `sending` (the Mac's `outbox complete` makes it `sent`).
    #[tokio::test]
    async fn a_scheduled_imessage_is_queued_only_when_due() {
        use augmentagent_channel_email::PlatformFire;
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, PHONE, "Happy birthday!");
        let at = in_an_hour();
        let out = f.approver.run_schedule(&id, at).await;
        assert!(matches!(out, ApprovalActionOutcome::Scheduled { .. }), "{out:?}");
        assert_eq!(status(&f.store, &id), "scheduled");
        assert_eq!(scheduled_at(&f.store, &id), Some(at));
        assert_eq!(outbox_len(&f.store), 0, "never enqueued at arm time");

        assert_eq!(fire(&f, &id, at - 1).await, PlatformFire::LostClaim, "not due yet");
        assert_eq!(outbox_len(&f.store), 0);

        assert_eq!(fire(&f, &id, at).await, PlatformFire::Sent);
        let rows = f.store.list_imessage_outbox(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].action_id.as_str(), rows[0].body.as_str()), (id.as_str(), "Happy birthday!"));
        assert_eq!(status(&f.store, &id), "sending");

        // A second tick finds nothing to do: exactly one send.
        assert_eq!(fire(&f, &id, at + 60_000).await, PlatformFire::LostClaim);
        assert_eq!(outbox_len(&f.store), 1);
        // Review of #2196: a Mac offline past the engine grace does not turn
        // the queued send into a stuck-send error; the outbox owns its
        // timeout (reconcile_outbox), as for an approved send.
        let much_later = chrono::Utc::now().timestamp_millis() + 2 * 3_600_000;
        assert!(!f.store.stuck_sending_actions(much_later, 600_000).unwrap().contains(&id));
    }

    /// Pre-arm refusals: a schedule that could never send is refused and the
    /// card stays pending.
    #[tokio::test]
    async fn scheduling_refuses_what_could_never_send() {
        let f = fixture(true);
        let id = seed(&f.store, PHONE, "hi");
        let msg = failed_message(f.approver.run_schedule(&id, in_an_hour()).await);
        assert!(msg.contains("allow-outbound"), "{msg}");
        assert_eq!(status(&f.store, &id), "pending");

        let off = fixture(false);
        off.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&off.store, PHONE, "hi");
        let msg = failed_message(off.approver.run_schedule(&id, in_an_hour()).await);
        assert!(msg.contains("AUGMENTAGENT_IMESSAGE_SEND_ENABLED"), "{msg}");
        assert_eq!(status(&off.store, &id), "pending");
    }

    /// AC-2: the conversation is denied between scheduling and the fire: the
    /// row ends as a retry-exempt error naming the allowlist, no outbox row.
    #[tokio::test]
    async fn a_conversation_denied_after_scheduling_fails_the_send_without_queueing() {
        use augmentagent_channel_email::PlatformFire;
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, PHONE, "see you at 9");
        let at = in_an_hour();
        assert!(matches!(f.approver.run_schedule(&id, at).await, ApprovalActionOutcome::Scheduled { .. }));
        f.store.deny_imessage_outbound(PHONE).unwrap();
        match fire(&f, &id, at).await {
            PlatformFire::Failed(msg) => assert!(msg.contains("allow-outbound"), "{msg}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(status(&f.store, &id), "error");
        let row = f.store.get_action_with_email(&id).unwrap().unwrap();
        assert!(row.action.error_message.as_deref().unwrap_or("").contains("allow-outbound"));
        assert!(row.retry_count >= augmentagent_channel_email::RETRY_EXEMPT_RETRY_COUNT as i64);
        assert_eq!(outbox_len(&f.store), 0);
    }

    /// AC-3: send now, reschedule and cancel on a scheduled iMessage card.
    #[tokio::test]
    async fn send_now_reschedule_and_cancel_work_on_a_scheduled_imessage() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();

        let now_id = seed_at(&f.store, PHONE, 1, "sending early");
        assert!(matches!(f.approver.run_schedule(&now_id, in_an_hour()).await, ApprovalActionOutcome::Scheduled { .. }));
        assert!(matches!(f.approver.run_send_now(&now_id).await, ApprovalActionOutcome::Approved));
        assert_eq!(status(&f.store, &now_id), "sending");
        assert_eq!(outbox_len(&f.store), 1);

        let moved = seed_at(&f.store, PHONE, 2, "later");
        assert!(matches!(f.approver.run_schedule(&moved, in_an_hour()).await, ApprovalActionOutcome::Scheduled { .. }));
        let later = in_an_hour() + 3_600_000;
        let out = f.approver.run_reschedule(&moved, later).await;
        assert!(matches!(out, ApprovalActionOutcome::Scheduled { .. }), "{out:?}");
        assert_eq!(scheduled_at(&f.store, &moved), Some(later));

        let dropped = seed_at(&f.store, PHONE, 3, "never mind");
        assert!(matches!(f.approver.run_schedule(&dropped, in_an_hour()).await, ApprovalActionOutcome::Scheduled { .. }));
        f.approver.run_cancel_schedule(&dropped).await;
        assert_eq!(status(&f.store, &dropped), "rejected");
        assert_eq!(outbox_len(&f.store), 1, "only the send-now row was queued");
    }

    /// `imessage compose --send-at`: the proposal rides on the pending row,
    /// and Approve arms the schedule instead of sending now.
    #[tokio::test]
    async fn approving_a_compose_with_a_send_time_arms_the_schedule() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, PHONE, "Good luck today!");
        let at = in_an_hour();
        f.store.set_action_scheduled_at(&id, Some(at)).unwrap();
        let out = f.approver.run_approve(&id).await;
        assert!(matches!(out, ApprovalActionOutcome::Scheduled { .. }), "{out:?}");
        assert_eq!(status(&f.store, &id), "scheduled");
        assert_eq!(outbox_len(&f.store), 0);
    }

    #[tokio::test]
    async fn approve_sms_stays_pending_until_sms_dispatch_is_enabled() {
        let mut f = fixture(true);
        f.store.allow_imessage_outbound(SMS_PHONE).unwrap();
        let id = seed(&f.store, SMS_PHONE, "synthetic SMS");
        let msg = failed_message(f.approver.run_approve(&id).await);
        assert!(msg.contains("AUGMENTAGENT_IMESSAGE_SMS_SEND_ENABLED"), "{msg}");
        assert_eq!(status(&f.store, &id), "pending");
        assert_eq!(outbox_len(&f.store), 0);

        f.approver.imessage.sms_send_enabled = true;
        assert!(matches!(f.approver.run_approve(&id).await, ApprovalActionOutcome::Approved));
        let row = f.store.list_imessage_outbox(1).unwrap().remove(0);
        assert_eq!((row.target.as_str(), row.service.as_str()), (SMS_PHONE, "SMS"));
    }

    #[tokio::test]
    async fn scheduling_sms_checks_dispatch_before_claiming() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(SMS_PHONE).unwrap();
        let id = seed(&f.store, SMS_PHONE, "scheduled SMS");
        let msg = failed_message(f.approver.run_schedule(&id, in_an_hour()).await);
        assert!(msg.contains("AUGMENTAGENT_IMESSAGE_SMS_SEND_ENABLED"), "{msg}");
        assert_eq!(status(&f.store, &id), "pending");
        assert_eq!(outbox_len(&f.store), 0);
    }

    #[tokio::test]
    async fn approve_refuses_when_kill_switch_is_off() {
        let f = fixture(false);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, PHONE, "hi");
        let msg = failed_message(f.approver.run_approve(&id).await);
        assert!(msg.contains("AUGMENTAGENT_IMESSAGE_SEND_ENABLED"), "{msg}");
        assert!(!msg.contains("draftId"));
        assert_eq!(outbox_len(&f.store), 0);
        assert_eq!(status(&f.store, &id), "pending");
    }

    #[tokio::test]
    async fn approve_refuses_conversation_not_on_outbound_allowlist() {
        let f = fixture(true);
        let id = seed(&f.store, PHONE, "hi");
        let msg = failed_message(f.approver.run_approve(&id).await);
        assert!(msg.contains("allow-outbound"), "{msg}");
        assert!(!msg.contains("draftId"));
        assert_eq!(outbox_len(&f.store), 0);
        assert_eq!(status(&f.store, &id), "pending");
    }

    #[tokio::test]
    async fn approve_names_the_target_refusal() {
        let f = fixture(true);
        for (ident, want) in [
            ("chat900", "group chat"),
            (SMS_PHONE, "SMS conversations are not supported"),
            ("+15555550122", "not found in the iMessage bundle"), // pii-ok synthetic
        ] {
            f.store.allow_imessage_outbound(ident).unwrap();
            let id = seed(&f.store, ident, "hi");
            let msg = failed_message(f.approver.run_approve(&id).await);
            assert!(msg.contains(want), "{ident}: {msg}");
            assert!(!msg.contains("draftId"));
            assert_eq!(status(&f.store, &id), "pending");
        }
        assert_eq!(outbox_len(&f.store), 0);
    }

    #[tokio::test]
    async fn group_with_guid_needs_its_own_allowlist_entry_then_queues_by_guid() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, "chat901", "see you all there");
        let msg = failed_message(f.approver.run_approve(&id).await);
        assert!(msg.contains("allow-outbound chat901"), "{msg}");
        assert_eq!(outbox_len(&f.store), 0);
        f.store.allow_imessage_outbound("chat901").unwrap();
        assert!(matches!(
            f.approver.run_approve(&id).await,
            ApprovalActionOutcome::Approved
        ));
        let row = f.store.list_imessage_outbox(1).unwrap().remove(0);
        assert_eq!(row.target, "any;+;chat901");
        assert_eq!(row.target_kind, ImessageTargetKind::ChatGuid);
    }

    #[tokio::test]
    async fn owner_defaults_let_a_group_send_by_guid_unless_denied() {
        let f = fixture(true);
        f.store.set_imessage_contact_defaults(true, true).unwrap();
        f.store.deny_imessage_outbound("chat901").unwrap();
        let id = seed(&f.store, "chat901", "see you all there");
        let msg = failed_message(f.approver.run_approve(&id).await);
        assert!(msg.contains("allow-outbound chat901"), "{msg}");
        assert_eq!(outbox_len(&f.store), 0);
        f.store.allow_imessage_outbound("chat901").unwrap(); // lifts the denial
        f.store.deny_imessage_outbound(PHONE).unwrap();
        assert!(matches!(f.approver.run_approve(&id).await, ApprovalActionOutcome::Approved));
        let row = f.store.list_imessage_outbox(1).unwrap().remove(0);
        assert_eq!((row.target.as_str(), row.target_kind), ("any;+;chat901", ImessageTargetKind::ChatGuid));
    }

    #[tokio::test]
    async fn approve_without_bundle_config_fails_cleanly() {
        let mut f = fixture(true);
        f.approver.imessage.bundle_dir = None;
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, PHONE, "hi");
        let msg = failed_message(f.approver.run_approve(&id).await);
        assert!(msg.contains("AUGMENTAGENT_IMESSAGE_REPO_DIR"), "{msg}");
        assert_eq!(outbox_len(&f.store), 0);
    }

    #[tokio::test]
    async fn concurrent_approves_queue_exactly_one_send() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, PHONE, "hi");
        let (a, b) = tokio::join!(f.approver.run_approve(&id), f.approver.run_approve(&id));
        let approved = [&a, &b]
            .iter()
            .filter(|o| matches!(o, ApprovalActionOutcome::Approved))
            .count();
        let resolved = [&a, &b]
            .iter()
            .filter(|o| matches!(o, ApprovalActionOutcome::AlreadyResolved { .. }))
            .count();
        assert_eq!((approved, resolved), (1, 1), "{a:?} {b:?}");
        assert_eq!(outbox_len(&f.store), 1);
    }

    #[tokio::test]
    async fn skip_rejects_without_queueing() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, PHONE, "hi");
        assert!(matches!(
            f.approver.run_skip(&id).await,
            ApprovalActionOutcome::Skipped
        ));
        assert_eq!(status(&f.store, &id), "rejected");
        assert_eq!(outbox_len(&f.store), 0);
        // A later approve on the skipped card does nothing.
        assert!(matches!(
            f.approver.run_approve(&id).await,
            ApprovalActionOutcome::AlreadyResolved { .. }
        ));
        assert_eq!(outbox_len(&f.store), 0);
    }

    #[tokio::test]
    async fn revise_stores_new_draft_without_queueing() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let id = seed(&f.store, PHONE, "hi");
        match f.approver.run_revise(&id, "warmer").await {
            ApprovalActionOutcome::Revised { draft, email } => {
                assert_eq!(draft, "a better reply");
                assert_eq!(email.platform, PLATFORM);
            }
            other => panic!("expected Revised, got {other:?}"),
        }
        let a = f.store.get_action_with_email(&id).unwrap().unwrap();
        assert_eq!(a.action.status, "pending");
        assert_eq!(a.action.draft_body.as_deref(), Some("a better reply"));
        assert_eq!(f.store.draft_context_receipts(&id).unwrap().len(), 1);
        assert_eq!(outbox_len(&f.store), 0);
    }

    #[derive(Default)]
    struct Notices(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl augmentagent_approval_discord::ApprovalBroker for Notices {
        async fn post_approval(
            &self,
            _: &str,
            _: &Email,
            _: &str,
        ) -> Result<(), augmentagent_approval_discord::ApprovalError> {
            Ok(())
        }
        async fn post_flag_notice(
            &self,
            _: &Email,
            reason: &str,
        ) -> Result<(), augmentagent_approval_discord::ApprovalError> {
            self.0.lock().unwrap().push(reason.to_string());
            Ok(())
        }
    }

    #[tokio::test]
    async fn owner_sender_outage_posts_rate_limited_notice() {
        let f = fixture(true);
        f.store.configure_owner_alert_texts(Some(PHONE), true).unwrap();
        let broker = Notices::default();
        assert_eq!(notify_outbox_failures(&f.store, &broker).await.unwrap(), 1);
        assert_eq!(notify_outbox_failures(&f.store, &broker).await.unwrap(), 0);
        let posted = broker.0.lock().unwrap();
        assert!(posted[0].contains("Tailscale"));
        assert!(posted[0].contains("Discord alert reminders remain active"));
    }

    #[tokio::test]
    async fn failed_owner_text_has_notice_without_fabricated_email_action() {
        use augmentagent_store::owner_alerts::{NewOwnerAlert, Urgency};
        let f = fixture(true);
        let now = chrono::Utc::now().timestamp_millis();
        f.store.configure_owner_alert_texts(Some(PHONE), true).unwrap();
        f.store.record_owner_text_heartbeat(now, None).unwrap();
        f.store.insert_owner_alert(&NewOwnerAlert {
            id: "notice-test", source_url: "https://example.test/alert", sender: "Test Sender",
            action: "Prepare brief", reason: "Meeting soon", urgency: Urgency::Critical,
            due_at_ms: None, timezone: "UTC", meeting_id: None,
            expires_at_ms: now+60_000, text_after_ms: now,
        },now).unwrap();
        f.store.enqueue_owner_alert_texts(now).unwrap();
        let item = f.store.claim_owner_alert_text(now).unwrap().unwrap();
        complete(&f.store,item.id,&ImessageSendOutcome::Unknown { reason: "ambiguous outcome".into() }).unwrap();
        let broker = Notices::default();
        assert_eq!(notify_outbox_failures(&f.store,&broker).await.unwrap(),1);
        assert_eq!(notify_outbox_failures(&f.store,&broker).await.unwrap(),0);
        let posted = broker.0.lock().unwrap();
        assert!(posted[0].contains("notice-test: unknown"));
        assert!(posted[0].contains("Discord reminders remain active"));
        assert_eq!(f.store.owner_alert("notice-test").unwrap().unwrap().state,
            augmentagent_store::owner_alerts::AlertState::Open);
    }

    #[tokio::test]
    async fn failed_and_unknown_sends_are_announced_once() {
        let f = fixture(true);
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let a = seed_at(&f.store, PHONE, 1, "one");
        let b_email = seed_at(&f.store, PHONE, 2, "two");
        f.approver.run_approve(&a).await;
        f.approver.run_approve(&b_email).await;
        let first = f.store.claim_imessage_outbox().unwrap().unwrap();
        complete(&f.store, first.id, &ImessageSendOutcome::Failed {
            error_code: Some(22), reason: "x".into() }).unwrap();
        f.store.claim_imessage_outbox().unwrap().unwrap();
        f.store
            .with_conn(|c| c.execute("UPDATE imessage_outbox SET claimed_at_ms = 1 WHERE status = 'claimed'", []))
            .unwrap();
        reconcile_outbox(&f.store).unwrap();

        let broker = Notices::default();
        assert_eq!(notify_outbox_failures(&f.store, &broker).await.unwrap(), 2);
        let posted = broker.0.lock().unwrap().clone();
        assert!(posted.iter().any(|m| m.contains("imessage error 22")), "{posted:?}");
        assert!(posted.iter().any(|m| m.contains("may or may not")), "{posted:?}");
        assert_eq!(notify_outbox_failures(&f.store, &broker).await.unwrap(), 0);
    }
}

#[cfg(test)]
mod owner_surface_failure_tests {
    use super::*;
    use augmentagent_store::Email;
    #[tokio::test]
    async fn an_owner_surface_failure_notifies_once_without_a_contact_action() {
        let store=Store::open(":memory:").unwrap();
        let b=store.bind_imessage_owner("owner-chat","owner@example.invalid",false,0).unwrap();
        store.enqueue_imessage_owner_output(b.revision,"synthetic-notice","test",None,1).unwrap();
        let item=store.claim_imessage_outbox().unwrap().unwrap();
        store.complete_imessage_outbox(item.id,&ImessageSendOutcome::Unknown{reason:"synthetic uncertainty".into()}).unwrap();
        struct Sink(std::sync::atomic::AtomicUsize);
        #[async_trait::async_trait]
        impl augmentagent_approval_discord::ApprovalBroker for Sink {
            async fn post_approval(&self,_:&str,_:&Email,_:&str)->Result<(),augmentagent_approval_discord::ApprovalError>{unreachable!()}
            async fn post_flag_notice(&self,_:&Email,body:&str)->Result<(),augmentagent_approval_discord::ApprovalError>{
                assert!(body.contains("uncertain")||body.contains("Uncertain"));self.0.fetch_add(1,std::sync::atomic::Ordering::SeqCst);Ok(())
            }
        }
        let sink=Sink(Default::default());
        assert_eq!(notify_outbox_failures(&store,&sink).await.unwrap(),1);
        assert_eq!(notify_outbox_failures(&store,&sink).await.unwrap(),0);
        assert_eq!(sink.0.load(std::sync::atomic::Ordering::SeqCst),1);
    }
}
