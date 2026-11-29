//! Gmail channel adapter for AugmentAgent.
//!
//! Polls Gmail via Composio, spawns Claude per new email (triage → draft → ingest),
//! writes to sqlite, hands drafts to the Discord approval broker. Shared pipeline
//! primitives (`Reasoner`, prompt builders, decision parsing, ingest) live in
//! `augmentagent-channel-core`; this crate owns only Gmail-specific transport.

// #2389 — the durable parking lot for a throttled compose.
pub mod compose_dispatch;
mod draft_body;
pub mod gmail;
pub mod google;
pub mod inbound;
pub mod outbound;
pub mod owner_alerts;
pub mod owner_alert_gate;
pub mod prefilter;
// #2391 — PII in a draft must be traceable to a stored identity record.
pub mod provenance;
pub mod scheduled;
// #1833 D12 — Gmail-direct sender authentication.
pub mod sender_auth;
pub mod sigextract;
pub mod tone;
mod channel;
#[cfg(all(test, target_os = "linux"))]
mod argv_stub;

pub use channel::{
    DEFAULT_POLL_SECS,
    DispatchOutcome, GmailChannel, GmailChannelConfig, GmailWorkHandler, PollOutcome,
};
pub use compose_dispatch::{compose_idem_key, ComposeQueueConfig, ComposeReplay, QueuedCompose};
pub use inbound::{email_to_work_item, GmailInbound};
pub use outbound::{
    classify_outbound, parse_rfc2822_or_ms, Classification, OutboundEvent, OutboundObserver,
    ACTION_ID_HEADER,
};
pub use provenance::{AccountIdentifier, PiiField, Provenance, ProvenanceEvaluator};
pub use scheduled::{
    missed_window_from, record_self_send, PlatformFire, ScheduledPlatformSender,
    ScheduledSendEngine, TickSummary, DEFAULT_MISSED_WINDOW, MISSED_WINDOW_ENV,
    RETRY_EXEMPT_RETRY_COUNT, SEND_DRAFT_TIMEOUT,
};
pub use sigextract::{
    detect_signature_block, is_human_sender, is_meeting_invite, signature_patch, ExtractedFields,
    SignatureBlock, SignatureExtractor, SigError,
};

// Back-compat re-exports: old callers can keep using `augmentagent_channel_email::X`
// for items that moved to `augmentagent-channel-core`. Remove once all callers migrate.
pub use augmentagent_channel_core::{
    decision, decision::Decision, decision::DecisionKind, ingest, prompt, reasoner,
    ClaudeCliReasoner, Reasoner, ReasonerOpts,
};
