//! Shared channel primitives: reasoner trait, prompt builders, decision parsing, wiki ingest,
//! and the [`Trigger`] abstraction for work sources.
//!
//! Platform-specific channels (email, linkedin, slack, …) depend on this crate for the
//! triage → draft → ingest pipeline. Each channel implements its own poll loop and transport,
//! but consumes the same `Reasoner` abstraction and prompt/decision/ingest logic. New platforms
//! additionally implement [`Trigger`] so Phase 2 digests and Phase 3 feed engagement can share
//! one work-source contract instead of inventing their own per platform.

pub mod archetype;
pub mod audit_chain;
pub mod autoship_scope;
pub mod autoship_write_scope;
pub mod autoship_workflow_contract;
pub mod build_scratch;
pub mod cerebras;
pub mod cli_gate;
pub mod code_mode;
pub mod codex;
pub mod codex_tools;
mod native_tool_readiness;
pub mod cooldown;
pub mod conversation_view;
pub mod crm_ship_leads;
pub mod crm_tags;
pub mod decision;
// #2422 — default-off, per-platform "a new DM arrived" owner-alert policy.
pub mod dm_alert;
pub mod draft_context;
pub mod draft_evidence;
pub mod draft_workflow;
pub mod engagement;
pub mod fallback;
pub mod gateway_breaker;
pub mod gemini;
pub mod governor;
pub mod handoff;
mod handoff_outcome;
mod review_history;
mod process_identity;
mod process_tree;
pub mod images;
pub mod link_context;
pub mod ingest;
pub mod mcp;
pub mod memory_nudge;
pub mod outbound_scrub;
pub mod prompt;
pub mod public_net;
pub mod providers;
pub mod public_report;
pub mod reasoner;
pub mod resolve;
pub mod run_resources;
pub mod secret_loader;
pub mod skills;
pub mod state_dir;
// #1930 — one storage authority for every writer: the CLI build gate and the
// Autoship capacity paths outside it admit against the same lock namespace,
// the same growth ledger, the same directory leases and the same CI cleanup
// fence instead of each starting its own.
#[path = "storage_ci_holds.rs"]
pub mod build_storage_ci_holds;
pub mod build_volume;
pub mod storage_checkout;
pub mod storage_coordination;
pub mod storage_reservations;
/// Physical-directory leases. They are lock files in the coordination
/// namespace, so they are implemented beside it and published here under the
/// name every writer reaches them by.
pub mod storage_leases {
    pub use crate::storage_coordination::{ProfileDirs, TargetLeases};
}
pub mod timeparse;
pub mod log_retention;
pub mod token_usage;
pub mod tool_audit;
pub mod trigger;
pub mod turn_failure;

pub use decision::{Decision, DecisionKind};
pub use engagement::{
    auto_post_mode_for, AutoPostMode, PostPublisher, PublishOutcome, ScheduledPostEngine,
};
pub use resolve::{
    default_resolvers, detect_asks_shadow, live_resolvers, resolve_asks, resolve_asks_block,
    resolved_asks_block, AskResolveMode, AskResolver, BusyInterval, ComposioResolveClient,
    DetectedAsk, DriveHit, DriveSearchApi, FreeBusyApi, ResolveCtx, ResolveOutcome,
    ResolvedFill, ResolverKind, UnresolvedAsk,
};
pub use governor::{
    lookup_limit, next_action_delay, quiet_hours_until, requires_approval, scale_cap,
    warmup_curve, ActionKind, ActionRequest, Clock, Denial, HaltReason, HaltState, Outcome,
    Permit, Platform, RateCaps, RateGovernor, RateLimit, Risk, SqliteGovernor, SystemClock,
    TargetAttrs, WindowedCounter, RATE_TABLE,
};
pub use mcp::{default_mcp_config_path, McpConfig, McpServerConfig};
pub use memory_nudge::{default_cycles_root, CycleLogger, CycleSummary, CycleSurface};
pub use reasoner::{ClaudeCliReasoner, Reasoner, ReasonerError, ReasonerOpts};
// #655 — multi-provider failover: one Reasoner seam, N provider adapters.
pub use cooldown::CooldownLatch;
pub use fallback::{build_workflow_builder, build_workflow_pinned, build_workflow_reasoner, build_pinned, build_reasoner, ineligible_reason, FallbackReasoner, LaneAvailability};
// #1040 — content-level endings and the completed-work re-dispatch guard.
pub use handoff_outcome::CompletedWithoutSummary;
pub use turn_failure::{FailureClass, TurnFailure};
pub use images::{extract_image_markers, image_marker_line, IMAGE_MARKER_PREFIX};
pub use providers::{CapabilityClass, ModelTier, ProviderKind};
pub use skills::{SkillEntry, SkillRegistry};
// #501 — deterministic send-time parsing for scheduled sends (shared with
// the query-mode `--send-at` flag, #502).
pub use timeparse::{
    parse_send_at, resolve_token, validate_send_at, MAX_HORIZON_MS, MIN_LEAD_MS, SKEW_MS,
};
pub use tool_audit::{
    build_audit_record, default_audit_log_path, format_notice, is_high_risk, parse_stream_event,
    truncate_stream, AuditLogger, AuditNotifier, AuditRecord, ToolEvent,
};
pub use trigger::{
    kind as work_item_kind, ChannelRunner, DigestSource, FriendFeedSource, FriendFeedTrigger,
    InboundMessageTrigger, InboundSource, Trigger, WorkItem, WorkItemHandler,
};

pub mod model_router;
pub mod model_selection;
pub mod yolo;
pub mod yolo_preset;
pub mod native_session;
pub mod native_vm;
// #1288 — the transport-neutral conversation turn (native sessions, turn
// claims, cancellation) shared by Discord and Slack, and its conformance
// fixtures.
pub mod surface_conformance;
pub mod surface_turn;

pub mod phone_agent;
pub mod phone_attention;
mod phone_timing;
pub mod phone_fast;

pub mod triage_capture;
