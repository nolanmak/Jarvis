//! iMessage history → knowledge base (#882).
//!
//! Reads a private OKF v0.2 conversation bundle (kept fresh by the bundled
//! scripts/imessage exporter or a legacy external job) and feeds it into the KB:
//! - person-page backfill via `merge_person_page` (fill-blanks-only),
//! - `emails` rows (`platform = "imessage"`) so `search_conversation_history`
//!   covers texting history,
//! - incremental `Capture` ingests for fresh messages.

pub mod bundle;
pub mod config;
pub mod conversation_view;
pub mod draft_images;
pub mod heic;
pub mod page;
pub mod reply;
pub mod sync;
pub mod target;

pub use bundle::{
    entry_date, newest_entry_of, parse_entries, synthetic_imessage_email, Bundle, Conversation,
    MessageEntry,
};
pub use config::{
    history_wiki_capture_enabled, poll_interval, send_enabled, sms_enabled, ImessageConfig,
    ENV_POLL_SECS, ENV_SEND_ENABLED, ENV_SMS_ENABLED,
};
pub use page::bump_updated;
pub use sync::{
    batched_delta_email, poll_once, ImessageReport, ImessageSyncer, PollDelta, PollStats,
    WIKI_DIR_ENV,
};
pub use target::{
    conversation_identifier, resolve_target, resolve_target_for, service_label, ImessageTarget,
    TargetError, PHONE_SERVICES,
};
pub use reply::{
    context_body, group_notes, only_own_sends, reply_email, reply_email_for, CardDrafter, Handled, ImessageReplier,
    ImessageReplyConfig, ReplyStats, GROUP_DRAFT_NOTE, GROUP_TRIAGE_POLICY,
};
