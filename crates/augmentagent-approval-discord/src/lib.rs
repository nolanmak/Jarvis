//! Discord broker for AugmentAgent: reply-approval cards (sqlite-backed,
//! never expire) + wiki query message listener.
//!
//! Design note — persistent approvals: approval state lives in sqlite, NOT in
//! an in-process map. When the user clicks Approve / Revise / Skip, the event
//! handler looks up the action in the database and delegates to an injected
//! `ApprovalActionHandler` for the actual work (send, revise, delete draft).
//! This means cards never "expire" — they stay live as long as the action is
//! still `pending`, across daemon restarts, unlimited timeouts.

pub mod attachments;
pub mod autonomy;
pub mod imessage_owner;
pub mod imessage_owner_control;
pub mod compute_inputs;
pub mod conversation;
pub mod conversation_card;
pub mod interaction;
pub mod owner_text;
#[cfg(test)]
mod yolo_isolation_tests;
pub mod voice_bridge;
pub mod voice_tool;
mod broker;
mod crm_cmd;
mod custom_id;
mod event_handler;
mod journal_cmd;
mod layout;
mod loops;
mod nudge;
pub mod owner_alerts;
// #1292 — the shared owner-command registry (Discord triggers, Slack mapping).
pub mod owner_commands;
// #2914 — archive owner Discord images to S3; delete a turn's image temp files.
pub mod owner_images;
pub mod phone;
pub mod autoship;
pub mod nonce;
pub mod phone_delivery;
mod process_loops;
// #994 — register (casing) audit for outbound drafts. Public: the delivery
// layer checks receipts here and `gmail compose` gates its body on them.
pub mod register;
pub mod relay;
mod status_bus;
mod surface;
mod presets;
// #1289 — outcome copy and cross-surface card sync shared with Slack.
pub mod outcome;
pub mod sync;
// #501 — deterministic send-time parsing. Public module: the event handler's
// select/modal arms resolve here, and `augmentagent-channel-core` re-exports
// it for the query-mode `--send-at` flag (#502) — channel-core depends on
// this crate, so the shared implementation must live on this side.
pub mod timeparse;

