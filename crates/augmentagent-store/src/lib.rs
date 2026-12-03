//! Product-state store backed by the shared `data.db` sqlite file.
//!
//! Schema is owned by the Node tree (`src/db.ts`); this crate never runs migrations.
//! Opens the database in WAL journal mode so the Express dashboard can read
//! concurrently.

// #1833 — trusted-contact autonomy state.
pub mod autonomy;
// #1289 — durable approval-card pointers per surface.
pub mod email_guards;
pub mod conversation_context;
pub mod draft_context_receipts;
pub mod approval_cards;
pub mod approval_history;
pub mod triage_outcomes;
pub mod document_signatures;
pub mod alert_schedule;
pub mod daemon_report;
pub mod delivery;
pub mod imessage;
pub mod imessage_owner;
pub mod whatsapp_outbox;
pub mod models;
pub mod linkedin_archive;
pub mod notes;
pub mod owner;
// #2284 — cross-channel "has the owner replied?" signal.
pub mod owner_reply;
pub mod phone;
mod local_chat;
pub mod owner_alerts;
pub mod owner_alert_gate;
pub mod owner_alert_digest;
pub mod recipients;
pub mod redact;
pub mod team_coverage;
pub mod yolo_threads;
// #1290 — Slack contact send targets and the per-action send ledger.
pub mod slack_contact;
// #1296 — live/poll reconciliation ledger for subscribed Slack messages.
pub mod slack_ingest;
mod store;
pub mod surface;
// #1292 — reset, cancel-all and loop pause/resume behind owner commands.
pub mod surface_commands;
pub mod surface_health;
// #1297 — per-conversation reply mode (text or spoken) behind `voice on|off`.
pub mod surface_reply_modes;
// Jarvis Dashboard chat threads, turns and messages (web-dashboard-v2 §5.1).
pub mod web_chat;

pub use imessage::{
    ImessageOutboxItem, ImessageOutboxStatus, ImessageSendOutcome, ImessageTargetKind,
    NewImessageOutboxItem,
};
pub use surface::{
    SurfaceAccountRef, SurfaceCapabilities, SurfaceCapability, SurfaceConversationRef,
    SurfaceMessageRef, SurfaceOwnerRef, SurfacePlatform, SurfaceRefError, SurfaceReplyTarget,
    SurfaceTurnRef,
};

pub use models::{
    Account, ActionRecord, ActionStatus, AgentPrRun, AgentRepo, ChannelSubscription,
    ConnectionRequestRow, ConversationKind, DriveAccount, Email, EmailRetryFailure, FriendWatch, GmailRateRefusal, LearnedPattern,
    LinkedInConnectionSync,
    OwnPost, PhoneIdentity, RateAuditRow, RateEvent, RateHalt, RateWarmup, ScheduledPost,
    ScheduledPostStatus, SlackWorkspace, SocialapiAccount, SocialapiWebhookEvent, SubscriptionMode,
    TelegramBot, ToneExample, ToneProfile, TriageResult, UserLoop, WhatsappDevice,
};
pub use store::{
    ActionCodeModeFields, ActionWithEmail, BodyCompaction, ComposeQueueRow, ComposeQueueStatus,
    CrmStrengthRow, DiscordConversation, InterruptedDiscordTurn, NEVER_HEARD_DAYS,
    JournalSyncCursor, LoopFinding, LoopOccurrence, LoopOptions, loop_delivery_footer,
    NativeConversation, NewComposeQueueEntry, PendingActionRow, whatsapp_default_coverable, MANUAL_SEND_PENDING,
    MANUAL_SEND_UNCONFIRMED, PendingNudge, RetryableReply, RevisionRecord, Store,
    StoreError, StoreResult, SurfaceTurnResolution, SurfaceTurnState, SurfaceTurnStatus,
    NUDGE_INTERVAL_MS, WikiTouch, WIKI_TOUCH_KINDS, WIKI_TOUCH_RETENTION_MS,
};

/// Re-exported so extension crates (`augmentagent-proactive`, …) can write
/// `Store::with_conn` closures without taking a direct `rusqlite` dep that
/// could drift from the version this crate links.
pub use owner_reply::{conversation_ids_for, UnansweredConversation};
pub use recipients::Recipients;
pub use rusqlite;

mod triage_calibration;
pub use triage_calibration::triage_calibration_scope;