pub use broker::{DiscordApprovalBroker, DiscordConfig};
pub use conversation_card::{dashboard_public_base, ConversationReader, ConversationSnapshot};
// #501 — `append_envelope_markers` is shared with the CLI's Back-to-queue
// repost so it renders the same To/cc/bcc decoration as the Revise repost.
pub use event_handler::{append_envelope_markers, chunk_for_discord, edit_card_for_action, note_compose_card};
pub use event_handler::{fetch_owner_history, interrupted_turn_target, INTERRUPTED_TURN_NOTICE};
pub use crm_cmd::{web_crm_reply, CRM_NO_WIKI, CRM_TEXT_USAGE};
pub use journal_cmd::{parse_journal_command, JournalCmd, JOURNAL_NOT_CONFIGURED, JOURNAL_USAGE};
// #35 Phase 5: the email channel appends the needs-input marker to the
// persisted draft via this; the card decodes it on render. `NeedsInput` is
// re-exported for the channel/test surface.
pub use layout::{
    append_needs_input_marker, approval_edit_message, approval_message, split_needs_input,
    NeedsInput,
};
// #785: the drafter emits the assumed-facts marker; the channel splits it off
// the Gmail body and the card renders it as the "⚠ Assumes" field.
pub use layout::{append_assumes_marker, split_assumes, strip_assumes_for_send, unwrap_code_fence, unwrap_fenced_draft};
// #2014: the DM compose paths attach the register warning via
// `register::attach_dm_register_warning`; the card renders it as "⚠️ Register".
pub use layout::{append_register_warning, split_register};
// #501 — scheduled-notice layout, for brokers/tests outside this crate.
pub use layout::{scheduled_notice_message, schedule_modal, SCHEDULE_CUSTOM_VALUE};
pub use layout::reminder_buttons;
pub use layout::auto_rsvp_notice_message;
pub use loops::{
    handle_loop_command_with_model, handle_loop_command, match_loop_prefix, max_active_per_user, min_interval_secs,
    next_cron_firing_ms, normalize_and_validate_cron, parse_interval, pause_after_failures,
    validate_tz, LoopCommandParser, LoopPoster, LoopRunner, LoopScheduler, ParsedLoop,
};
// #2817 — loops and reminders in Jarvis Dashboard threads.
pub use loops::{
    handle_loop_command_on, handle_web_text, is_web_loop_text, parse_one_shot_reminder, parse_web_loop_ref,
    resolve_web_reminder, web_loop_ref, WebAwareLoopPoster, WebReminderOutcome, WEB_LOOP_CHANNEL,
};
// #1292 — Slack's loop command reuses the deterministic grammar and checks.
pub use loops::{parse_create_args, validate_parsed};
// #2246 — loop findings emailed to allowlisted owner addresses.
pub use loops::{
    own_send_addresses, parse_self_send_allowlist, self_send_allowed, self_send_allowlist, validate_prompt_file,
    LoopMailer, SELF_SEND_ENV,
};
pub use nudge::NudgeScheduler;
pub use status_bus::{StatusBus, StatusChanged};
pub use surface::{ApprovalSurface, ComposedSurface};
pub use presets::{redraft, refine as quick_refine, Preset, Refine, MAX_REDRAFT_ITERATIONS, PRESETS};
// #1289 — what the Slack approval surface reuses unchanged from the Discord
// card: the needs-input feedback shape and the Revise-result header.
pub use layout::{fill_feedback, revise_result_prefix};
pub use sync::{
    deciding, deciding_surface, ApprovalCardSurface, CardSurfaces, MultiSurfaceBroker,
    SyncingActionHandler,
};

use async_trait::async_trait;
use augmentagent_store::Email;
use thiserror::Error;

/// Outcome of an approval-action handler call. Drives the Discord ack shown
/// to the user.
///
/// `Revised` carries a full Email for card re-posting; other variants are
/// small. Boxing would ripple through every construction + pattern match,
/// and this enum is constructed once per user click — variant-size
/// imbalance isn't worth the churn.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum ApprovalActionOutcome {
    /// No such action in the db.
    NotFound,
    /// Action already in a terminal state (sent / rejected / permanent_error /
    /// superseded). `detail` carries the raw `actions.errorMessage` the store
    /// persisted for this terminal row (e.g. the specific supersede reason), or
    /// `None` when the row is gone or has no message. The render layer
    /// (`event_handler::resolved_message`) turns `(status, detail)` into
    /// owner-actionable copy with a recovery pointer (#1199).
    AlreadyResolved {
        status: String,
        detail: Option<String>,
    },
    /// Approve succeeded — email sent, action marked Sent.
    Approved,
    /// Calendar creation confirmed by the provider; carry a verifiable receipt.
    CalendarCreated {
        /// Selected account; calendar creation currently targets its primary calendar.
        organizer_account: String,
        event_id: String,
        html_link: Option<String>,
        /// #2514 — the Meet join URL (`--meet true`), for follow-up messages.
        join_url: Option<String>,
        /// A repeated Approve recovered the saved receipt; no new write/nudge.
        already_existed: bool,
    },
    /// #1224 — an RSVP was written to the provider (a `calendar rsvp` card
    /// approved, or Decline clicked on an auto-accept notice).
    CalendarResponded {
        account: String,
        response: String,
        summary: String,
    },
    /// #2039 — a `calendar reschedule` card was approved: the event is at
    /// its new time (`already_there` when it already was; nothing written).
    CalendarRescheduled {
        account: String,
        summary: String,
        /// Human local time of the new slot, e.g. "Tue Nov 18 15:00–15:30 EST".
        when: String,
        notified: bool,
        already_there: bool,
    },
    /// A signed PDF was published, or its immutable receipt recovered.
    DocumentSigned { receipt: String, already_existed: bool, output: Option<(std::path::PathBuf, String)> },
    /// #1765 — approved on a platform with no sender (WhatsApp archive cards):
    /// nothing was sent. `text` is what the owner pastes; `link` opens the
    /// chat when one is addressable. The archive later confirms the send.
    ManualSendReady { text: String, link: Option<String> },
    /// Skip succeeded — draft deleted, action marked Rejected.
    Skipped,
    /// Revise succeeded — a new draft was created and should be re-posted as
    /// a fresh approval card with the same `action_id`.
    Revised { email: Email, draft: String },
    /// Schedule armed (#501) — `pending → scheduled` at `at_ms`. `local` is
    /// the pre-formatted owner-local fire time for the ephemeral ack; the
    /// card is retired and a scheduled notice takes its place.
    Scheduled { at_ms: i64, local: String },
    /// Back to queue succeeded (#501) — schedule disarmed
    /// (`scheduled → pending`, `scheduledAtMs` NULLed), approval card
    /// reposted.
    Unscheduled,
    /// Cancel succeeded (#501) — scheduled send cancelled
    /// (`scheduled → rejected`), Gmail draft deleted like Skip.
    CancelledSchedule,
    /// Recompose succeeded (#1203) — the owner restored a superseded draft:
    /// `superseded → pending`, a fresh approval card reposted, and the row
    /// marked so the reconcile sweep won't re-retire it. Distinct from
    /// `Unscheduled` (that path also deletes a scheduled notice; this one has
    /// none).
    Recomposed,
    /// The handler attempted the action but hit an error (transient or
    /// permanent). Show the message to the user; the action stays pending so
    /// they can retry.
    Failed { message: String },
}

#[derive(Debug, Error)]
pub enum ApprovalError {
    #[error("discord: {0}")]
    Discord(String),
    #[error("serenity: {0}")]
    Serenity(#[from] serenity::Error),
    #[error("not ready")]
    NotReady,
    /// #1833 — the broker has no surface for this kind of post.
    #[error("unsupported: {0}")]
    Unsupported(String),
}

/// Post a fresh approval card to Discord. Non-blocking: returns once the
/// Discord API round-trip finishes, not when the user clicks a button.
#[async_trait]
pub trait ApprovalBroker: Send + Sync {
    /// Dynamic surfaces must not count a disabled transport as successful delivery.
    fn is_available(&self)->bool {true}
    /// A mirror may use Discord's native output IDs for generic notifications.
    fn can_post_notices(&self)->bool {true}
    async fn post_imessage_owner_health(&self,id:i64,status:&str)->Result<(),ApprovalError> {
        self.post_digest("iMessage delivery needs attention",&imessage_owner::health_description(id,status)).await
    }
    async fn post_owner_alert(&self, _notice: &augmentagent_store::alert_schedule::AlertNotice)
        -> Result<String,ApprovalError> {
        Err(ApprovalError::Discord("owner alerts are not supported by this broker".into()))
    }
    /// #2873 — redraw the owner alert card at `message_url` (returned by
    /// [`Self::post_owner_alert`]) after a decision taken on another surface.
    /// The default has no card to redraw.
    async fn refresh_owner_alert(&self, _message_url: &str, _alert: &augmentagent_store::owner_alerts::OwnerAlert)
        -> Result<(),ApprovalError> {
        Ok(())
    }
    async fn post_approval(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
    ) -> Result<(), ApprovalError>;

    /// Warn on a still-pending compose when the owner texts manually.
    async fn note_compose_activity(&self, action_id: &str, email: &Email) -> Result<(), ApprovalError> {
        self.post_flag_notice(email, &format!("You texted this person since composing. Approve still sends the composed text (ref {}).", &action_id[..8.min(action_id.len())])).await
    }

    /// Post a simple "heads up" notice for a triage-flagged email. No buttons,
    /// no draft — the user is expected to open Gmail themselves if they want
    /// to reply. This is the reach-out channel for emails that matter but
    /// don't warrant auto-drafting.
    async fn post_flag_notice(
        &self,
        email: &Email,
        reason: &str,
    ) -> Result<(), ApprovalError>;

    /// Post a daily digest summary to the approvals channel. `title` describes
    /// the source (e.g. "#general in Code & Coffee"), `body` is the
    /// Claude-generated summary. Default implementation forwards to
    /// `post_flag_notice` so brokers not yet updated still surface something;
    /// concrete brokers should override with a dedicated digest embed.
    async fn post_digest(
        &self,
        title: &str,
        body: &str,
    ) -> Result<(), ApprovalError> {
        // Fallback: synthesize a minimal Email + reason. Channels relying on
        // this must render it readably.
        let email = Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: format!("digest:{title}"),
            thread_id: None,
            from: title.to_string(),
            subject: format!("[digest] {title}"),
            body: body.to_string(),
            date: String::new(),
            account_entity_id: None,
            platform: "discord".into(),
            kind: "digest_item".into(),
        };
        self.post_flag_notice(&email, body).await
    }

    /// #501 — post the compact scheduled-send notice (Send Now / Back to
    /// queue / Cancel) for a freshly armed schedule. `to_display` is the
    /// resolved send target (the #473 envelope To when recorded, else the
    /// card's From). Returns the Discord `(channel_id, message_id)` pair so
    /// the caller can persist the notice pointers on the action row (the
    /// engine deletes the notice at fire/cancel time). Default `Ok(None)`:
    /// brokers without a notice surface (Noop, tests) arm schedules fine —
    /// there's just no message to clean up later.
    async fn post_scheduled_notice(
        &self,
        action_id: &str,
        email: &Email,
        sends_at_local: &str,
        sends_at_ms: i64,
        to_display: &str,
    ) -> Result<Option<(u64, u64)>, ApprovalError> {
        let _ = (action_id, email, sends_at_local, sends_at_ms, to_display);
        Ok(None)
    }

    /// #501 — post an approval card and return its Discord
    /// `(channel_id, message_id)` pair, honoring the persisted redraft count
    /// (so a refined-to-cap card is reposted WITHOUT the quick-refine row —
    /// `post_approval` hardcodes count 0). Back-to-queue posts the card
    /// BEFORE its CAS and needs the ids to take the card back down when the
    /// CAS loses (#501 review). Default: delegates to
    /// [`Self::post_approval`] and returns `Ok(None)` — no ids, nothing to
    /// roll back, fine for brokers with no real message surface.
    async fn post_approval_card(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
        redraft_count: u32,
    ) -> Result<Option<(u64, u64)>, ApprovalError> {
        let _ = redraft_count;
        self.post_approval(action_id, email, draft).await?;
        Ok(None)
    }

    /// #501 — delete a message this broker previously posted (the scheduled
    /// notice, at fire/cancel/send-now time). Best-effort by convention at
    /// every call site; the default no-op keeps notice-less brokers compiling.
    async fn delete_message(
        &self,
        channel_id: u64,
        message_id: u64,
    ) -> Result<(), ApprovalError> {
        let _ = (channel_id, message_id);
        Ok(())
    }

    /// #1833 D6 — the card for an active trusted contact whose message the
    /// autonomy gate held back, with `note` (the reason) shown on it. The
    /// default ignores the note and posts the plain card; every sender who
    /// is not an active trusted contact gets plain [`Self::post_approval`]
    /// from the gate, never this (NG6).
    async fn post_approval_noted(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
        note: &str,
    ) -> Result<(), ApprovalError> {
        let _ = note;
        self.post_approval(action_id, email, draft).await
    }

    /// #1833 D10 — whether [`Self::post_autonomy_notice`] can reach the
    /// owner. The gate refuses to act while this is false, so a deployment
    /// without a notice surface never runs autonomously.
    fn can_post_autonomy_notice(&self) -> bool {
        false
    }

    /// #1833 D10 — the notice after a plan ran without a click (Undo /
    /// Pause this person / Pause all). Returns the posted message id. The
    /// default cannot deliver it.
    async fn post_autonomy_notice(
        &self,
        notice: &autonomy::AutonomyNotice,
    ) -> Result<String, ApprovalError> {
        let _ = notice;
        Err(ApprovalError::Unsupported("autonomy notices".into()))
    }

    /// #1833 D3 — "Trusted contacts changed": config alerts plus a Confirm
    /// per newly pending contact. The default posts the text as a digest
    /// (no buttons; `augmentagent trust confirm <slug>` still works).
    async fn post_trust_notice(
        &self,
        notice: &autonomy::TrustNotice,
    ) -> Result<(), ApprovalError> {
        self.post_digest("Trusted contacts changed", &notice.text()).await
    }
}

/// No-op broker for dry-run mode; returns immediately.
pub struct NoopBroker;

#[async_trait]
impl ApprovalBroker for NoopBroker {
    async fn post_approval(
        &self,
        _: &str,
        _: &Email,
        _: &str,
    ) -> Result<(), ApprovalError> {
        Ok(())
    }

    async fn post_flag_notice(
        &self,
        _: &Email,
        _: &str,
    ) -> Result<(), ApprovalError> {
        Ok(())
    }
}

/// Bridge into the ShadowNote journaling flow (#428):
/// this crate owns the `!journal` grammar + dispatch, the
/// cli implements the encrypt/AppSync/wiki-ingest plumbing, no circular
/// dep and no AWS dependencies here.
///
/// Both methods return the user-facing reply line. The `Err` string is
/// ALSO user-facing and must carry enough of the entry text that a failed
/// save never silently loses what the user wrote.
#[async_trait]
pub trait JournalOps: Send + Sync {
    /// `!journal <text>` — save the raw message text as an entry (the
    /// impl wraps it into the app's paragraph HTML).
    async fn save_text(&self, title: Option<String>, text: &str) -> Result<String, String>;

    /// `!journal done [title]` — compose an entry from the conversation
    /// excerpt and save it. `title_override` wins over the composed title.
    async fn compose_and_save(
        &self,
        history: &str,
        title_override: Option<String>,
    ) -> Result<String, String>;
}

/// Executes the user's button click against the product side (gmail send /
/// delete / reasoner redraft) and returns the outcome. The CLI wires the
/// concrete impl with Store + GmailApi + Reasoner.
///
/// All methods take an `action_id` and re-hydrate the email/draft from the
/// sqlite row; we never trust in-process state to survive. This is what makes
/// old Discord cards still work after a daemon restart.
#[async_trait]
pub trait ApprovalActionHandler: Send + Sync {
    async fn approve(&self, action_id: &str) -> ApprovalActionOutcome;
    async fn revise(&self, action_id: &str, feedback: &str) -> ApprovalActionOutcome;
    async fn skip(&self, action_id: &str) -> ApprovalActionOutcome;
    /// True if the action exists and is in a terminal state (anything other
    /// than `Pending` / `DryRun`). Backs the startup scrollback sweep that
    /// deletes stale approval cards from previous runs.
    async fn is_resolved(&self, action_id: &str) -> bool;

    /// #501 — arm a scheduled send: `pending → scheduled` at `at_ms`
    /// (epoch-ms, already resolved from the select token or modal text). The
    /// impl owns the central time guard and the CAS. Default: unsupported,
    /// so handlers without a schedule surface keep compiling.
    async fn schedule(&self, action_id: &str, at_ms: i64) -> ApprovalActionOutcome {
        let _ = (action_id, at_ms);
        ApprovalActionOutcome::Failed {
            message: "scheduling is not supported by this handler".into(),
        }
    }

    /// #501 — "Send Now" on the scheduled notice: direct
    /// `scheduled → sending` CAS into the Approve send tail. NEVER routes
    /// through `pending` (that would re-enter the nudge queue and, after
    /// #502, re-arm the proposal).
    async fn send_now(&self, action_id: &str) -> ApprovalActionOutcome {
        let _ = action_id;
        ApprovalActionOutcome::Failed {
            message: "scheduling is not supported by this handler".into(),
        }
    }

    /// #501 — "Cancel" on the scheduled notice: `scheduled → rejected` with
    /// the Gmail draft deleted (Skip convention).
    async fn cancel_schedule(&self, action_id: &str) -> ApprovalActionOutcome {
        let _ = action_id;
        ApprovalActionOutcome::Failed {
            message: "scheduling is not supported by this handler".into(),
        }
    }

    /// #501 — "Back to queue" on the scheduled notice: `scheduled → pending`
    /// (schedule disarmed) with the approval card reposted.
    async fn back_to_queue(&self, action_id: &str) -> ApprovalActionOutcome {
        let _ = action_id;
        ApprovalActionOutcome::Failed {
            message: "scheduling is not supported by this handler".into(),
        }
    }

    /// #1291 — "Reschedule": move an armed schedule to `at_ms`
    /// (`scheduled → scheduled`, CAS-gated on the row still being armed).
    /// The impl owns the central time guard and replaces the scheduled
    /// notices. Default: unsupported.
    async fn reschedule(&self, action_id: &str, at_ms: i64) -> ApprovalActionOutcome {
        let _ = (action_id, at_ms);
        ApprovalActionOutcome::Failed {
            message: "rescheduling is not supported by this handler".into(),
        }
    }

    /// #1203 — "Recompose" on the recovery ephemeral: restore a superseded
    /// draft (`superseded → pending`, card reposted, row exempted from the
    /// reconcile sweep). Default `Failed`: handlers without a store/broker
    /// (tests, Noop) don't support recovery.
    async fn recompose(&self, action_id: &str) -> ApprovalActionOutcome {
        let _ = action_id;
        ApprovalActionOutcome::Failed {
            message: "recompose is not supported by this handler".into(),
        }
    }

    /// #1224 — "Decline" on a calendar auto-accept notice: replace the
    /// automatic answer with a decline. Default: unsupported.
    async fn calendar_decline(&self, action_id: &str) -> ApprovalActionOutcome {
        let _ = action_id;
        ApprovalActionOutcome::Failed {
            message: "calendar RSVP is not supported by this handler".into(),
        }
    }

    /// #501 — true while the action still holds a live schedule (`scheduled`
    /// or the in-flight `sending` claim). Backs the verb-aware startup
    /// sweep: a scheduled NOTICE is deleted only when this is false, while
    /// actionable cards keep using [`Self::is_resolved`] — a blanket
    /// exemption either way would immortalize one message kind or delete the
    /// other at every restart. Default `false` (no schedule surface ⇒ any
    /// leftover notice is stale).
    async fn is_schedule_live(&self, action_id: &str) -> bool {
        let _ = action_id;
        false
    }
}

/// Plugged into the broker to answer wiki queries that arrive as Discord messages.
///
/// Implementations receive an audit context per request so the underlying
/// reasoner can populate `ReasonerOpts.session_id` + `ReasonerOpts.audit_notifier`
/// without this crate having to depend on `augmentagent-channel-core` at
/// the type level (channel-core already depends on us — see
/// `engagement.rs::ApprovalBroker` — so a back-reference would cycle the
/// workspace). The `WikiQuerier` impl in the CLI crate is the natural
/// bridge: it sees both serenity (for `http` / `channel_id`) and
/// channel-core (for `AuditNotifier`), and assembles the real notifier
/// there (#132 / #201).
#[async_trait]
pub trait QueryHandler: Send + Sync {
    fn turn_cancellation(&self,_session_id:&str)->Option<tokio_util::sync::CancellationToken> {None}
    /// A deterministic command from an already authenticated owner surface.
    async fn owner_command(&self,ctx:&AuditCtx,text:&str)->Option<String> {
        if let Some(channel)=ctx.channel_id {self.model_command_in_guild(ctx.guild_id,channel.get(),text).await} else {None}
    }
    fn autoship_bound(&self, _context: &autoship::Context) -> anyhow::Result<bool> { Ok(false) }
    /// Called only after the gateway verifies the configured owner's private DM.
    /// A durable acknowledgement must be claimed before returning its nonce.
    async fn autoship_command(&self, _context: &autoship::Context, _text: &str) -> anyhow::Result<Option<autoship::Reply>> {
        Ok(Some(autoship::Reply { content: "Autoship is unavailable in this connection.".into(), nonce: None }))
    }
    fn autoship_acknowledged(&self, _context: &autoship::Context, _message: u64) -> anyhow::Result<()> { Ok(()) }
    fn autoship_pending(&self, _bot: u64, _owner: u64) -> anyhow::Result<Vec<autoship::Context>> { Ok(Vec::new()) }
    fn autoship_claim_ack(&self, _context: &autoship::Context) -> anyhow::Result<Option<autoship::Reply>> { Ok(None) }
    fn autoship_ack_uncertain(&self,_bot:u64,_owner:u64)->anyhow::Result<Vec<autoship::UncertainAcknowledgement>> {Ok(Vec::new())}
    fn autoship_progress_uncertain(&self,_bot:u64,_owner:u64)->anyhow::Result<Vec<autoship::UncertainProgress>> {Ok(Vec::new())}
    fn autoship_progress_pending(&self,_bot:u64,_owner:u64)->anyhow::Result<Vec<autoship::ProgressDelivery>> {Ok(Vec::new())}
    fn autoship_progress_claim(&self,_delivery:&autoship::ProgressDelivery)->anyhow::Result<Option<autoship::Reply>> {Ok(None)}
    fn autoship_progress_confirm(&self,_delivery:&autoship::ProgressDelivery,_message:u64)->anyhow::Result<()> {Ok(())}
    /// Park a definitely rejected progress send for a persisted retry.
    fn autoship_progress_defer(&self,_delivery:&autoship::ProgressDelivery,_retry_after_ms:Option<i64>)->anyhow::Result<()> {Ok(())}
    /// Status message a claimed progress send must edit, if any.
    fn autoship_progress_edit_target(&self,_delivery:&autoship::ProgressDelivery)->anyhow::Result<Option<u64>> {Ok(None)}
    /// The status message no longer exists remotely.
    fn autoship_progress_status_lost(&self,_delivery:&autoship::ProgressDelivery)->anyhow::Result<()> {Ok(())}
    async fn answer(&self, ctx: &AuditCtx, question: &str) -> anyhow::Result<String>;

    /// #2812 — whether the native provider named `provider` ("claude",
    /// "codex") can serve an owner turn right now (not on a cooldown).
    /// A surface falls back down the chain when it cannot.
    fn native_provider_ready(&self, _provider: &str) -> bool { true }

    /// Attach the private voice-tool endpoint after the Discord gateway has
    /// connected. Non-voice query handlers keep the default no-op behavior.
    fn attach_voice_tools(&self, _service: std::sync::Arc<voice_tool::VoiceToolService>) {}

    /// Consume an explicit final-output marker from the agent's speech tool.
    /// Only the native query handler that issued the grant can return true.
    fn take_final_spoken(&self, _turn_id: &str) -> bool { false }

    /// The current turn and optional migration history are separate so a
    /// native session can include history only when it is first created.
    async fn answer_turn(
        &self,
        ctx: &AuditCtx,
        history: &str,
        current: &str,
    ) -> anyhow::Result<String> {
        let prompt = if history.is_empty() {
            current.to_string()
        } else {
            format!("{history}\n\nuser's current message:\n{current}")
        };
        self.answer(ctx, &prompt).await
    }

    /// Return a phone origin only after checking the stored owner/control-chat
    /// authority. Disabled or unlinked transports keep ordinary text behavior.
    fn phone_origin(&self, _context: &phone::PhoneCommandContext) -> Option<augmentagent_store::phone::PhoneOrigin> { None }

    /// Deterministic phone command after Discord owner admission. Implementations
    /// must validate stored owner links before executing a phone operation.
    async fn phone_command(&self, _context: &phone::PhoneCommandContext, _text: &str) -> Option<String> { None }

    /// Owner-only deterministic control command, intercepted before history,
    /// attachments or model inference. `None` means an ordinary message.
    async fn model_command(&self, _channel_id: u64, _text: &str) -> Option<String> { None }

    async fn model_command_in_guild(
        &self,
        _guild_id: Option<u64>,
        channel_id: u64,
        text: &str,
    ) -> Option<String> {
        self.model_command(channel_id, text).await
    }

    /// #2208 — owner text commands other than `/model` (`/search`). Called
    /// after the owner allowlist check and before attachment download or
    /// history collection. `Some` for every message whose first token is a
    /// command this handler owns, valid or not; `None` for anything else.
    async fn owner_text_command(
        &self,
        _cx: owner_text::OwnerCommandCtx,
        _text: &str,
    ) -> Option<owner_text::OwnerCommandOutcome> {
        None
    }

    /// #2874 — whether `text` typed in a Jarvis Dashboard thread is one of
    /// this handler's owner commands. Must be pure: the runner asks this
    /// before it claims the turn, and runs the command only once the claim
    /// proves the turn was not cancelled while queued.
    fn is_web_owner_command(&self, _text: &str) -> bool {
        false
    }

    /// #2874 — run an owner command typed in Jarvis Dashboard thread
    /// `thread_id` as turn `turn_id`, with no model call. Called only for
    /// text [`Self::is_web_owner_command`] accepted, and only after the
    /// turn was claimed, because a command may change state. `Some` is the
    /// reply, stored as the turn's answer.
    async fn web_owner_command(&self, _thread_id: &str, _turn_id: &str, _text: &str) -> Option<String> {
        None
    }

    /// #2219 — the first line of every message posted for a yolo turn.
    fn yolo_tag(&self) -> String {
        "[yolo]".into()
    }

    /// Model selected for a new scheduled loop in this conversation.
    async fn selected_model(&self, _channel_id: u64) -> Result<Option<String>, String> { Ok(None) }
}

/// Per-request audit context handed to [`QueryHandler::answer`].
///
/// Holds the logical session id (typically `format!("{channel}:{msg}")`)
/// plus the raw serenity bits a Discord-side `AuditNotifier`
/// implementation needs to post side-channel messages back to the
/// originating channel. The CLI crate's `WikiQuerier` constructs the
/// real notifier from these bits, since this crate cannot depend on
/// `augmentagent-channel-core`'s `AuditNotifier` trait without a
/// workspace cycle.
#[derive(Clone)]
pub struct AuditCtx {
    pub session_id: String,
    pub guild_id: Option<u64>,
    pub http: Option<std::sync::Arc<serenity::http::Http>>,
    pub channel_id: Option<serenity::model::id::ChannelId>,
    /// True only when Discord has an explicit owner allowlist and this author matched it.
    pub owner_authorized: bool,
}

impl AuditCtx {
    /// Build an empty context — useful for tests / non-Discord callers
    /// that still need to satisfy the [`QueryHandler::answer`] signature.
    pub fn empty() -> Self {
        Self {
            session_id: String::from("-"),
            guild_id: None,
            http: None,
            channel_id: None,
            owner_authorized: false,
        }
    }
}

pub use process_loops::handle as handle_process_command;
