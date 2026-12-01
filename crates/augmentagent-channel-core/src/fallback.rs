//! `FallbackReasoner` — the multi-provider composite (#655/#659).
//!
//! One `Reasoner` seam, N providers behind it. The composite walks the
//! configured chain in order and returns the first success. Failover is
//! deliberately narrow:
//!
//! - It triggers ONLY on a typed [`ReasonerError`] in the failure chain —
//!   provider-side (`RateLimited`/`Timeout`/`Unavailable`, which also latch
//!   a cooldown) or `Local` (missing binary / corrupted config: try the next
//!   provider, but don't latch — a local fault can be fixed any second).
//! - An **untyped** error returns immediately. Untyped means the failure
//!   happened above the provider layer (test doubles, extraction) or is a
//!   content-level problem — re-asking a different model would convert
//!   refusals into plausible-but-wrong answers, the #450/#451 pathway.
//!   Adapters use this on purpose for turns that ended on their own content:
//!   a content-class [`TurnFailure`](crate::turn_failure::TurnFailure),
//!   which claude's empty output and codex's content failures both are
//!   (#1040). The table in `turn_failure` decides which codex failures are
//!   outages. A codex failure that table does not recognise is an outage on a
//!   text or read call, and untyped on a write or agentic call. For write or
//!   agentic calls, `UNRECOGNISED_STRIKE_LIMIT` consecutive untyped failures
//!   latch the provider for the short outage cooldown, but the failed calls
//!   are never re-dispatched.
//! - **Finished work without a summary is not dispatched again (#1040).**
//!   When a write or agentic call ends with a Content `TurnFailure` and its
//!   journal holds completed operations and no uncertain ones, the chain
//!   returns [`CompletedWithoutSummary`](crate::CompletedWithoutSummary) and
//!   records that verdict next to the journal. A later dispatch that uses
//!   the same journal (the same turn identity) returns the verdict again
//!   without spawning a provider. A provider-side interruption or an
//!   unrecognised ending is not a finished turn, so a retry still resumes
//!   from the receipts, as before.
//! - **One pass over the chain per call.** No per-provider retries; #448's
//!   no-retry rule survives intact inside each adapter.
//!
//! Latched providers are skipped without spawning anything — that skip is
//! what turns the 2-minute triage re-poll during an outage from a ~24k-token
//! spawn per email into a millisecond no-op (#660's worst ladder).
//!
//! `call_code_mode` / `call_code_mode_with_repair` are NOT overridden: the
//! trait defaults delegate to `call`, so code-mode rides the chain for free
//! and the fenced-block extraction stays above the failover boundary.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use tracing::{info, warn};

use crate::cooldown::CooldownLatch;
use crate::gateway_breaker::{GatewayBreaker, RouteDecision, RoutedOutcome};
use crate::providers::{allowed_for, bin_resolves, chain_from_env, classify, ProviderKind};
use crate::reasoner::{ClaudeCliReasoner, Reasoner, ReasonerError, ReasonerOpts};

#[cfg(test)]
tokio::task_local! {
    static AFTER_ROUTE_SELECTION: Arc<dyn Fn() + Send + Sync>;
}

/// Default cooldown when a rate-limit refusal carries no parseable reset
/// hint. Claude session windows are 5-hourly; 30 minutes re-probes a few
/// times per window without hammering.
fn default_ratelimit_cooldown() -> chrono::Duration {
    let secs = std::env::var("AUGMENTAGENT_COOLDOWN_RATELIMIT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(1800);
    chrono::Duration::seconds(secs)
}

/// #2802 — default cooldown for a long-window quota refusal (weekly, daily
/// or monthly limit, exhausted credits) whose reset cannot be read. Such a
/// wall lasts days, so the 30-minute session default re-probed it ~48 times
/// a day; 6 h still notices an early reset (a credit top-up) the same day.
fn default_long_limit_cooldown() -> chrono::Duration {
    let secs = std::env::var("AUGMENTAGENT_COOLDOWN_LONG_LIMIT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(6 * 3600);
    chrono::Duration::seconds(secs)
}

/// #2802 — added to a parsed reset so the first probe after the latch lands
/// after the provider's own window has rolled over, not seconds before it.
const LIMIT_RESET_MARGIN: chrono::Duration = chrono::Duration::minutes(2);

/// Cooldown for outage-shaped failures (timeout / unavailable). Deliberately
/// SHORT (#655 review): with the default claude-only chain a latch is a
/// hard no-service window, so one transient non-zero exit must cost ~a
/// minute of fast-fails, not five — real outages just re-latch on the next
/// probe, which still caps spawn pressure at ~1/min instead of every call.
fn default_unavailable_cooldown() -> chrono::Duration {
    let secs = std::env::var("AUGMENTAGENT_COOLDOWN_UNAVAILABLE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(60);
    chrono::Duration::seconds(secs)
}

/// #1040 / #1069 review H1 — consecutive unrecognised failures on write or
/// agentic calls before the provider is latched for the outage cooldown.
///
/// One is not enough: it may be a content failure in wording the table does
/// not know, and latching would take a healthy provider away from every other
/// caller. Three in a row with no success between them, each within
/// [`unrecognised_strike_window`] of the previous strike, is the provider, not
/// one request. The latch that follows is the same short outage cooldown
/// (`AUGMENTAGENT_COOLDOWN_UNAVAILABLE_SECS`, 60 s by default), so a real
/// outage costs at most three spawns per cooldown instead of one per request,
/// and a wrong guess costs one minute. The failed calls themselves are never
/// re-dispatched: the latch only affects later requests.
const UNRECOGNISED_STRIKE_LIMIT: u32 = 3;

/// The longest gap between two strikes of one run. A strike more than this
/// after the previous one starts a new run. It bounds each gap, not the span
/// of the whole run: three strikes 50 minutes apart still latch.
fn unrecognised_strike_window() -> chrono::Duration {
    chrono::Duration::hours(1)
}

/// Hard ceiling on any latch derived from a PARSED reset hint (#655 review).
///
/// The parser ([`crate::reasoner::parse_reset_hint`]) already bounds what it
/// returns: a bare clock ("resets 9:30am", Claude's 5-hourly session) at
/// most 6 h out, and an explicit date (Codex's and, since #2802, Claude's
/// weekly wall) at most 8 days out. Clamping a dated reset to 6 h made the
/// chain re-spawn the provider into the same wall every cooldown while
/// reporting a reset that had passed, so both native providers get the
/// parser's 8-day horizon (plus the reset margin).
fn max_ratelimit_latch(kind: ProviderKind) -> chrono::Duration {
    match kind {
        // Nothing else can answer a yolo turn, so a long latch would leave
        // the thread dead; the vendor's limits reset well within the hour.
        ProviderKind::Yolo => chrono::Duration::hours(1),
        _ => chrono::Duration::days(8),
    }
}

struct Entry {
    kind: ProviderKind,
    reasoner: Arc<dyn Reasoner>,
}

/// The gateway breaker that belongs with `latch`: one cooldown file holds
/// both the provider cooldowns and the gateway's state (#2400).
fn breaker_for(latch: &CooldownLatch) -> GatewayBreaker {
    GatewayBreaker::at(latch.path().to_path_buf())
}

/// What the breaker makes of one routed call. A failure is classified from
/// its typed provider detail where there is one, so the status the gateway
/// reported survives the anyhow chain.
fn routed_outcome(res: &anyhow::Result<String>) -> RoutedOutcome {
    match res {
        Ok(_) => RoutedOutcome::Success,
        Err(err) => RoutedOutcome::classify_failure(
            true,
            &ReasonerError::find_in(err).map_or_else(|| format!("{err:#}"), |re| re.to_string()),
        ),
    }
}

#[derive(Default)]
struct ReviewLifecycle {
    /// The record review decisions read and every builder is added to: the
    /// branch's when resuming, the attempt's own when fresh (#1037).
    path: Option<std::path::PathBuf>,
    /// #1037 — fresh attempts only: the branch record. It receives every
    /// builder too, because until the attempt's push lands the remote may
    /// still hold the earlier work, and [`FallbackReasoner::supersede_review_history`]
    /// replaces it with the attempt's record once the push has landed.
    branch: Option<std::path::PathBuf>,
    admitted: bool,
}

/// The composite. Concrete (not `dyn`) so the ~28 construction sites and the
/// channel generics swap from `ClaudeCliReasoner` with a one-word change.
pub struct FallbackReasoner {
    entries: Vec<Entry>,
    profile_enabled: fn(ProviderKind) -> bool,
    builder_pin: Option<ProviderKind>,
    /// Adapters registered only for dashboard routing; direct mode excludes them.
    gateway_only: Vec<ProviderKind>,
    workflow_native_only: bool,
    latch: CooldownLatch,
    /// #2401 — the shared model-gateway breaker, on the same file as
    /// `latch`, so every reasoner in this process and the next one after a
    /// restart read one gateway state.
    breaker: GatewayBreaker,
    /// #803 — resource accounting for this instance: `(provider, calls
    /// attempted, calls that returned Ok)`, in chain order of first use. The
    /// auto-PR loop builds one reasoner per attempt, so this IS the attempt's
    /// spend and the record of which provider actually served it.
    usage: std::sync::Mutex<Vec<(&'static str, u32, u32)>>,
    mutation_providers: std::sync::Mutex<Vec<ProviderKind>>,
    review_history: std::sync::Mutex<ReviewLifecycle>,
    handoff_root: Option<std::path::PathBuf>,
    workflow_audit: std::sync::Mutex<Option<std::sync::Arc<crate::tool_audit::AuditLogger>>>,
}

/// Why `kind` cannot serve calls on this box (binary absent, no resolvable
/// auth), or `None` when it is usable. Claude is always eligible — it is the
/// primary this daemon has run on since day one, and a missing `claude`
/// binary should fail loudly per call, not silently vanish. Public so
/// `doctor` (#658) reports the same verdict the chain builder reaches,
/// instead of a second opinion that can drift from it.
pub fn ineligible_reason(kind: ProviderKind) -> Option<String> {
    match crate::model_router::current() {
        Err(_) => Some("invalid model router configuration".into()),
        Ok(Some(config)) if config.enabled() => {
            if config.allows(kind) { gateway_ineligible_reason(kind) }
            else { Some("excluded by selected model route".into()) }
        }
        _ => native_ineligible_reason(kind),
    }
}

/// A native login check for callers that must not count an opaque gateway
/// alias as an independent model (for example, automated code review).
pub fn native_ineligible_reason(kind: ProviderKind) -> Option<String> {
    match kind {
        ProviderKind::Claude => None,
        ProviderKind::Codex => {
            let bin = crate::codex::codex_bin();
            if !bin_resolves(&bin) {
                return Some(format!("{bin:?} not installed"));
            }
            if !crate::codex::codex_auth_available() {
                return Some(
                    "no CODEX_API_KEY and no auth.json — run `codex login` or seed the key"
                        .to_string(),
                );
            }
            None
        }
        ProviderKind::Gemini => {
            let bin = crate::gemini::gemini_bin();
            if !bin_resolves(&bin) {
                return Some(format!("{bin:?} not installed"));
            }
            if crate::secret_loader::load_provider_key("GEMINI_API_KEY").is_none() {
                return Some("no GEMINI_API_KEY in keyring/env".to_string());
            }
            None
        }
        ProviderKind::Cerebras => {
            if crate::secret_loader::load_provider_key("CEREBRAS_API_KEY").is_none() {
                return Some("no CEREBRAS_API_KEY in keyring/env".to_string());
            }
            None
        }
        ProviderKind::Qwen | ProviderKind::Glm => Some("Runpod profile requires a configured model gateway".into()),
        // Never a chain member or an independent reviewer.
        ProviderKind::Yolo => Some("yolo runs only in yolo threads".into()),
    }
}

/// Native reviewer eligibility inside an explicitly required workflow only.
pub fn workflow_native_ineligible_reason(kind:ProviderKind)->Option<String> {
    if !matches!(kind,ProviderKind::Codex|ProviderKind::Claude) {return Some("provider has no declared native VM identity".into());}
    if let Some(reason)=gateway_ineligible_reason(kind){return Some(reason);}
    let report=crate::native_vm::readiness::credentials(kind.name());
    if !report.permits_attempt() {return Some(format!("native-provider:{}:{}",kind.name(),report.reason()));}
    let runtime=crate::native_vm::readiness::runtime::provider_runtime(kind.name());
    (runtime.status!="executable-compatible").then(||format!("native-provider:{}:{}",kind.name(),runtime.status))
}
fn workflow_route_auth(kind: ProviderKind, routed: bool) -> bool {
    let auth=if routed { crate::native_vm::declared_router_auth(kind.name()).unwrap_or(false) }
        else { crate::native_vm::declared_native_auth(kind.name()).unwrap_or(false) };
    auth && crate::native_vm::readiness::runtime::provider_runtime(kind.name()).status=="executable-compatible"
}

fn workflow_entry_for(kind:ProviderKind)->Option<Entry> {
    workflow_native_ineligible_reason(kind).is_none().then(||unchecked_entry(kind))
}
fn workflow_gateway_entry_for(kind:ProviderKind)->Option<Entry> {
    (gateway_ineligible_reason(kind).is_none() && crate::native_vm::declared_router_auth(kind.name()).unwrap_or(false)).then(||unchecked_entry(kind))
}

/// Construct the entry for one provider, or `None` when it is not eligible.
fn entry_for(kind: ProviderKind) -> Option<Entry> {
    if let Some(reason) = native_ineligible_reason(kind) {
        info!("reasoner chain: {} skipped ({reason})", kind.name());
        return None;
    }
    Some(unchecked_entry(kind))
}

/// Gateway credentials authenticate inference; only the local CLI is required.
fn gateway_entry_for(kind: ProviderKind) -> Option<Entry> {
    gateway_ineligible_reason(kind).is_none().then(|| unchecked_entry(kind))
}

fn gateway_ineligible_reason(kind: ProviderKind) -> Option<String> {
    let bin = match kind {
        ProviderKind::Claude => std::env::var("CLAUDE_CLI").unwrap_or_else(|_| "claude".into()),
        ProviderKind::Codex | ProviderKind::Qwen | ProviderKind::Glm => crate::codex::codex_bin(),
        _ => return Some("unsupported gateway adapter".into()),
    };
    (!bin_resolves(&bin)).then(|| format!("{bin:?} not installed"))
}

fn unchecked_entry(kind: ProviderKind) -> Entry {
    let reasoner: Arc<dyn Reasoner> = match kind {
        ProviderKind::Claude => Arc::new(ClaudeCliReasoner::new()),
        ProviderKind::Codex => Arc::new(crate::codex::CodexCliReasoner::openai()),
        ProviderKind::Qwen | ProviderKind::Glm => Arc::new(crate::codex::CodexCliReasoner::runpod(kind)),
        ProviderKind::Gemini => Arc::new(crate::gemini::GeminiCliReasoner::new()),
        ProviderKind::Yolo => Arc::new(crate::codex::CodexCliReasoner::yolo()),
        // Thin chat-completions client (#663 plan B — codex ≥0.148 removed
        // wire_api=chat and Cerebras has no Responses API).
        ProviderKind::Cerebras => Arc::new(crate::cerebras::CerebrasHttpReasoner::new()),
    };
    Entry { kind, reasoner }
}

/// Register the adapters the configured chain does not name; returns the
/// kinds that are gateway-only (excluded from direct-mode dispatch).
///
/// Gateway adapters are pre-registered while a router is configured, even in
/// direct mode, so the dashboard can enable routing without a restart.
/// Without a router, native subscription adapters stay dormant for explicit
/// selection.
fn register_dormant(
    entries: &mut Vec<Entry>,
    router_configured: bool,
    workflow: bool,
    native: &dyn Fn(ProviderKind) -> Option<Entry>,
    gateway: &dyn Fn(ProviderKind) -> Option<Entry>,
) -> Vec<ProviderKind> {
    let mut gateway_only = Vec::new();
    for kind in [ProviderKind::Claude, ProviderKind::Codex, ProviderKind::Qwen, ProviderKind::Glm] {
        if entries.iter().any(|e| e.kind == kind) {
            continue;
        }
        // #2539 — a natively ready Codex is a real direct-mode fallback, not
        // a dormant adapter: otherwise a Claude cooldown leaves the chain
        // empty and the turn hard-fails. Workflows keep their strict chain.
        if !workflow && kind == ProviderKind::Codex {
            if let Some(entry) = native(kind) {
                entries.push(entry);
                continue;
            }
        }
        let dormant = if router_configured {
            gateway(kind)
        } else if matches!(kind, ProviderKind::Claude | ProviderKind::Codex) {
            native(kind)
        } else {
            None
        };
        if let Some(entry) = dormant {
            gateway_only.push(kind);
            entries.push(entry);
        }
    }
    gateway_only
}

/// Build the production reasoner from `AUGMENTAGENT_REASONER_CHAIN`.
///
/// Eligibility is checked once per construction: a fallback CLI that is not
/// installed (or has no resolvable auth) is dropped from the chain with one
/// log line instead of erroring on every call.
pub fn build_reasoner() -> Arc<FallbackReasoner> { build_reasoner_inner(false) }
pub fn build_workflow_reasoner()->Arc<FallbackReasoner> {build_reasoner_inner(true)}
fn build_reasoner_inner(workflow:bool)->Arc<FallbackReasoner> {
    let entry_for=if workflow {workflow_entry_for} else {entry_for};
    let gateway_entry_for=if workflow {workflow_gateway_entry_for} else {gateway_entry_for};
    let mut entries: Vec<Entry> = chain_from_env().into_iter().filter_map(entry_for).collect();
    let router_configured = crate::model_router::load().ok().flatten().is_some();
    let gateway_only = register_dormant(&mut entries, router_configured, workflow, &entry_for, &gateway_entry_for);
    if entries.is_empty() && !workflow {
        // Unreachable via chain_from_env (it always yields claude), but keep
        // the invariant explicit: the composite always has a primary.
        entries.push(Entry {
            kind: ProviderKind::Claude,
            reasoner: Arc::new(ClaudeCliReasoner::new()),
        });
    }
    if entries.len() > 1 {
        let names: Vec<_> = entries.iter().map(|e| e.kind.name()).collect();
        info!("reasoner chain active: {}", names.join(" → "));
    }
    // Registered unconditionally, with or without a model gateway, and not
    // for workflows. Readiness is checked per turn; dispatch keeps this entry
    // out of every call whose selected profile is not Yolo.
    if !workflow {
        entries.push(unchecked_entry(ProviderKind::Yolo));
    }
    let latch = CooldownLatch::system();
    Arc::new(FallbackReasoner {
        entries,
        profile_enabled: crate::model_selection::runtime_profile_enabled,
        builder_pin: None,
        gateway_only,
        breaker: breaker_for(&latch),
        latch,
        usage: std::sync::Mutex::new(Vec::new()),
        mutation_providers: std::sync::Mutex::new(Vec::new()),
        workflow_native_only: workflow,
        workflow_audit: std::sync::Mutex::new(None),
        review_history: std::sync::Mutex::new(ReviewLifecycle::default()),
        handoff_root: crate::handoff::system_root(),
    })
}

/// #828 — a reasoner pinned to exactly ONE provider, or `None` when that
/// provider is not eligible.
///
/// This exists for the independent-review stage, where the whole value is
/// that the reviewer is NOT the author. `build_reasoner` would hand back
/// Claude (the head of the chain), so an independent review built on it
/// would be Claude reviewing Claude while the PR claimed otherwise.
///
/// Deliberately returns `None` rather than falling back: a caller that
/// cannot get the provider it asked for must be able to tell, and must fail
/// closed. There is no chain here, so failover cannot silently occur either.
pub fn build_pinned(kind: ProviderKind) -> Option<Arc<FallbackReasoner>> { build_pinned_inner(kind,false) }
pub fn build_workflow_pinned(kind:ProviderKind)->Option<Arc<FallbackReasoner>> {build_pinned_inner(kind,true)}
/// An explicit workflow builder selection is immutable for this instance. It
/// overrides the interactive selection only during its own calls; independently
/// constructed reviewers and adjudicators retain their separate selection.
pub fn build_workflow_builder(kind: ProviderKind) -> Option<Arc<FallbackReasoner>> {
    if !matches!(kind, ProviderKind::Claude | ProviderKind::Codex) { return None; }
    let mut builder = build_pinned_inner(kind, true)?;
    Arc::get_mut(&mut builder)?.builder_pin = Some(kind);
    Some(builder)
}

fn build_pinned_inner(kind:ProviderKind,workflow:bool)->Option<Arc<FallbackReasoner>> {
    let native = if workflow {workflow_entry_for(kind)} else {entry_for(kind)};
    let gateway_only = if native.is_none() { vec![kind] } else { Vec::new() };
    native.or_else(|| {
        if workflow {return None;}
        let config = crate::model_router::load().ok().flatten()?;
        (config.enabled() && config.allows(kind)).then(|| gateway_entry_for(kind)).flatten()
    }).map(|entry| {
        let latch = CooldownLatch::system();
        Arc::new(FallbackReasoner {
            entries: vec![entry],
            profile_enabled: crate::model_selection::runtime_profile_enabled,
        builder_pin: None,
            gateway_only,
            breaker: breaker_for(&latch),
            latch,
            usage: std::sync::Mutex::new(Vec::new()),
            mutation_providers: std::sync::Mutex::new(Vec::new()),
            workflow_native_only: workflow,
            workflow_audit: std::sync::Mutex::new(None),
            review_history: std::sync::Mutex::new(ReviewLifecycle::default()),
            handoff_root: crate::handoff::system_root(),
        })
    })
}

/// #1030 — whether the chain can serve a capability class, and if not, which
/// kind of "no" it is. See [`FallbackReasoner::lane_availability`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneAvailability {
    /// At least one eligible provider is ready.
    Available,
    /// Every eligible provider is on a cooldown, with its reset where known.
    /// A pause: the caller should hold, unbilled.
    AllLatched(Vec<(String, Option<chrono::DateTime<chrono::Utc>>)>),
    /// No provider in the chain is cleared for this class at all. A
    /// configuration fault, not a pause — waiting will never fix it.
    NoEligibleProvider,
}

impl FallbackReasoner {
    pub fn builder_provider_pin(&self) -> Option<ProviderKind> { self.builder_pin }

    fn selected_profile(&self) -> anyhow::Result<Option<ProviderKind>> {
        Ok(self.builder_pin.or(crate::model_selection::current()?))
    }

    /// Claude-only composite — behaviorally identical to the pre-#655
    /// `ClaudeCliReasoner` construction it replaces.
    pub fn claude_only() -> Self {
        let latch = CooldownLatch::system();
        FallbackReasoner {
            gateway_only: Vec::new(),
            profile_enabled: crate::model_selection::runtime_profile_enabled,
        builder_pin: None,
            entries: vec![Entry {
                kind: ProviderKind::Claude,
                reasoner: Arc::new(ClaudeCliReasoner::new()),
            }],
            breaker: breaker_for(&latch),
            latch,
            usage: std::sync::Mutex::new(Vec::new()),
            mutation_providers: std::sync::Mutex::new(Vec::new()),
            workflow_native_only: false,
            workflow_audit: std::sync::Mutex::new(None),
            review_history: std::sync::Mutex::new(ReviewLifecycle::default()),
            handoff_root: crate::handoff::system_root(),
        }
    }

    /// Test constructor: explicit (kind, reasoner) chain + latch path.
    pub fn for_tests(
        chain: Vec<(ProviderKind, Arc<dyn Reasoner>)>,
        latch: CooldownLatch,
    ) -> Self {
        FallbackReasoner {
            gateway_only: Vec::new(),
            profile_enabled: |_| true,
            builder_pin: None,
            entries: chain
                .into_iter()
                .map(|(kind, reasoner)| Entry { kind, reasoner })
                .collect(),
            breaker: breaker_for(&latch),
            latch,
            usage: std::sync::Mutex::new(Vec::new()),
            mutation_providers: std::sync::Mutex::new(Vec::new()),
            workflow_native_only: false,
            workflow_audit: std::sync::Mutex::new(None),
            review_history: std::sync::Mutex::new(ReviewLifecycle::default()),
            handoff_root: None,
        }
    }

    /// Providers currently configured (for status surfaces).
    /// #1030 — can this chain serve `class` right now, and if not, why not?
    ///
    /// The two "no" answers are different problems and must not be conflated.
    /// Every eligible provider being on a quota cooldown is a PAUSE: work
    /// resumes on its own, and the caller should hold. No provider being
    /// eligible at all is a CONFIGURATION fault — a chain that cannot serve
    /// this preset will never serve it, and reporting that as a pause masks a
    /// deployment problem as a normal wait.
    pub fn lane_availability(
        &self,
        class: crate::providers::CapabilityClass,
    ) -> LaneAvailability {
        let providers = self.lane_provider_availability(class);
        if providers.iter().any(|(_, until)| until.is_none()) {
            LaneAvailability::Available
        } else if providers.is_empty() {
            LaneAvailability::NoEligibleProvider
        } else {
            LaneAvailability::AllLatched(providers.into_iter().map(|(kind, until)| (kind.name().to_string(), until)).collect())
        }
    }

    /// Same routing, capability and credential admission as lane availability,
    /// with identities retained for read-only workflow role checks.
    pub fn lane_provider_availability(&self, class: crate::providers::CapabilityClass)
        -> Vec<(ProviderKind, Option<chrono::DateTime<chrono::Utc>>)> {
        let Ok(selected) = self.selected_profile() else { return vec![]; };
        let Ok(config) = crate::model_router::current() else { return vec![]; };
        let required=self.workflow_native_only || self.workflow_audit.lock().ok().and_then(|logger|logger.clone()).is_some_and(|logger|logger.run_resources_required());
        let Ok(routing) = crate::model_router::select_profile_for_workflow(config, selected, required) else { return vec![]; };
        let mut providers = Vec::new();
        for entry in &self.entries {
            if selected.is_some_and(|profile| entry.kind != profile) { continue; }
            if !(self.profile_enabled)(entry.kind) { continue; }
            if routing.as_ref().is_some_and(|r| !r.allows(entry.kind))
                || (selected.is_none() && !routing.as_ref().is_some_and(|r| r.enabled()) && self.gateway_only.contains(&entry.kind)) {
                continue;
            }
            if required && (self.workflow_native_only || entry.reasoner.defers_model_admission())
                && !workflow_route_auth(entry.kind, routing.as_ref().is_some_and(|r| r.enabled())) {
                continue;
            }
            if !allowed_for(entry.kind, class) { continue; }
            let until = if routing.as_ref().is_some_and(|r| r.enabled()) { None } else { self.latch.latched_until(entry.kind.name()) };
            providers.push((entry.kind, until));
        }
        providers
    }

    /// #2812 — whether `kind` could serve an owner turn right now: in the
    /// chain, admitted for full agentic work and not latched.
    pub fn provider_ready(&self, kind: ProviderKind) -> bool {
        self.lane_provider_availability(crate::providers::CapabilityClass::FullAgentic)
            .iter()
            .any(|(provider, until)| *provider == kind && until.is_none())
    }

    pub fn provider_names(&self) -> Vec<&'static str> {
        self.entries.iter().map(|e| e.kind.name()).collect()
    }

    /// Bind a draft's durable authorship before any builder invocation. The
    /// state stays outside the worktree, so model edits cannot erase authors.
    /// Missing provenance on resume remains unknown and cannot authorize review.
    ///
    /// #1037 — a fresh attempt (`resuming == false`) reviews against its own
    /// builders only, because it builds from `main`; the branch record keeps
    /// every earlier author as well until [`Self::supersede_review_history`]
    /// says the attempt's push replaced the branch.
    pub fn track_review_history(&self, repository: &std::path::Path, branch: &str, resuming: bool) -> anyhow::Result<()> {
        let mut bound = self.review_history.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(!bound.admitted, "review history must be bound before reasoning starts");
        anyhow::ensure!(bound.path.is_none(), "review history already bound");
        let root = self.handoff_root.as_ref().and_then(|p| p.parent())
            .ok_or_else(|| anyhow::anyhow!("private review history storage unavailable"))?.join("review-history");
        let repository = repository.canonicalize()?;
        let repository = repository.to_string_lossy();
        if resuming {
            bound.path = Some(crate::review_history::initialize(&root, &repository, branch, true)?);
        } else {
            let (branch_record, attempt) = crate::review_history::begin_attempt(&root, &repository, branch)?;
            bound.path = Some(attempt);
            bound.branch = Some(branch_record);
        }
        Ok(())
    }

    /// #1037 — this fresh attempt's push replaced the branch on the remote.
    ///
    /// From here the branch record is exactly this attempt's builders, and any
    /// later builder is recorded there. Call it only once the push has landed:
    /// before that the remote may still hold the earlier work, which is why
    /// the branch record is the union until now. Only a fresh attempt can do
    /// this; a resumed draft appends to the branch it found and never replaces
    /// its authors.
    pub fn supersede_review_history(&self) -> anyhow::Result<()> {
        let mut bound = self.review_history.lock().unwrap_or_else(|e| e.into_inner());
        let (Some(attempt), Some(branch)) = (bound.path.clone(), bound.branch.clone()) else {
            anyhow::bail!("only a fresh attempt's review history can supersede a branch");
        };
        crate::review_history::supersede(&branch, &attempt)?;
        bound.path = Some(branch);
        bound.branch = None;
        Ok(())
    }

    /// `None` means unknown provenance, not an empty list of authors.
    pub fn review_authors(&self) -> anyhow::Result<Option<Vec<ProviderKind>>> {
        let path = self.review_history.lock().unwrap_or_else(|e| e.into_inner()).path.clone();
        match path {
            Some(path) => crate::review_history::authors(&path),
            None => Ok(None),
        }
    }

    /// Revise an existing draft without recruiting its independent reviewer
    /// into the builder role. Unknown provenance cannot authorize revisions.
    pub async fn call_revision(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
        let authors = self.review_authors()?.filter(|authors| !authors.is_empty())
            .ok_or_else(|| anyhow::anyhow!("revision requires known builder provenance"))?;
        self.dispatch(opts, message, false, Some(&authors)).await
    }

    /// Providers dispatched with mutation-capable tools on this instance.
    /// Record attempts before awaiting execution: an error or cancellation
    /// does not prove the provider left the workspace unchanged. Review
    /// selection must exclude every such provider, not just the final one.
    /// Callers resuming a draft must also load its persisted authorship.
    pub fn mutation_providers(&self) -> Vec<ProviderKind> {
        self.mutation_providers.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// One more call dispatched to `name` (before the provider runs).
    fn note_call(&self, name: &'static str) {
        let mut u = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        match u.iter_mut().find(|(n, _, _)| *n == name) {
            Some(row) => row.1 += 1,
            None => u.push((name, 1, 0)),
        }
    }

    /// The call just dispatched to `name` returned Ok.
    fn note_ok(&self, name: &'static str) {
        let mut u = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        match u.iter_mut().find(|(n, _, _)| *n == name) {
            Some(row) => row.2 += 1,
            None => u.push((name, 1, 1)),
        }
    }

    /// #803 — `(provider, calls attempted, calls served)` for this instance.
    pub fn usage(&self) -> Vec<(&'static str, u32, u32)> {
        self.usage.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Calls attempted across every provider on this instance.
    pub fn calls(&self) -> u32 {
        self.usage().iter().map(|(_, c, _)| c).sum()
    }

    /// `"claude 3/3, codex 1/2"` — served/attempted per provider; empty when
    /// nothing was called.
    pub fn usage_summary(&self) -> String {
        self.usage()
            .iter()
            .map(|(n, c, ok)| format!("{n} {ok}/{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Harness-owned workflow sink overrides global preset logging without
    /// changing which provider actually serves or is attributed to the call.
    pub fn set_workflow_audit(&self, logger: std::sync::Arc<crate::tool_audit::AuditLogger>) -> anyhow::Result<()> {
        logger.protected_health()?;
        *self.workflow_audit.lock().map_err(|_| anyhow::anyhow!("workflow audit binding lock poisoned"))? = Some(logger);
        Ok(())
    }

    pub fn uses_isolated_command_storage(&self,opts:&ReasonerOpts)->anyhow::Result<bool> {
        let mut effective=opts.clone();
        effective.audit_logger=self.workflow_audit.lock().map_err(|_|anyhow::anyhow!("workflow audit binding lock poisoned"))?.clone()
            .or_else(||opts.audit_logger.clone());
        Ok(crate::codex_tools::isolated_command_storage(&effective))
    }

    async fn dispatch(
        &self,
        opts: &ReasonerOpts,
        user_message: &str,
        transcript: bool,
        revision_authors: Option<&[ProviderKind]>,
    ) -> anyhow::Result<String> {
        let logger = self.workflow_audit.lock().map_err(|_| anyhow::anyhow!("workflow audit binding lock poisoned"))?.clone()
            .or_else(|| opts.audit_logger.clone());
        let mut effective_opts = opts.clone();
        if let Some(logger) = &logger {
            logger.drain_checked().await?;
            effective_opts.audit_logger = Some(logger.clone());
        }
        let opts = &effective_opts;
        let required=opts.audit_logger.as_ref().is_some_and(|logger|logger.run_resources_required());
        anyhow::ensure!(!self.workflow_native_only || required,"workflow-native reasoner requires protected workflow policy");
        // Respect a caller-pinned routing snapshot (including native phone turns).
        // Unscoped dispatch still reloads configuration for the next request.
        // Bind the selected profile and router mode together for this logical
        // call. Unscoped callers can change the selection file after this
        // read; dispatch_snapshot must not pick up their newer model.
        let selected = self.selected_profile()?;
        // A yolo turn never consults the model gateway: a missing, enabled or
        // invalid router file must not change or fail it.
        let config = if selected == Some(ProviderKind::Yolo) {
            None
        } else {
            let config = crate::model_router::current().map_err(|_| ReasonerError::Local {
                message: "Invalid model router configuration; refusing dispatch".into(),
            })?;
            crate::model_router::select_profile_for_workflow(config, selected, required)?
        };
        // #2401 — the breaker decides BEFORE the route is bound, so no
        // adapter reading this snapshot can open a gateway connection while
        // the gateway is resting. An open breaker drops the route for this
        // call: the chain then runs exactly as it does with no gateway
        // configured, direct providers first and gateway-only entries out,
        // because the same request may well succeed on a provider's own
        // login. A due probe keeps the route — it IS the probe.
        let config = match config.as_ref().filter(|router| router.enabled())
            .map(|_| self.breaker.decide(Utc::now()))
        {
            Some(RouteDecision::Direct { .. }) => None,
            _ => config,
        };
        #[cfg(test)]
        let _ = AFTER_ROUTE_SELECTION.try_with(|hook| hook());
        let outcome = crate::model_selection::SELECTED_PROFILE.scope(selected,
            crate::model_router::SNAPSHOT.scope(config,
                self.dispatch_snapshot(opts, user_message, transcript, revision_authors))).await;
        if let Some(logger) = logger { logger.drain_checked().await?; }
        outcome
    }

    async fn dispatch_snapshot(
        &self, opts: &ReasonerOpts, user_message: &str, transcript: bool,
        revision_authors: Option<&[ProviderKind]>,
    ) -> anyhow::Result<String> {
        let selected = crate::model_selection::current()?;
        let routing = if selected == Some(ProviderKind::Yolo) { None } else { crate::model_router::current()? };
        if let Some(profile) = selected {
            if !(self.profile_enabled)(profile) {
                return Err(ReasonerError::Local {
                    message: format!("{} is paused by the operator; no inference was started", profile.name()),
                }.into());
            }
        }
        // Binding and admission share one lock. Once admitted, no caller can
        // retrofit a history that misses an earlier mutating dispatch.
        self.review_history.lock().unwrap_or_else(|e| e.into_inner()).admitted = true;
        let class = classify(opts);
        // restrict_env selects a strong transport capability, not permission to
        // mutate. A supplied-evidence fresh review must never gain a journal
        // (and its previous conversation) merely because its env is restricted.
        let fresh_review = crate::native_session::is_fresh_review();
        if fresh_review && (!opts.allowed_tools.is_empty() || opts.settings_json.is_some() || opts.handoff_path.is_some()) {
            return Err(ReasonerError::Local { message:
                "fresh review requires supplied evidence without tools, settings or handoff history".into() }.into());
        }
        let mutating = !fresh_review && matches!(class,
            crate::providers::CapabilityClass::WriteTools | crate::providers::CapabilityClass::FullAgentic);
        let mut request_opts = opts.clone();
        if request_opts.handoff_path.is_none() && mutating {
            if let Some(root) = &self.handoff_root {
                request_opts.handoff_path = Some(crate::handoff::request_path(root, opts)?);
            }
        }
        let opts = &request_opts;
        // #1040 C3 — this request already finished its work without a
        // summary. Dispatching it again (a caller retry, a replayed turn)
        // would repeat the work, so return the same outcome and spawn nothing.
        // An unreadable verdict is an error here too: never dispatch on doubt.
        if mutating {
            if let Some(journal) = &opts.handoff_path {
                if let Some(verdict) = crate::handoff_outcome::recorded(journal)? {
                    info!(completed = verdict.completed, "request already completed without a summary; not dispatching it again");
                    return Err(anyhow::Error::new(verdict));
                }
            }
        }
        let mut dispatch_entries: Vec<_> = self.entries.iter().collect();
        if routing.as_ref().is_some_and(|r| r.enabled()) {
            dispatch_entries.sort_by_key(|e| if e.kind == ProviderKind::Claude { 0 } else { 1 });
        } else if selected.is_none() {
            dispatch_entries.retain(|e| !self.gateway_only.contains(&e.kind));
        }
        if let Some(profile) = selected {
            // #2802 — an explicit Claude or Codex selection (the owner's
            // Discord channel has `claude`) prefers that provider but keeps
            // the other native one as its fallback, so a quota wall does not
            // strand the turn. Strict when the turn runs inside a native
            // session (it belongs to one provider; surface_turn picks it),
            // for workflow builders and reviews, and under a model route.
            let alternative = match profile {
                ProviderKind::Claude => Some(ProviderKind::Codex),
                ProviderKind::Codex => Some(ProviderKind::Claude),
                _ => None,
            }.filter(|_| self.builder_pin.is_none()
                && !self.workflow_native_only
                && revision_authors.is_none()
                && !routing.as_ref().is_some_and(|r| r.enabled())
                && crate::native_session::CURRENT.try_with(|_| ()).is_err()
                && !crate::native_session::is_fresh_review());
            dispatch_entries.retain(|entry| entry.kind == profile
                || (Some(entry.kind) == alternative && !self.gateway_only.contains(&entry.kind)));
            dispatch_entries.sort_by_key(|entry| entry.kind != profile);
        }
        // No other turn ever reaches Yolo, in any routing mode.
        dispatch_entries.retain(|entry| entry.kind != ProviderKind::Yolo || selected == Some(ProviderKind::Yolo));
        let primary = dispatch_entries.iter().find(|e| routing.as_ref().is_none_or(|r| r.allows(e.kind))).map(|e| e.kind);
        // The PRIMARY's provider-side error is what callers must see when
        // the whole chain fails (#655 review): a trailing Local fault from a
        // misconfigured fallback would otherwise mask the rate limit and
        // defeat the #660 provider-side downcast in code-mode.
        let mut first_provider_err: Option<anyhow::Error> = None;
        let mut last_err: Option<anyhow::Error> = None;
        let mut skipped_latched = 0usize;
        let mut soonest_reset: Option<chrono::DateTime<Utc>> = None;
        let mut diagnostics = Vec::new();

        for entry in dispatch_entries {
            let name = entry.kind.name();
            if !(self.profile_enabled)(entry.kind) {
                diagnostics.push(format!("{name}: paused by the operator"));
                continue;
            }
            if routing.as_ref().is_some_and(|r| !r.allows(entry.kind)) {
                diagnostics.push(format!("{name}: excluded by selected model route"));
                continue;
            }
            // Account cooldowns belong to the model gateway. Native-login cooldowns must
            // neither block a fresh account pool nor be cleared by its success.
            let routed = routing.as_ref().is_some_and(|r| r.enabled());
            // #2401 — re-read before every gateway connection: an earlier
            // entry of this same call may have opened the breaker, and a due
            // probe is one request, not one per entry.
            if routed {
                if let RouteDecision::Direct { until } = self.breaker.decide(Utc::now()) {
                    diagnostics.push(format!("{name}: skipped (model gateway resting until {until})"));
                    continue;
                }
            }
            if opts.audit_logger.as_ref().is_some_and(|logger| logger.run_resources_required())
                && (self.workflow_native_only || entry.reasoner.defers_model_admission())
                && !workflow_route_auth(entry.kind, routed) {
                diagnostics.push(format!("{name}: selected route lacks declared workflow credentials"));
                continue;
            }
            if revision_authors.is_some_and(|authors| !authors.contains(&entry.kind)) {
                diagnostics.push(format!("{name}: reserved for independent review"));
                continue;
            }
            if !allowed_for(entry.kind, class) {
                diagnostics.push(format!("{name}: skipped ({class:?} unsupported)"));
                continue;
            }
            if let Some(until) = if routed { None } else { self.latch.latched_until(name) }
                .filter(|_| !self.latch.claim_probe(name))
            {
                skipped_latched += 1;
                soonest_reset = Some(soonest_reset.map_or(until, |s| s.min(until)));
                diagnostics.push(format!("{name}: skipped (cooldown)"));
                tracing::debug!(provider = name, %until, "provider latched; skipping");
                continue;
            }
            let mut resumed_message = match &opts.handoff_path {
                Some(path) => crate::handoff::resume_message(path, user_message)?,
                None => user_message.to_string(),
            };
            let calibrated_model = crate::triage_capture::append(entry.kind == ProviderKind::Claude && !routed, &mut resumed_message);
            let mut entry_opts = opts.clone();
            if let Some(model) = calibrated_model { entry_opts.model=Some(model); }
            let opts=&entry_opts;
            if mutating {
                let (history, branch_record) = {
                    let bound = self.review_history.lock().unwrap_or_else(|e| e.into_inner());
                    (bound.path.clone(), bound.branch.clone())
                };
                // #1037 — the branch record first: if the attempt's write then
                // fails, the provider has not run and the branch merely lists
                // one author too many, which excludes a reviewer, never admits one.
                if let Some(path) = branch_record {
                    crate::review_history::record(&path, entry.kind)?;
                }
                if let Some(path) = history {
                    crate::review_history::record(&path, entry.kind)?;
                }
                let mut authors = self.mutation_providers.lock().unwrap_or_else(|e| e.into_inner());
                if !authors.contains(&entry.kind) { authors.push(entry.kind); }
            }
            if !entry.reasoner.defers_model_admission() {
                if let Some(logger) = &opts.audit_logger { logger.model_call_admitted(name)?; }
            }
            self.note_call(name);
            let res = if transcript {
                entry.reasoner.call_transcript(opts, &resumed_message).await
            } else {
                entry.reasoner.call(opts, &resumed_message).await
            };
            // Only a call that went through the gateway says anything about
            // it; the breaker logs the open and close transitions itself.
            if routed {
                self.breaker.record(routed_outcome(&res), Utc::now());
            }
            if opts.audit_logger.as_ref().is_some_and(|logger|logger.resource_capacity_seen()) {
                return Err(ReasonerError::ResourceCapacity {provider:name.into(),message:"shared run capacity requires reconciliation before retry".into()}.into());
            }
            match res {
                Ok(text) => {
                    self.note_ok(name);
                    if Some(entry.kind) != primary {
                        info!(
                            provider = name,
                            "reasoner call served by FALLBACK provider ({} unavailable)",
                            primary.map(|p| p.name()).unwrap_or("primary")
                        );
                    }
                    if !routed { self.latch.clear(name); }
                    return Ok(text);
                }
                Err(err) => match ReasonerError::find_in(&err) {
                    Some(re) if re.is_provider_side() => {
                        let outcome = match re {
                            ReasonerError::RateLimited { .. } => "quota",
                            ReasonerError::Timeout { .. } => "timeout",
                            _ => "provider unavailable",
                        };
                        diagnostics.push(format!("{name}: attempted ({outcome})"));
                        // Timeout on an agentic/write run is "this one call
                        // ran long", not "provider down" (#655 review) —
                        // don't take unrelated triage/draft calls down with
                        // a latch; still try the rest of the chain.
                        let latchworthy = !matches!(re, ReasonerError::Timeout { .. })
                            || matches!(
                                class,
                                crate::providers::CapabilityClass::TextOnly
                                    | crate::providers::CapabilityClass::ReadTools
                            );
                        if latchworthy && !routed {
                            let until = match re {
                                ReasonerError::RateLimited {
                                    reset_at: Some(at), ..
                                } => {
                                    // Clamp even a parsed reset (#655 review
                                    // — belt to parse_reset_hint's suspenders).
                                    (*at + LIMIT_RESET_MARGIN).min(
                                        Utc::now() + max_ratelimit_latch(entry.kind) + LIMIT_RESET_MARGIN)
                                }
                                ReasonerError::RateLimited { message, .. }
                                    if crate::reasoner::is_long_window_limit(message) =>
                                {
                                    Utc::now() + default_long_limit_cooldown()
                                }
                                ReasonerError::RateLimited { .. } => {
                                    Utc::now() + default_ratelimit_cooldown()
                                }
                                _ => Utc::now() + default_unavailable_cooldown(),
                            };
                            warn!(
                                provider = name,
                                %until,
                                "provider failed provider-side ({re}); latched, trying next in chain"
                            );
                            self.latch.latch(name, until, &re.to_string());
                        } else if !latchworthy {
                            warn!(
                                provider = name,
                                "provider timed out on a long-running {class:?} call; \
                                 NOT latching (one slow call is not an outage)"
                            );
                        }
                        if first_provider_err.is_none() {
                            first_provider_err = Some(err);
                        } else {
                            last_err = Some(err);
                        }
                        continue;
                    }
                    Some(ReasonerError::Local { .. } | ReasonerError::GateTimeout { .. }) => {
                        let outcome = if matches!(ReasonerError::find_in(&err), Some(ReasonerError::GateTimeout { .. })) {
                            "CLI gate timeout"
                        } else { "local readiness failure" };
                        diagnostics.push(format!("{name}: attempted ({outcome})"));
                        // Our fault, not the provider's — a bad local config or
                        // (#954) a jammed CLI gate. Eligible for the next
                        // provider (cerebras is HTTP, ungated), never latched.
                        warn!(provider = name, "local fault ({err}); trying next");
                        if last_err.is_none() {
                            last_err = Some(err);
                        }
                        continue;
                    }
                    // CleanupUncertain: typed, and it stops the chain.
                    Some(_) => return Err(err),
                    // Untyped: the turn ended on its own content (no final
                    // text, a content-level turn.failed), a failure nothing
                    // recognised on a write-capable call, or an error from
                    // above the provider layer. Never failed over.
                    None => {
                        use crate::turn_failure::{FailureClass, TurnFailure};
                        match err.downcast_ref::<TurnFailure>().map(|failure| failure.class) {
                            // #1040 C3: a mutating call that finished its work
                            // without a summary is never dispatched again.
                            Some(FailureClass::Content) if mutating => if let Some(journal) = &opts.handoff_path {
                                match crate::handoff_outcome::settle(journal) {
                                    Ok(crate::handoff_outcome::Settlement::Completed(verdict)) => {
                                        warn!(provider = name, completed = verdict.completed,
                                            "call ended without a summary after completing operations; \
                                             recorded so the request is not dispatched again");
                                        return Err(err.context(verdict));
                                    }
                                    Ok(crate::handoff_outcome::Settlement::Uncertain { uncertain }) => {
                                        warn!(provider = name, uncertain,
                                            "call ended without a summary with uncertain operations; \
                                             they need reconciliation, no verdict recorded");
                                        return Err(err.context(format!(
                                            "{uncertain} operation(s) of this request are uncertain and need \
                                             reconciliation before it can finish")));
                                    }
                                    Ok(crate::handoff_outcome::Settlement::Nothing) => {}
                                    Err(error) => warn!(provider = name,
                                        "operation journal unreadable after a content-level ending ({error:#})"),
                                }
                            },
                            // #1069 review H1: never re-dispatched, but a run
                            // of them is an outage the table does not know.
                            Some(FailureClass::Unrecognised) if !routed => {
                                let strikes = self.latch.strike(name, unrecognised_strike_window());
                                if strikes >= UNRECOGNISED_STRIKE_LIMIT {
                                    let until = Utc::now() + default_unavailable_cooldown();
                                    warn!(provider = name, strikes, %until,
                                        "consecutive unrecognised failures; latched for the outage cooldown \
                                         (the failed calls are not re-dispatched)");
                                    self.latch.latch(name, until,
                                        &format!("{name}: {strikes} consecutive unrecognised failures"));
                                }
                            }
                            _ => {}
                        }
                        return Err(err);
                    }
                },
            }
        }

        let error = first_provider_err.or(last_err).unwrap_or_else(|| {
            anyhow::Error::new(ReasonerError::Unavailable {
                provider: "chain".into(),
                message: format!(
                    "no provider available for {class:?} call ({} latched; chain: {})",
                    skipped_latched,
                    self.entries
                        .iter()
                        .map(|e| e.kind.name())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            })
        });
        // Keep the original typed error available to retry/cooldown callers.
        // The display context contains only classifications, never prompts,
        // settings, stderr, tool arguments, or credentials.
        let reset = soonest_reset
            .map(|at| format!(", soonest cooldown reset {}", at.format("%Y-%m-%d %H:%M UTC")))
            .unwrap_or_default();
        Err(error.context(format!(
            "reasoner chain exhausted for {class:?}: {}; every backend is unavailable{reset}",
            diagnostics.join("; ")
        )))
    }
}

#[async_trait]
impl Reasoner for FallbackReasoner {
    async fn call_calibrated(&self,opts:&ReasonerOpts,user_message:&str,supplement:&str,serving_model:&str)->anyhow::Result<String>{
        crate::triage_capture::with_supplement(supplement,serving_model,self.dispatch(opts,user_message,false,None)).await
    }

    async fn call(&self, opts: &ReasonerOpts, user_message: &str) -> anyhow::Result<String> {
        self.dispatch(opts, user_message, false, None).await
    }

    /// Forwarded explicitly so the LastBlock/AllBlocks capture semantics
    /// (#446) survive the composite — the trait default would collapse
    /// transcript calls onto `call`.
    async fn call_transcript(
        &self,
        opts: &ReasonerOpts,
        user_message: &str,
    ) -> anyhow::Result<String> {
        self.dispatch(opts, user_message, true, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn workflow_builder_pin_overrides_selection_without_affecting_reviewer() {
        let dir = tempfile::tempdir().unwrap();
        let claude = Scripted::ok("claude"); let codex = Scripted::ok("codex");
        let mut builder = FallbackReasoner::for_tests(vec![(ProviderKind::Claude,claude.clone()),(ProviderKind::Codex,codex.clone())], latch_in(&dir));
        builder.builder_pin = Some(ProviderKind::Codex);
        let reviewer = FallbackReasoner::for_tests(vec![(ProviderKind::Claude,claude.clone()),(ProviderKind::Codex,codex.clone())], latch_in(&dir));
        crate::model_selection::SELECTED_PROFILE.scope(Some(ProviderKind::Claude), crate::model_router::SNAPSHOT.scope(None, async {
            assert_eq!(builder.call(&text_only_opts(), "build").await.unwrap(), "codex");
            assert_eq!(builder.lane_provider_availability(crate::providers::CapabilityClass::TextOnly).iter().map(|(p,_)|*p).collect::<Vec<_>>(),vec![ProviderKind::Codex]);
            assert_eq!(crate::model_selection::current().unwrap(), Some(ProviderKind::Claude));
            assert_eq!(reviewer.call(&text_only_opts(), "review").await.unwrap(), "claude");
        })).await;
        assert_eq!(codex.count(),1); assert_eq!(claude.count(),1);
    }

    #[tokio::test]
    async fn workflow_builder_pin_never_falls_back_on_failure_or_pause() {
        for paused in [false,true] {
            let dir = tempfile::tempdir().unwrap();
            let claude = Scripted::ok("must not be used");
            let codex = Scripted::err(|| anyhow::Error::new(ReasonerError::Unavailable {provider:"codex".into(),message:"fixture unavailable".into()}));
            let mut builder = FallbackReasoner::for_tests(vec![(ProviderKind::Claude,claude.clone()),(ProviderKind::Codex,codex.clone())], latch_in(&dir));
            builder.builder_pin = Some(ProviderKind::Codex);
            if paused { builder.profile_enabled = |kind|kind != ProviderKind::Codex; }
            let result = crate::model_selection::SELECTED_PROFILE.scope(None, crate::model_router::SNAPSHOT.scope(None,
                builder.call(&text_only_opts(), "build"))).await;
            assert!(result.is_err(), "pinned builder silently used fallback");
            assert_eq!(claude.count(),0); assert_eq!(codex.count(),usize::from(!paused));
        }
    }

    #[tokio::test]
    async fn unscoped_dispatch_keeps_route_and_model_on_one_selection_snapshot() {
        if std::env::var_os("FALLBACK_SNAPSHOT_CHILD").is_none() {
            let dir = tempfile::tempdir().unwrap();
            let selection = dir.path().join("selection.json");
            let router = dir.path().join("router.json");
            std::fs::write(&router, crate::model_router::tests::fixture().to_string()).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "fallback::tests::unscoped_dispatch_keeps_route_and_model_on_one_selection_snapshot", "--nocapture"])
                .env("FALLBACK_SNAPSHOT_CHILD", "1")
                .env("AUGMENTAGENT_MODEL_SELECTION_CONFIG", selection)
                .env("AUGMENTAGENT_MODEL_ROUTER_CONFIG", router)
                .output().unwrap();
            assert!(output.status.success(), "{}\n{}",
                String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = crate::model_selection::SelectionStore::new(
            crate::model_selection::config_path());
        store.set(None, Some(ProviderKind::Qwen)).unwrap();
        let qwen = Scripted::ok("qwen answer");
        let codex = Scripted::ok("codex answer");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Qwen, qwen.clone()),
            (ProviderKind::Codex, codex.clone()),
        ], latch_in(&dir));
        let answer = AFTER_ROUTE_SELECTION.scope(Arc::new(move || {
            store.set(None, Some(ProviderKind::Codex)).unwrap();
        }), chain.call(&text_only_opts(), "synthetic request")).await.unwrap();
        assert_eq!(answer, "qwen answer");
        assert_eq!(qwen.count(), 1);
        assert_eq!(codex.count(), 0);
    }

    #[tokio::test]
    async fn explicit_runpod_selection_uses_only_the_selected_harness_entry() {
        let dir = tempfile::tempdir().unwrap();
        let claude = Scripted::ok("wrong provider");
        let qwen = Scripted::ok("qwen answer");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, claude.clone()),
            (ProviderKind::Qwen, qwen.clone()),
        ], latch_in(&dir));
        let mut config = crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
        config.mode = "qwen".into();
        let answer = crate::model_selection::SELECTED_PROFILE.scope(Some(ProviderKind::Qwen),
            crate::model_router::SNAPSHOT.scope(Some(config),
                chain.dispatch_snapshot(&text_only_opts(), "question", false, None))).await.unwrap();
        assert_eq!(answer, "qwen answer");
        assert_eq!(claude.count(), 0);
        assert_eq!(qwen.count(), 1);
    }

    #[tokio::test]
    async fn selected_runpod_failure_never_silently_falls_back_to_codex() {
        let dir = tempfile::tempdir().unwrap();
        let qwen = Scripted::err(|| anyhow::Error::new(ReasonerError::Unavailable {
            provider: "qwen".into(),
            message: "synthetic upstream failure".into(),
        }));
        let codex = Scripted::ok("wrong provider");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Qwen, qwen.clone()),
            (ProviderKind::Codex, codex.clone()),
        ], latch_in(&dir));
        let mut config = crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
        config.mode = "qwen".into();
        let result = crate::model_selection::SELECTED_PROFILE.scope(Some(ProviderKind::Qwen),
            crate::model_router::SNAPSHOT.scope(Some(config),
                chain.dispatch_snapshot(&text_only_opts(), "question", false, None))).await;
        assert!(result.is_err());
        assert_eq!(qwen.count(), 1);
        assert_eq!(codex.count(), 0);
        assert_eq!(chain.usage(), vec![("qwen", 1, 0)]);
    }

    #[tokio::test]
    async fn paused_persisted_runpod_selection_never_reaches_inference_or_fallback() {
        for profile in [ProviderKind::Qwen, ProviderKind::Glm] {
            let dir = tempfile::tempdir().unwrap();
            let paused = Scripted::ok("paused model was called");
            let codex = Scripted::ok("silent fallback");
            let mut chain = FallbackReasoner::for_tests(vec![
                (profile, paused.clone()),
                (ProviderKind::Codex, codex.clone()),
            ], latch_in(&dir));
            chain.profile_enabled = |kind| !matches!(kind, ProviderKind::Qwen | ProviderKind::Glm);
            let mut config = crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
            config.mode = profile.name().into();
            let result = crate::model_selection::SELECTED_PROFILE.scope(Some(profile),
                crate::model_router::SNAPSHOT.scope(Some(config), async {
                    assert_eq!(chain.lane_availability(crate::providers::CapabilityClass::TextOnly),
                        LaneAvailability::NoEligibleProvider);
                    chain.dispatch_snapshot(&text_only_opts(), "question", false, None).await
                })).await;
            assert!(result.is_err(), "paused {profile:?} selection must fail before inference");
            assert_eq!(paused.count(), 0);
            assert_eq!(codex.count(), 0);
            assert_eq!(chain.calls(), 0);
        }
    }

    // ---- #2213: Yolo is dispatched only when it is the selected profile ----

    fn router_snapshots() -> Vec<Option<crate::model_router::RouterConfig>> {
        let mut enabled = crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
        enabled.mode = "auto".into();
        vec![None, Some(enabled)]
    }

    #[tokio::test]
    async fn yolo_is_never_a_fallback_for_another_provider() {
        for snapshot in router_snapshots() {
            let dir = tempfile::tempdir().unwrap();
            let claude = Scripted::err(|| ReasonerError::Timeout { provider: "claude".into(), secs: 1 }.into());
            let yolo = Scripted::ok("yolo answered");
            let codex = Scripted::ok("codex answered");
            let chain = FallbackReasoner::for_tests(vec![
                (ProviderKind::Claude, claude.clone()),
                (ProviderKind::Yolo, yolo.clone()),
                (ProviderKind::Codex, codex.clone()),
            ], latch_in(&dir));
            let routed = snapshot.is_some();
            let answer = crate::model_selection::SELECTED_PROFILE.scope(None,
                crate::model_router::SNAPSHOT.scope(snapshot,
                    chain.dispatch_snapshot(&text_only_opts(), "question", false, None))).await;
            assert_eq!(answer.unwrap(), "codex answered", "routed={routed}");
            assert_eq!(claude.count(), 1, "routed={routed}");
            assert_eq!(yolo.count(), 0, "a failed Claude turn must never be answered by Yolo (routed={routed})");
        }
    }

    #[tokio::test]
    async fn a_yolo_turn_runs_only_yolo_and_ignores_the_model_gateway() {
        for snapshot in router_snapshots() {
            let dir = tempfile::tempdir().unwrap();
            let claude = Scripted::ok("claude answered");
            let yolo = Scripted::ok("yolo answered");
            let chain = FallbackReasoner::for_tests(vec![
                (ProviderKind::Claude, claude.clone()),
                (ProviderKind::Yolo, yolo.clone()),
            ], latch_in(&dir));
            let routed = snapshot.is_some();
            // The gateway's mode does not list yolo; a yolo turn is not routed.
            let answer = crate::model_selection::SELECTED_PROFILE.scope(Some(ProviderKind::Yolo),
                crate::model_router::SNAPSHOT.scope(snapshot,
                    chain.dispatch_snapshot(&text_only_opts(), "question", false, None))).await;
            assert_eq!(answer.unwrap(), "yolo answered", "routed={routed}");
            assert_eq!((claude.count(), yolo.count()), (0, 1), "routed={routed}");
        }
    }

    #[tokio::test]
    async fn a_failed_or_paused_yolo_turn_is_never_answered_by_another_model() {
        let dir = tempfile::tempdir().unwrap();
        let claude = Scripted::ok("claude answered");
        let yolo = Scripted::err(|| ReasonerError::Timeout { provider: "yolo".into(), secs: 1 }.into());
        let mut chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Yolo, yolo.clone()),
            (ProviderKind::Claude, claude.clone()),
        ], latch_in(&dir));
        let failed = crate::model_selection::SELECTED_PROFILE.scope(Some(ProviderKind::Yolo),
            crate::model_router::without_router(
                chain.dispatch_snapshot(&text_only_opts(), "question", false, None))).await;
        assert!(failed.is_err());
        assert_eq!((yolo.count(), claude.count()), (1, 0));
        chain.profile_enabled = |kind| kind != ProviderKind::Yolo;
        let paused = crate::model_selection::SELECTED_PROFILE.scope(Some(ProviderKind::Yolo),
            crate::model_router::without_router(
                chain.dispatch_snapshot(&text_only_opts(), "question", false, None))).await;
        assert!(paused.unwrap_err().to_string().contains("paused by the operator"));
        assert_eq!((yolo.count(), claude.count()), (1, 0));
    }

    #[test]
    fn yolo_is_never_a_chain_member_reviewer_or_long_latched() {
        assert!(native_ineligible_reason(ProviderKind::Yolo).is_some());
        assert!(workflow_native_ineligible_reason(ProviderKind::Yolo).is_some());
        assert!(gateway_ineligible_reason(ProviderKind::Yolo).is_some());
        assert_eq!(max_ratelimit_latch(ProviderKind::Yolo), chrono::Duration::hours(1));
    }

    // ---- #828: single-provider pinning for the independent review ----

    #[tokio::test]
    async fn review_history_cannot_bind_after_dispatch_admission_even_without_provider_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let mut fb = FallbackReasoner::for_tests(vec![], latch_in(&dir));
        fb.handoff_root = Some(dir.path().join("private/handoffs"));
        assert!(fb.call(&text_only_opts(), "synthetic request").await.is_err());
        assert_eq!(fb.calls(), 0);
        assert!(fb.track_review_history(dir.path(), "synthetic-late-binding", false).is_err(),
            "admission must seal history before provider selection or execution");
    }

    #[test]
    fn concurrent_binding_either_precedes_dispatch_or_is_refused() {
        for _ in 0..32 {
            let dir = tempfile::tempdir().unwrap();
            let primary = Scripted::ok("synthetic change");
            let mut fb = FallbackReasoner::for_tests(vec![
                (ProviderKind::Claude, primary as Arc<dyn Reasoner>),
            ], latch_in(&dir));
            fb.handoff_root = Some(dir.path().join("private/handoffs"));
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let dispatch = scope.spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                    let mut opts = text_only_opts();
                    opts.allowed_tools = vec!["Write".into()];
                    barrier.wait();
                    runtime.block_on(fb.call(&opts, "synthetic mutation")).unwrap();
                });
                barrier.wait();
                let bound = fb.track_review_history(dir.path(), "synthetic-racing-bind", false);
                dispatch.join().unwrap();
                if bound.is_ok() {
                    assert_eq!(fb.review_authors().unwrap(), Some(vec![ProviderKind::Claude]));
                } else {
                    assert!(fb.review_authors().unwrap().is_none());
                }
            });
        }
    }

    #[tokio::test]
    async fn revisions_keep_original_builder_after_primary_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let primary = Scripted::ok("primary must remain independent");
        let builder = Scripted::ok("revision");
        let mut fb = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, primary.clone() as Arc<dyn Reasoner>),
            (ProviderKind::Codex, builder.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        fb.handoff_root = Some(dir.path().join("private/handoffs"));
        fb.track_review_history(dir.path(), "synthetic-revision", false).unwrap();
        let path = fb.review_history.lock().unwrap().path.clone().unwrap();
        crate::review_history::record(&path, ProviderKind::Codex).unwrap();
        let mut opts = text_only_opts();
        opts.allowed_tools = vec!["Write".into()];
        assert_eq!(fb.call_revision(&opts, "repair regression").await.unwrap(), "revision");
        assert_eq!(primary.count(), 0);
        assert_eq!(builder.count(), 1);
        assert_eq!(fb.review_authors().unwrap(), Some(vec![ProviderKind::Codex]));
    }

    #[tokio::test]
    async fn revision_builder_failure_never_dispatches_independent_provider() {
        let dir = tempfile::tempdir().unwrap();
        let reviewer = Scripted::ok("must remain independent");
        let builder = Scripted::err(rate_limited);
        let mut fb = FallbackReasoner::for_tests(vec![
            (ProviderKind::Codex, builder.clone() as Arc<dyn Reasoner>),
            (ProviderKind::Claude, reviewer.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        fb.handoff_root = Some(dir.path().join("private/handoffs"));
        fb.track_review_history(dir.path(), "synthetic-unavailable-builder", false).unwrap();
        let path = fb.review_history.lock().unwrap().path.clone().unwrap();
        crate::review_history::record(&path, ProviderKind::Codex).unwrap();
        let mut opts = text_only_opts();
        opts.allowed_tools = vec!["Write".into()];
        assert!(fb.call_revision(&opts, "repair").await.is_err());
        assert!(fb.call_revision(&opts, "retry while latched").await.is_err());
        assert_eq!(builder.count(), 1);
        assert_eq!(reviewer.count(), 0);
        assert_eq!(fb.review_authors().unwrap(), Some(vec![ProviderKind::Codex]));
    }

    #[tokio::test]
    async fn revision_refuses_unknown_or_empty_authorship() {
        let dir = tempfile::tempdir().unwrap();
        let primary = Scripted::ok("must not run");
        let mut fb = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, primary.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        fb.handoff_root = Some(dir.path().join("private/handoffs"));
        assert!(fb.call_revision(&text_only_opts(), "repair").await.is_err());
        fb.track_review_history(dir.path(), "synthetic-empty", false).unwrap();
        assert!(fb.call_revision(&text_only_opts(), "repair").await.is_err());
        assert_eq!(primary.count(), 0);
    }

    #[tokio::test]
    async fn durable_authorship_is_required_before_a_bound_builder_runs() {
        let dir = tempfile::tempdir().unwrap();
        let primary = Scripted::ok("synthetic change");
        let mut fb = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, primary.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        fb.handoff_root = Some(dir.path().join("private/handoffs"));
        fb.track_review_history(dir.path(), "synthetic-branch", false).unwrap();
        let mut opts = text_only_opts();
        opts.allowed_tools = vec!["Write".into()];
        fb.call(&opts, "synthetic build").await.unwrap();
        assert_eq!(fb.review_authors().unwrap(), Some(vec![ProviderKind::Claude]));
        let mut resumed = FallbackReasoner::for_tests(vec![], latch_in(&dir));
        resumed.handoff_root = fb.handoff_root.clone();
        resumed.track_review_history(dir.path(), "synthetic-branch", true).unwrap();
        assert_eq!(resumed.review_authors().unwrap(), Some(vec![ProviderKind::Claude]));
        let path = fb.review_history.lock().unwrap().path.clone().unwrap();
        std::fs::write(&path, b"invalid").unwrap();
        assert!(fb.call(&opts, "synthetic revision").await.is_err());
        assert_eq!(primary.count(), 1, "no provider runs without durable attribution");
        assert_eq!(fb.calls(), 1);
    }

    /// #1037 C4 — history `[claude, codex]` on a branch, then a fresh attempt
    /// that only Codex builds. Its own review must see Codex alone (so Claude
    /// can review it); a resume before the push lands must still see both
    /// (the old content may still be on the remote); and once the push has
    /// superseded the branch, a resume sees Codex alone and Claude is eligible
    /// again. Before this, the stale pair disqualified every reviewer forever.
    #[tokio::test]
    async fn a_superseded_branch_drops_the_authors_of_the_work_it_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let handoffs = dir.path().join("private/handoffs");
        let mut opts = text_only_opts();
        opts.allowed_tools = vec!["Write".into()];

        // Earlier attempt: Claude timed out mid-build, Codex finished.
        let claude_timeout = Scripted::err(|| anyhow::Error::new(ReasonerError::Timeout {
            provider: "claude".into(),
            secs: 1,
        }));
        let mut earlier = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, claude_timeout as Arc<dyn Reasoner>),
            (ProviderKind::Codex, Scripted::ok("built") as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        earlier.handoff_root = Some(handoffs.clone());
        earlier.track_review_history(dir.path(), "synthetic-superseded", false).unwrap();
        earlier.call(&opts, "synthetic build").await.unwrap();
        earlier.supersede_review_history().unwrap();
        let resume = |label: &str| {
            let mut r = FallbackReasoner::for_tests(vec![], latch_in(&dir));
            r.handoff_root = Some(handoffs.clone());
            r.track_review_history(dir.path(), "synthetic-superseded", true)
                .unwrap_or_else(|e| panic!("{label}: {e:#}"));
            r.review_authors().unwrap()
        };
        assert_eq!(resume("published earlier attempt"),
            Some(vec![ProviderKind::Claude, ProviderKind::Codex]));

        // A fresh attempt on the same branch, built by Codex alone.
        let mut fresh = FallbackReasoner::for_tests(vec![
            (ProviderKind::Codex, Scripted::ok("rebuilt") as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        fresh.handoff_root = Some(handoffs.clone());
        fresh.track_review_history(dir.path(), "synthetic-superseded", false).unwrap();
        fresh.call(&opts, "synthetic rebuild from main").await.unwrap();
        assert_eq!(fresh.review_authors().unwrap(), Some(vec![ProviderKind::Codex]),
            "the attempt's own review judges work only Codex wrote");
        assert_eq!(resume("before the push lands"),
            Some(vec![ProviderKind::Claude, ProviderKind::Codex]),
            "unpublished: the remote may still hold the old work, so fail closed");

        fresh.supersede_review_history().unwrap();
        assert_eq!(resume("after the push superseded the branch"), Some(vec![ProviderKind::Codex]),
            "published: the stale Claude attribution is gone and Claude may review");
        assert_eq!(fresh.review_authors().unwrap(), Some(vec![ProviderKind::Codex]));

        // Only a fresh attempt replaces anything; a resumed draft never does.
        let mut resumed = FallbackReasoner::for_tests(vec![], latch_in(&dir));
        resumed.handoff_root = Some(handoffs);
        resumed.track_review_history(dir.path(), "synthetic-superseded", true).unwrap();
        assert!(resumed.supersede_review_history().is_err(),
            "a resume appends to the branch it found; it never replaces its authors");
    }

    #[tokio::test]
    async fn review_exclusions_include_failed_mutating_attempts_but_not_text_calls() {
        let dir = tempfile::tempdir().unwrap();
        let primary = Scripted::err(|| anyhow::anyhow!("synthetic interrupted build"));
        let fb = FallbackReasoner::for_tests(
            vec![(ProviderKind::Claude, primary as Arc<dyn Reasoner>)], latch_in(&dir));
        let mut opts = text_only_opts();
        let _ = fb.call(&opts, "synthetic scope").await;
        assert!(fb.mutation_providers().is_empty());
        opts.allowed_tools = vec!["Write".into()];
        let _ = fb.call(&opts, "synthetic build").await;
        assert_eq!(fb.mutation_providers(), vec![ProviderKind::Claude]);
        let _ = fb.call_transcript(&opts, "synthetic revision").await;
        assert_eq!(fb.mutation_providers(), vec![ProviderKind::Claude]);
    }

    #[tokio::test]
    async fn excluded_or_latched_providers_are_not_recorded_as_builders() {
        let dir = tempfile::tempdir().unwrap();
        let primary = Scripted::err(rate_limited);
        let fb = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, primary as Arc<dyn Reasoner>),
            (ProviderKind::Gemini, Scripted::ok("scope") as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        fb.call(&text_only_opts(), "synthetic scope").await.unwrap();
        let mut opts = text_only_opts();
        opts.allowed_tools = vec!["Write".into()];
        assert!(fb.call(&opts, "synthetic build").await.is_err());
        assert!(fb.mutation_providers().is_empty());
    }

    #[tokio::test]
    async fn cancellation_preserves_mutating_provider_attribution() {
        struct InterruptedBuilder(Arc<tokio::sync::Notify>);
        #[async_trait]
        impl Reasoner for InterruptedBuilder {
            async fn call(&self, _: &ReasonerOpts, _: &str) -> anyhow::Result<String> {
                self.0.notify_one();
                std::future::pending().await
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let fb = Arc::new(FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, Arc::new(InterruptedBuilder(started.clone())) as Arc<dyn Reasoner>),
        ], latch_in(&dir)));
        let builder = fb.clone();
        let task = tokio::spawn(async move {
            let mut opts = text_only_opts();
            opts.allowed_tools = vec!["Bash(cargo *)".into()];
            builder.call(&opts, "synthetic build").await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()).await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(fb.mutation_providers(), vec![ProviderKind::Claude]);
    }

    // #803 — the loop reads this per attempt for its resource accounting.
    #[tokio::test]
    async fn usage_counts_calls_and_successes_per_provider() {
        let dir = tempfile::tempdir().unwrap();
        let a = Scripted::ok("answer");
        let fb = FallbackReasoner::for_tests(
            vec![(ProviderKind::Claude, a.clone() as Arc<dyn Reasoner>)],
            latch_in(&dir),
        );
        assert_eq!(fb.calls(), 0);
        assert_eq!(fb.usage_summary(), "");
        let opts = text_only_opts();
        fb.call(&opts, "hi").await.unwrap();
        fb.call(&opts, "again").await.unwrap();
        assert_eq!(fb.calls(), 2, "two calls attempted");
        assert_eq!(fb.usage(), vec![("claude", 2, 2)], "(provider, attempted, served)");
        assert_eq!(fb.usage_summary(), "claude 2/2");
        // A provider that errors counts an attempt and no serve.
        let dir2 = tempfile::tempdir().unwrap();
        let bad = Scripted::err(|| anyhow::anyhow!("boom"));
        let fb2 = FallbackReasoner::for_tests(
            vec![(ProviderKind::Claude, bad.clone() as Arc<dyn Reasoner>)],
            latch_in(&dir2),
        );
        let _ = fb2.call(&opts, "hi").await;
        assert_eq!(fb2.usage(), vec![("claude", 1, 0)]);
        assert_eq!(fb2.usage_summary(), "claude 0/1");
    }

    #[test]
    fn build_pinned_yields_exactly_that_provider() {
        let r = build_pinned(ProviderKind::Claude).expect("claude is always eligible");
        assert_eq!(
            r.provider_names(),
            vec!["claude"],
            "a pinned reasoner must carry one provider and no chain behind it"
        );
    }

    #[test]
    fn build_pinned_fails_closed_when_the_provider_is_ineligible() {
        // The whole point of the independent review is that the reviewer is
        // not the author. If codex cannot be built, the caller must be able
        // to SEE that — a silent fall back to claude would mean Claude
        // reviewing Claude while the PR claims an independent approval.
        let _g = env_guard();
        let prev = std::env::var("CODEX_CLI").ok();
        std::env::set_var("CODEX_CLI", "/nonexistent/codex-binary-for-test");
        let got = build_pinned(ProviderKind::Codex);
        match prev {
            Some(v) => std::env::set_var("CODEX_CLI", v),
            None => std::env::remove_var("CODEX_CLI"),
        }
        assert!(
            got.is_none(),
            "an uninstalled provider must yield None, never a substitute"
        );
    }

    /// Serialises the env-mutating tests in this module (#709).
    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Scripted provider double: returns a canned result and counts calls.
    struct Scripted {
        result: Box<dyn Fn() -> anyhow::Result<String> + Send + Sync>,
        calls: AtomicUsize,
        transcript_calls: AtomicUsize,
    }

    impl Scripted {
        fn ok(text: &'static str) -> Arc<Self> {
            Arc::new(Self {
                result: Box::new(move || Ok(text.to_string())),
                calls: AtomicUsize::new(0),
                transcript_calls: AtomicUsize::new(0),
            })
        }
        fn err(mk: impl Fn() -> anyhow::Error + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Self {
                result: Box::new(move || Err(mk())),
                calls: AtomicUsize::new(0),
                transcript_calls: AtomicUsize::new(0),
            })
        }
        fn count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Reasoner for Scripted {
        async fn call(&self, _opts: &ReasonerOpts, _msg: &str) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            (self.result)()
        }
        async fn call_transcript(
            &self,
            _opts: &ReasonerOpts,
            _msg: &str,
        ) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.transcript_calls.fetch_add(1, Ordering::SeqCst);
            (self.result)()
        }
    }

    fn text_only_opts() -> ReasonerOpts {
        ReasonerOpts {
            system_prompt: "s".into(),
            model: Some("claude-opus-4-8".into()),
            allowed_tools: vec![],
            add_dirs: vec![],
            permission_mode: "default".into(),
            cwd: None,
            env: vec![],
            settings_json: None,
            restrict_env: false,
            audit_logger: None,
            audit_notifier: None,
            session_id: None,
            handoff_path: None,
        }
    }

    fn rate_limited() -> anyhow::Error {
        anyhow::Error::new(ReasonerError::RateLimited {
            provider: "claude".into(),
            message: "You've hit your session limit · resets 9:30am".into(),
            reset_at: None,
        })
    }

    fn latch_in(dir: &tempfile::TempDir) -> CooldownLatch {
        CooldownLatch::at(dir.path().join("cooldowns.json"))
    }

    #[tokio::test]
    async fn workflow_audit_overrides_presets_and_drains_actual_provider_writes() {
        struct AuditedProvider;
        #[async_trait]
        impl Reasoner for AuditedProvider {
            async fn call(&self, opts: &ReasonerOpts, _: &str) -> anyhow::Result<String> {
                let logger = opts.audit_logger.clone().expect("injected workflow audit");
                let ticket = logger.begin_write()?;
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    let record = crate::tool_audit::build_audit_record(ProviderKind::Claude,
                        "synthetic-time".into(), "actual-claude-session".into(), "Read".into(),
                        serde_json::json!({"file_path":"synthetic.txt"}), "synthetic", false);
                    logger.record(&record).await;
                    ticket.complete();
                });
                Ok("completed".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("logs")).unwrap();
        std::fs::create_dir(dir.path().join("anchors")).unwrap();
        let logger = Arc::new(crate::tool_audit::AuditLogger::protected(dir.path().join("logs/workflow.log"),
            dir.path().join("anchors/workflow.json"), &[]).unwrap());
        let fallback = FallbackReasoner::for_tests(vec![(ProviderKind::Claude, Arc::new(AuditedProvider))], latch_in(&dir));
        fallback.set_workflow_audit(logger.clone()).unwrap();
        crate::model_router::native_reviewer_scope(ProviderKind::Claude,
            fallback.call(&text_only_opts(), "synthetic")).await.unwrap();
        let rows = std::fs::read_to_string(logger.path()).unwrap();
        assert!(rows.lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|row| row.get("provider").and_then(|v|v.as_str()) == Some("claude")
                && row.get("session_id").and_then(|v|v.as_str()) == Some("actual-claude-session")));
        logger.protected_health().unwrap();
    }

    #[tokio::test]
    async fn required_native_review_uses_declared_credential_without_host_login() {
        if std::env::var_os("AUTOSHIP_DECLARED_AUTH_FIXTURE").is_none() {
            let home=tempfile::tempdir().unwrap();
            let auth=home.path().join("service-auth.json");
            std::fs::write(&auth,r#"{"tokens":{"access_token":"synthetic-access","refresh_token":"synthetic-refresh","id_token":"synthetic-id"}}"#).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth,std::fs::Permissions::from_mode(0o600)).unwrap();
            let executable=home.path().join("codex");
            augmentagent_test_support::write_executable(&executable,b"#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&executable,std::fs::Permissions::from_mode(0o700)).unwrap();
            let guest=home.path().join("guest");std::fs::create_dir(&guest).unwrap();
            std::fs::set_permissions(&guest,std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(guest.join("companion"),b"companion fixture").unwrap();
            use sha2::{Digest,Sha256};
            let digest=format!("{:x}",Sha256::digest(std::fs::read(&executable).unwrap()));
            let companion=format!("{:x}",Sha256::digest(b"companion fixture"));
            let manifest=guest.join("manifest.json");
            std::fs::write(&manifest,serde_json::json!({"version":1,"files":[{"path":"companion","sha256":companion}],
                "native_companions":{digest:[{"name":"codex-code-mode-host","path":"companion","sha256":companion}]}}).to_string()).unwrap();
            std::fs::set_permissions(&manifest,std::fs::Permissions::from_mode(0o600)).unwrap();
            let policy=home.path().join("policy.json");
            std::fs::write(&policy,serde_json::to_vec(&serde_json::json!({"version":1,"runtime_config":"/declared/runtime.json","guest_runtime":guest,"state_root":"/declared/state","memory_mb":1024,"max_state_bytes":8589934592u64,"max_sessions":16,
                "providers":{"codex":{"gateway":{},"auth_file":auth,"auth_relative":".codex/auth.json","environment":[]}}})).unwrap()).unwrap();
            std::fs::set_permissions(&policy,std::fs::Permissions::from_mode(0o600)).unwrap();
            let status=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","fallback::tests::required_native_review_uses_declared_credential_without_host_login","--nocapture"])
                .env_clear().env("PATH","/usr/bin:/bin").env("HOME",home.path())
                .env("XDG_STATE_HOME",home.path().join("state")).env("CODEX_CLI",executable)
                .env("AUGMENTAGENT_NATIVE_VM_POLICY",policy).env("AUTOSHIP_DECLARED_AUTH_FIXTURE","1")
                .status().unwrap();
            assert!(status.success());return;
        }
        assert!(!crate::codex::codex_auth_available());
        assert!(build_pinned(ProviderKind::Codex).is_none());
        assert!(build_workflow_pinned(ProviderKind::Codex).is_some());
        let temp=tempfile::Builder::new().prefix("native-auth-fixture-").tempdir_in("/tmp").unwrap();
        let logs=temp.path().join("logs");let anchors=temp.path().join("anchors");
        std::fs::create_dir(&logs).unwrap();std::fs::create_dir(&anchors).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for path in [&logs,&anchors] {std::fs::set_permissions(path,std::fs::Permissions::from_mode(0o700)).unwrap();}
        let logger=Arc::new(crate::tool_audit::AuditLogger::protected(logs.join("audit"),anchors.join("anchor"),&[]).unwrap());
        logger.require_run_resources().unwrap();
        let scripted=Scripted::ok("supplied-evidence fixture");
        let mut chain=FallbackReasoner::for_tests(vec![(ProviderKind::Codex,scripted.clone())],latch_in(&temp));
        chain.workflow_native_only=true;
        let mut opts=text_only_opts();opts.audit_logger=Some(logger.clone());
        chain.set_workflow_audit(logger.clone()).unwrap();
        let routed=crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
        crate::model_router::SNAPSHOT.scope(Some(routed), async {
            assert!(matches!(chain.lane_availability(crate::providers::CapabilityClass::TextOnly), LaneAvailability::NoEligibleProvider));
            assert!(chain.call(&opts,"must not dispatch routed call").await.is_err());
            assert_eq!(scripted.count(),0,"native credentials cannot authorize the selected router route");
        }).await;
        let result=crate::model_router::native_reviewer_scope(ProviderKind::Codex,chain.call(&opts,"candidate")).await.unwrap();
        assert_eq!(result,"supplied-evidence fixture");
        assert_eq!(scripted.count(),1);
        let executable=std::path::PathBuf::from(std::env::var_os("CODEX_CLI").unwrap());
        let original=std::fs::read(&executable).unwrap();
        augmentagent_test_support::write_executable(&executable,b"#!/bin/sh\n# updated executable\nexit 0\n").unwrap();
        assert!(build_workflow_pinned(ProviderKind::Codex).is_none());
        assert_eq!(workflow_native_ineligible_reason(ProviderKind::Codex).as_deref(),Some("native-provider:codex:provider-runtime-companion-missing"));
        assert!(crate::model_router::native_reviewer_scope(ProviderKind::Codex,chain.call(&opts,"stale runtime must not dispatch")).await.is_err());
        assert_eq!(scripted.count(),1,"a binary update cannot spend another call against a stale runtime");
        std::fs::write(executable,original).unwrap();
        // Recheck the credential at dispatch, even for an already-built chain.
        let policy:serde_json::Value=serde_json::from_slice(&std::fs::read(std::env::var_os("AUGMENTAGENT_NATIVE_VM_POLICY").unwrap()).unwrap()).unwrap();
        let auth=policy["providers"]["codex"]["auth_file"].as_str().unwrap();
        let expired_fixture = ["e30", "eyJleHAiOjF9", "signature"].join(".");
        std::fs::write(auth,serde_json::json!({"tokens":{"access_token":expired_fixture,
            "refresh_token":"synthetic-refresh","id_token":"synthetic-id"}}).to_string()).unwrap();
        assert!(build_workflow_pinned(ProviderKind::Codex).is_none());
        assert_eq!(workflow_native_ineligible_reason(ProviderKind::Codex).as_deref(),Some("native-provider:codex:credential-expired"));
        assert!(crate::model_router::native_reviewer_scope(ProviderKind::Codex,chain.call(&opts,"expired credential must not dispatch")).await.is_err());
        assert_eq!(scripted.count(),1,"expired credentials cannot spend another model call");
        opts.audit_logger=None;
        chain.workflow_native_only=false;
        *chain.workflow_audit.lock().unwrap()=None;
        assert!(crate::model_router::native_reviewer_scope(ProviderKind::Codex,chain.call(&opts,"candidate")).await.is_err());
        assert_eq!(scripted.count(),1,"interactive native eligibility must not borrow service credentials");
    }

    #[tokio::test]
    async fn restricted_fresh_review_never_inherits_mutation_journal() {
        // Run the scripted dispatch in an authless child even on logged-in
        // developer hosts. Never mutate HOME/auth vars in the shared test process.
        if std::env::var_os("AUTOSHIP_AUTHLESS_REVIEW_FIXTURE").is_none() {
            let home = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "fallback::tests::restricted_fresh_review_never_inherits_mutation_journal", "--nocapture"])
                .env_clear().env("PATH", "/usr/bin:/bin")
                .env("HOME", home.path()).env("CODEX_HOME", home.path().join("codex"))
                .env("XDG_STATE_HOME", home.path().join("state"))
                .env("AUTOSHIP_AUTHLESS_REVIEW_FIXTURE", "1")
                .status().unwrap();
            assert!(status.success());
            return;
        }
        assert!(!crate::codex::codex_auth_available());
        struct SuppliedEvidence;
        #[async_trait]
        impl Reasoner for SuppliedEvidence {
            async fn call(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
                assert!(opts.restrict_env);
                assert!(opts.allowed_tools.is_empty());
                assert!(opts.handoff_path.is_none(), "environment restriction injected old history");
                assert_eq!(message, "supplied candidate");
                Ok("review completed".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut fallback = FallbackReasoner::for_tests(
            vec![(ProviderKind::Codex, Arc::new(SuppliedEvidence))], latch_in(&dir));
        fallback.handoff_root = Some(dir.path().join("handoffs"));
        let mut opts = text_only_opts();
        opts.restrict_env = true;
        let output = crate::native_session::FRESH_REVIEW.scope(true,
            crate::model_selection::SELECTED_PROFILE.scope(None,
                crate::model_router::without_router(
                    fallback.dispatch_snapshot(&opts, "supplied candidate", false, None)))).await.unwrap();
        assert_eq!(output, "review completed");
        assert!(!dir.path().join("handoffs").exists());
        assert!(fallback.mutation_providers().is_empty());
        opts.allowed_tools = vec!["Write".into()];
        assert!(crate::native_session::FRESH_REVIEW.scope(true,
            crate::model_selection::SELECTED_PROFILE.scope(None,
                crate::model_router::without_router(
                    fallback.dispatch_snapshot(&opts, "supplied candidate", false, None)))).await.is_err());
        assert_eq!(fallback.calls(), 1, "invalid fresh-review capability never dispatches");
        assert!(latch_in(&dir).latched_until("codex").is_none());
    }

    #[tokio::test]
    async fn fallback_receives_primary_receipts_and_same_journal() {
        struct CheckpointProvider { primary: bool, expected: std::path::PathBuf }
        #[async_trait]
        impl Reasoner for CheckpointProvider {
            async fn call(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
                assert_eq!(opts.handoff_path.as_ref(), Some(&self.expected));
                if self.primary {
                    use std::io::Write;
                    use std::os::unix::fs::OpenOptionsExt;
                    assert_eq!(message, "synthetic request");
                    let mut file = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600)
                        .open(&self.expected)?;
                    file.write_all(serde_json::to_string(&serde_json::json!({"version":1,"operations":[
                        {"tool":"mcp__fixture__create","arguments":{},"status":"completed","result":"synthetic-42"}
                    ]}))?.as_bytes())?;
                    return Err(rate_limited());
                }
                assert!(message.starts_with("synthetic request"));
                assert!(message.contains("synthetic-42"));
                assert!(message.contains("Do not repeat"));
                Ok("resumed with known progress".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("operations.json");
        let mut opts = text_only_opts();
        // Exercise checkpoint propagation independently of capability selection.
        // Production-shaped routing has its own regression.
        opts.handoff_path = Some(path.clone());
        let fb = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, Arc::new(CheckpointProvider { primary:true, expected:path.clone() })),
            (ProviderKind::Codex, Arc::new(CheckpointProvider { primary:false, expected:path })),
        ], latch_in(&dir));
        assert_eq!(fb.call(&opts, "synthetic request").await.unwrap(), "resumed with known progress");
    }

    #[tokio::test]
    async fn primary_success_never_touches_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let a = Scripted::ok("primary answer");
        let b = Scripted::ok("fallback answer");
        let fb = FallbackReasoner::for_tests(
            vec![
                (ProviderKind::Claude, a.clone() as Arc<dyn Reasoner>),
                (ProviderKind::Codex, b.clone() as Arc<dyn Reasoner>),
            ],
            latch_in(&dir),
        );
        let got = fb.call(&text_only_opts(), "hi").await.unwrap();
        assert_eq!(got, "primary answer");
        assert_eq!(a.count(), 1);
        assert_eq!(b.count(), 0, "fallback must not be probed on success");
    }

    #[tokio::test]
    async fn disabling_router_restores_exact_native_chain_and_preserves_pinned_reviewers() {
        let dir = tempfile::tempdir().unwrap();
        let claude = Scripted::err(rate_limited);
        let codex = Scripted::ok("must not run in direct mode");
        let mut chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, claude), (ProviderKind::Codex, codex.clone()),
        ], latch_in(&dir));
        chain.gateway_only.push(ProviderKind::Codex);
        let mut config = crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
        config.mode = "direct".into();
        assert!(crate::model_router::SNAPSHOT.scope(Some(config.clone()),
            chain.dispatch_snapshot(&text_only_opts(), "test", false, None)).await.is_err());
        assert_eq!(codex.count(), 0);
        assert!(chain.call(&text_only_opts(), "test").await.is_err(), "removing configuration also excludes gateway-only adapters");
        assert_eq!(codex.count(), 0);
        let pinned = FallbackReasoner::for_tests(vec![(ProviderKind::Codex, codex.clone())], latch_in(&tempfile::tempdir().unwrap()));
        crate::model_router::SNAPSHOT.scope(Some(config),
            pinned.dispatch_snapshot(&text_only_opts(), "test", false, None)).await.unwrap();
        assert_eq!(codex.count(), 1, "an explicitly pinned reviewer is not filtered by the global native chain");
    }

    #[tokio::test]
    async fn router_accounts_are_ready_even_when_native_login_is_latched() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        latch.latch("claude", Utc::now() + chrono::Duration::minutes(5), "native exhausted");
        let chain = FallbackReasoner::for_tests(vec![(ProviderKind::Claude, Scripted::ok("ok"))], latch);
        let config = crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
        crate::model_router::SNAPSHOT.scope(Some(config), async {
            assert_eq!(chain.lane_availability(crate::providers::CapabilityClass::TextOnly), LaneAvailability::Available);
        }).await;
    }

    #[tokio::test]
    async fn unrecognised_router_failures_never_strike_or_latch_native_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let reasoner = Scripted::err(|| crate::turn_failure::turn_error("claude",
            crate::turn_failure::FailureClass::Unrecognised,
            crate::providers::CapabilityClass::WriteTools, "synthetic unknown failure".into()));
        let chain = FallbackReasoner::for_tests(vec![(ProviderKind::Claude, reasoner)], latch_in(&dir));
        let config = crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
        for _ in 0..3 {
            assert!(crate::model_router::SNAPSHOT.scope(Some(config.clone()),
                chain.dispatch_snapshot(&text_only_opts(), "test", false, None)).await.is_err());
        }
        assert!(chain.latch.latched_until("claude").is_none());
        assert_eq!(chain.latch.strike("claude", unrecognised_strike_window()), 1);
    }

    #[tokio::test]
    async fn router_selection_is_strict_and_auto_fails_over_without_native_cooldowns() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        latch.latch("claude", Utc::now() + chrono::Duration::minutes(5), "native account exhausted");
        let claude = Scripted::err(rate_limited);
        let codex = Scripted::ok("codex answer");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Codex, codex.clone()), (ProviderKind::Claude, claude.clone()),
        ], latch);
        let config = crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
        let opts = text_only_opts();
        let answer = crate::model_router::SNAPSHOT.scope(Some(config.clone()),
            chain.dispatch_snapshot(&opts, "test", false, None)).await.unwrap();
        assert_eq!(answer, "codex answer");
        assert_eq!(claude.count(), 1, "auto starts with Claude despite a native cooldown");
        assert_eq!(codex.count(), 1);
        let mut only_claude = config.clone(); only_claude.mode = "claude".into();
        assert!(crate::model_router::SNAPSHOT.scope(Some(only_claude),
            chain.dispatch_snapshot(&opts, "test", false, None)).await.is_err());
        assert_eq!(codex.count(), 1, "Claude-only never silently switches provider");
        let mut only_codex = config; only_codex.mode = "codex".into();
        crate::model_router::SNAPSHOT.scope(Some(only_codex),
            chain.dispatch_snapshot(&opts, "test", false, None)).await.unwrap();
        assert_eq!(claude.count(), 2);
        assert_eq!(codex.count(), 2);
        assert!(chain.latch.latched_until("claude").is_some(), "routing must preserve the native login cooldown");
    }

    // ---- #2401: the shared gateway breaker gates routed dispatch ----

    /// A gateway-backed double: the typed `401` the gateway answers with
    /// while `unauthorized` is set, the gateway's own answer once it clears.
    fn gateway_double(unauthorized: Arc<std::sync::atomic::AtomicBool>) -> Arc<Scripted> {
        Arc::new(Scripted {
            result: Box::new(move || {
                if unauthorized.load(Ordering::SeqCst) {
                    Err(ReasonerError::Unavailable {
                        provider: "claude".into(),
                        message: "API Error: 401 Unauthorized".into(),
                    }
                    .into())
                } else {
                    Ok("gateway answer".into())
                }
            }),
            calls: AtomicUsize::new(0),
            transcript_calls: AtomicUsize::new(0),
        })
    }

    /// One gateway-only entry and one direct entry, on `dir`'s cooldown file
    /// so every instance built from it shares the breaker's state.
    fn breaker_chain(
        dir: &tempfile::TempDir,
        gateway: Arc<Scripted>,
        direct: Arc<Scripted>,
    ) -> FallbackReasoner {
        let mut chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, gateway as Arc<dyn Reasoner>),
            (ProviderKind::Codex, direct as Arc<dyn Reasoner>),
        ], latch_in(dir));
        chain.gateway_only = vec![ProviderKind::Claude];
        chain
    }

    /// Age every persisted cooldown out, so the breaker's next decision is a
    /// due probe. Key-agnostic: the breaker's reserved key is its own.
    fn expire_cooldowns(path: &std::path::Path) {
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let past = serde_json::json!(Utc::now() - chrono::Duration::hours(1));
        for (_, entry) in state.as_object_mut().expect("cooldown file holds an object") {
            entry["until"] = past.clone();
        }
        std::fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    }

    fn routed_claude() -> crate::model_router::RouterConfig {
        let mut config = crate::model_router::parse(&crate::model_router::tests::fixture().to_string()).unwrap();
        config.mode = "claude".into();
        config
    }

    async fn routed_call(chain: &FallbackReasoner, message: &str) -> anyhow::Result<String> {
        crate::model_selection::SELECTED_PROFILE.scope(None,
            crate::model_router::SNAPSHOT.scope(Some(routed_claude()),
                chain.call(&text_only_opts(), message))).await
    }

    #[tokio::test]
    async fn routed_dispatch_obeys_the_persisted_gateway_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let cooldowns = latch_in(&dir).path().to_path_buf();
        let unauthorized = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let gateway = gateway_double(unauthorized.clone());
        let direct = Scripted::ok("direct answer");
        let chain = breaker_chain(&dir, gateway.clone(), direct.clone());
        let breaker = GatewayBreaker::at(cooldowns.clone());

        // The routed 401 opens the breaker before the next dispatch.
        assert!(routed_call(&chain, "first routed turn").await.is_err());
        assert_eq!((gateway.count(), direct.count()), (1, 0));
        assert!(matches!(breaker.decide(Utc::now()), RouteDecision::Direct { .. }),
            "a routed 401 must open the persisted breaker");

        // While it is open, routed work goes direct and never connects.
        assert_eq!(routed_call(&chain, "second routed turn").await.unwrap(), "direct answer");
        assert_eq!((gateway.count(), direct.count()), (1, 1));

        // A reasoner constructed later on the same file honors that state.
        let restarted_gateway = gateway_double(unauthorized.clone());
        let restarted_direct = Scripted::ok("direct answer");
        let restarted = breaker_chain(&dir, restarted_gateway.clone(), restarted_direct.clone());
        assert_eq!(routed_call(&restarted, "turn after a restart").await.unwrap(), "direct answer");
        assert_eq!((restarted_gateway.count(), restarted_direct.count()), (0, 1),
            "a fresh reasoner must honor the persisted breaker before it connects");

        // The cooldown elapsed: one probe, and its success closes the breaker.
        expire_cooldowns(&cooldowns);
        assert_eq!(breaker.decide(Utc::now()), RouteDecision::Probe);
        unauthorized.store(false, Ordering::SeqCst);
        assert_eq!(routed_call(&chain, "probe turn").await.unwrap(), "gateway answer");
        assert_eq!((gateway.count(), direct.count()), (2, 1));
        assert_eq!(breaker.decide(Utc::now()), RouteDecision::Gateway,
            "a successful probe closes the breaker");
        assert_eq!(routed_call(&chain, "routed turn after recovery").await.unwrap(), "gateway answer");
        assert_eq!((gateway.count(), direct.count()), (3, 1));
    }

    /// One due probe is one gateway request: the breaker that an entry's
    /// failure opens stops the rest of that same routed call.
    #[tokio::test]
    async fn an_open_breaker_stops_the_remaining_routed_entries_of_one_call() {
        let dir = tempfile::tempdir().unwrap();
        let first = gateway_double(Arc::new(std::sync::atomic::AtomicBool::new(true)));
        let second = gateway_double(Arc::new(std::sync::atomic::AtomicBool::new(true)));
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, first.clone() as Arc<dyn Reasoner>),
            (ProviderKind::Codex, second.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        let mut config = routed_claude();
        config.mode = "auto".into();
        let result = crate::model_selection::SELECTED_PROFILE.scope(None,
            crate::model_router::SNAPSHOT.scope(Some(config),
                chain.call(&text_only_opts(), "routed turn"))).await;
        assert!(result.is_err());
        assert_eq!((first.count(), second.count()), (1, 0),
            "the 401 the first entry hit must close the gateway for the rest of the call");
    }

    /// #2539 — a Discord FullAgentic turn with Claude in cooldown must be
    /// served by a natively ready Codex the chain did not name, in direct
    /// mode, whether or not a (disabled) router is configured. Gateway-only
    /// Runpod adapters stay out of direct dispatch.
    #[tokio::test]
    async fn cooldown_primary_falls_back_to_ready_codex_on_full_agentic_turn() {
        for router_configured in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let latch = latch_in(&dir);
            latch.latch("claude", Utc::now() + chrono::Duration::minutes(5), "synthetic quota");
            let claude = Scripted::ok("must not spawn");
            let codex = Scripted::ok("codex answer");
            let qwen = Scripted::ok("gateway-only must not run in direct mode");
            let mut entries = vec![Entry { kind: ProviderKind::Claude, reasoner: claude.clone() }];
            let (native_codex, gateway_qwen) = (codex.clone(), qwen.clone());
            let native = move |kind: ProviderKind| (kind == ProviderKind::Codex)
                .then(|| Entry { kind, reasoner: native_codex.clone() as Arc<dyn Reasoner> });
            let gateway = move |kind: ProviderKind| (kind == ProviderKind::Qwen)
                .then(|| Entry { kind, reasoner: gateway_qwen.clone() as Arc<dyn Reasoner> });
            let gateway_only = register_dormant(&mut entries, router_configured, false, &native, &gateway);
            let mut chain = FallbackReasoner::for_tests(vec![], latch);
            chain.entries = entries;
            chain.gateway_only = gateway_only;
            let opts = crate::reasoner::ask_opts(dir.path().into(), dir.path().into());
            assert_eq!(classify(&opts), crate::providers::CapabilityClass::FullAgentic);
            let answer = crate::model_router::without_router(chain.call(&opts, "synthetic turn")).await;
            assert_eq!(answer.unwrap(), "codex answer", "router_configured={router_configured}");
            assert_eq!(claude.count(), 0, "a latched primary is skipped without a spawn");
            assert_eq!(codex.count(), 1);
            assert_eq!(qwen.count(), 0);
        }
    }

    fn claude_refusal(message: &'static str, reset_at: Option<chrono::DateTime<Utc>>) -> Arc<Scripted> {
        Scripted::err(move || anyhow::Error::new(ReasonerError::RateLimited {
            provider: "claude".into(),
            message: message.into(),
            reset_at,
        }))
    }

    /// #2802 — Claude's weekly wall names a reset two days out. The latch
    /// holds until that reset plus a small margin (it was clamped to 6 h,
    /// and an unparsed wall to 30 min), and the turn is served by Codex.
    #[tokio::test]
    async fn a_dated_limit_reset_latches_until_that_reset_plus_margin() {
        let dir = tempfile::tempdir().unwrap();
        let reset = Utc::now() + chrono::Duration::hours(42);
        let claude = claude_refusal("You've hit your weekly limit · resets Nov 30, 10am (America/New_York)", Some(reset));
        let codex = Scripted::ok("codex answer");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, claude.clone()), (ProviderKind::Codex, codex.clone()),
        ], latch_in(&dir));
        let answer = crate::model_router::without_router(chain.call(&text_only_opts(), "hey")).await;
        assert_eq!(answer.unwrap(), "codex answer");
        let until = chain.latch.latched_until("claude").expect("claude latched");
        assert_eq!(until, reset + LIMIT_RESET_MARGIN, "latched until the stated reset plus the margin");
    }

    /// #2802 — Claude's usage came back before the stated reset. A due probe
    /// runs it, and the first success clears the latch, so it is used again
    /// at once instead of being held until the reset two days out.
    #[tokio::test]
    async fn a_due_probe_clears_a_long_latch_on_the_first_success() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        latch.latch("claude", Utc::now() + chrono::Duration::hours(40), "weekly limit");
        let claude = Scripted::ok("claude is back");
        let codex = Scripted::ok("codex answer");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, claude.clone()), (ProviderKind::Codex, codex.clone()),
        ], latch.clone());
        // Before the probe is due, Claude is skipped.
        assert_eq!(crate::model_router::without_router(chain.call(&text_only_opts(), "a")).await.unwrap(),
            "codex answer");
        assert_eq!(claude.count(), 0);
        // The probe interval passes.
        let path = latch.path().to_path_buf();
        let mut raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["claude"]["probe_after"] = serde_json::json!(Utc::now() - chrono::Duration::seconds(1));
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert_eq!(crate::model_router::without_router(chain.call(&text_only_opts(), "b")).await.unwrap(),
            "claude is back");
        assert!(chain.latch.latched_until("claude").is_none(), "the first success clears the latch");
        assert_eq!((claude.count(), codex.count()), (1, 1));
    }

    /// #2802 — a long-window wall whose reset cannot be read latches for the
    /// long default (6 h), not the 30-minute session default.
    #[tokio::test]
    async fn an_unparseable_long_window_limit_latches_for_the_long_default() {
        let dir = tempfile::tempdir().unwrap();
        let claude = claude_refusal("You've hit your weekly limit · out of usage credits", None);
        let codex = Scripted::ok("codex answer");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, claude.clone()), (ProviderKind::Codex, codex.clone()),
        ], latch_in(&dir));
        let before = Utc::now();
        assert_eq!(crate::model_router::without_router(chain.call(&text_only_opts(), "hey")).await.unwrap(),
            "codex answer");
        let until = chain.latch.latched_until("claude").expect("claude latched");
        let expected = before + chrono::Duration::hours(6);
        assert!(until >= expected && until <= Utc::now() + chrono::Duration::hours(6), "{until} vs {expected}");
        // A session-limit refusal without a reset keeps the short default.
        let dir = tempfile::tempdir().unwrap();
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, claude_refusal("You've hit your session limit", None)),
            (ProviderKind::Codex, Scripted::ok("codex answer")),
        ], latch_in(&dir));
        crate::model_router::without_router(chain.call(&text_only_opts(), "hey")).await.unwrap();
        let until = chain.latch.latched_until("claude").unwrap();
        assert!(until <= Utc::now() + chrono::Duration::minutes(31), "{until}");
    }

    /// #2802 — the owner's Discord channel has an explicit `claude` model
    /// selection. Without a native session that selection must not strand
    /// the turn when Claude is out of usage: the other native provider is
    /// its fallback. Claude still answers first when it can.
    #[tokio::test]
    async fn an_explicit_native_selection_falls_back_to_the_other_native_provider() {
        let dir = tempfile::tempdir().unwrap();
        let claude = claude_refusal("You've hit your weekly limit · out of usage credits", None);
        let codex = Scripted::ok("codex answer");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, claude.clone()), (ProviderKind::Codex, codex.clone()),
        ], latch_in(&dir));
        let opts = crate::reasoner::ask_opts(dir.path().into(), dir.path().into());
        let answer = crate::model_selection::SELECTED_PROFILE.scope(Some(ProviderKind::Claude),
            crate::model_router::without_router(chain.call_transcript(&opts, "hey"))).await;
        assert_eq!(answer.unwrap(), "codex answer");
        assert_eq!((claude.count(), codex.count()), (1, 1));
        // Inside a native session the selection stays pinned: the session
        // belongs to one provider, and surface_turn picks it (#2802).
        let session = crate::native_session::NativeSession::new(ProviderKind::Claude).unwrap();
        let pinned = crate::native_session::CURRENT.scope(session,
            crate::model_selection::SELECTED_PROFILE.scope(Some(ProviderKind::Claude),
                crate::model_router::without_router(chain.call_transcript(&opts, "hey")))).await;
        assert!(pinned.is_err(), "a native Claude turn must not run on Codex");
        assert_eq!(codex.count(), 1);
    }

    /// #2539 — only when every backend is unavailable does the turn fail, and
    /// then it says so and names the soonest cooldown reset.
    #[tokio::test]
    async fn all_backends_latched_names_soonest_cooldown_reset() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        let soonest = Utc::now() + chrono::Duration::minutes(2);
        latch.latch("claude", Utc::now() + chrono::Duration::minutes(5), "synthetic quota");
        latch.latch("codex", soonest, "synthetic quota");
        let claude = Scripted::ok("must not spawn");
        let codex = Scripted::ok("must not spawn");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, claude.clone()), (ProviderKind::Codex, codex.clone()),
        ], latch);
        let opts = crate::reasoner::ask_opts(dir.path().into(), dir.path().into());
        let display = format!("{:#}", chain.call(&opts, "synthetic turn").await.unwrap_err());
        assert!(display.contains("reasoner chain exhausted for FullAgentic"), "{display}");
        assert!(display.contains("every backend is unavailable"), "{display}");
        let reset = chain.latch.latched_until("codex").unwrap();
        assert!(reset <= soonest);
        assert!(display.contains(&format!("soonest cooldown reset {}", reset.format("%Y-%m-%d %H:%M UTC"))), "{display}");
        assert_eq!(claude.count() + codex.count(), 0);
    }

    #[tokio::test]
    async fn exhausted_chain_explains_cooldown_and_capability_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        latch.latch("claude", Utc::now() + chrono::Duration::minutes(5), "synthetic quota");
        let primary = Scripted::ok("must not spawn");
        let backup = Scripted::ok("must not spawn");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, primary.clone()), (ProviderKind::Cerebras, backup.clone()),
        ], latch);
        let opts = crate::reasoner::ask_opts(dir.path().into(), dir.path().into());
        let error = chain.call(&opts, "PRIVATE_SYNTHETIC_PROMPT").await.unwrap_err();
        let display = error.to_string();
        assert!(display.contains("claude: skipped (cooldown)"), "{display}");
        assert!(display.contains("cerebras: skipped (FullAgentic unsupported)"), "{display}");
        assert!(!display.contains("PRIVATE_SYNTHETIC_PROMPT"));
        assert_eq!(primary.count() + backup.count(), 0);
    }

    #[tokio::test]
    async fn exhaustion_keeps_original_quota_type_and_reports_local_backup_failure() {
        let dir = tempfile::tempdir().unwrap();
        let primary = Scripted::err(rate_limited);
        let backup = Scripted::err(|| ReasonerError::Local { message:"PRIVATE_SYNTHETIC_CONFIG".into() }.into());
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, primary), (ProviderKind::Codex, backup),
        ], latch_in(&dir));
        let error = chain.call(&text_only_opts(), "synthetic request").await.unwrap_err();
        assert!(matches!(ReasonerError::find_in(&error), Some(ReasonerError::RateLimited { .. })));
        let display = error.to_string();
        assert!(display.contains("claude: attempted (quota)"), "{display}");
        assert!(display.contains("codex: attempted (local readiness failure)"), "{display}");
        assert!(!display.contains("PRIVATE_SYNTHETIC_CONFIG"));
    }

    #[tokio::test]
    async fn rate_limited_primary_fails_over_and_latches() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        let a = Scripted::err(rate_limited);
        let b = Scripted::ok("codex answer");
        let fb = FallbackReasoner::for_tests(
            vec![
                (ProviderKind::Claude, a.clone() as Arc<dyn Reasoner>),
                (ProviderKind::Codex, b.clone() as Arc<dyn Reasoner>),
            ],
            latch.clone(),
        );
        let got = fb.call(&text_only_opts(), "hi").await.unwrap();
        assert_eq!(got, "codex answer");
        assert_eq!(a.count(), 1);
        assert_eq!(b.count(), 1);
        assert!(
            latch.latched_until("claude").is_some(),
            "quota refusal must latch the provider"
        );

        // Second call: latched primary is SKIPPED — zero spawns against the
        // wall (the #448 anti-amplification property).
        let got2 = fb.call(&text_only_opts(), "hi again").await.unwrap();
        assert_eq!(got2, "codex answer");
        assert_eq!(a.count(), 1, "latched provider must not be called again");
        assert_eq!(b.count(), 2);
    }

    /// #1019: exercise the actual chat preset, not a text-only selftest.
    #[tokio::test]
    async fn wiki_ask_quota_falls_back_to_codex_and_skips_latched_primary() {
        let dir = tempfile::tempdir().unwrap();
        let wiki = dir.path().join("wiki");
        std::fs::create_dir(&wiki).unwrap();
        let opts = crate::reasoner::ask_opts(wiki, dir.path().to_path_buf());
        assert_eq!(classify(&opts), crate::providers::CapabilityClass::FullAgentic);
        let primary = Scripted::err(rate_limited);
        let backup = Scripted::ok("tool-capable backup response");
        let chain = FallbackReasoner::for_tests(
            vec![
                (ProviderKind::Claude, primary.clone() as Arc<dyn Reasoner>),
                (ProviderKind::Codex, backup.clone() as Arc<dyn Reasoner>),
            ],
            latch_in(&dir),
        );
        for _ in 0..2 {
            assert_eq!(chain.call(&opts, "Read the synthetic project note").await.unwrap(),
                "tool-capable backup response");
        }
        assert_eq!(primary.count(), 1);
        assert_eq!(backup.count(), 2);
    }

    #[tokio::test]
    async fn codex_fallback_routes_each_capability_and_keeps_healthy_primary_preferred() {
        let fixture = tempfile::tempdir().unwrap();
        let wiki = fixture.path().join("wiki");
        std::fs::create_dir(&wiki).unwrap();
        let profiles = [
            text_only_opts(),
            crate::reasoner::draft_opts("Synthetic draft".into(), Some(wiki.clone())),
            {
                // WriteTools row: strip the #1094 hook (hooks ⇒ FullAgentic,
                // already covered by the ask row below).
                let mut o = crate::reasoner::ingest_opts("Synthetic ingestion".into(), wiki.clone());
                o.settings_json = None;
                o
            },
            crate::reasoner::ask_opts(wiki, fixture.path().into()),
        ];
        for (index, opts) in profiles.iter().enumerate() {
            for primary_available in [true, false] {
                let primary = if primary_available { Scripted::ok("primary") } else { Scripted::err(rate_limited) };
                let backup = Scripted::ok("backup");
                let latch = CooldownLatch::at(fixture.path().join(format!("{index}-{primary_available}.json")));
                let chain = FallbackReasoner::for_tests(vec![
                    (ProviderKind::Claude, primary.clone() as Arc<dyn Reasoner>),
                    (ProviderKind::Codex, backup.clone() as Arc<dyn Reasoner>),
                ], latch);
                for _ in 0..2 {
                    assert_eq!(chain.call_transcript(opts, "Synthetic task").await.unwrap(),
                        if primary_available { "primary" } else { "backup" });
                }
                assert_eq!(primary.count(), if primary_available { 2 } else { 1 });
                assert_eq!(backup.count(), if primary_available { 0 } else { 2 });
            }
        }
    }

    #[tokio::test]
    async fn parsed_reset_hint_is_used_for_the_latch() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        let reset = Utc::now() + chrono::Duration::hours(3);
        let a = Scripted::err(move || {
            anyhow::Error::new(ReasonerError::RateLimited {
                provider: "claude".into(),
                message: "limit".into(),
                reset_at: Some(reset),
            })
        });
        let b = Scripted::ok("ok");
        let fb = FallbackReasoner::for_tests(
            vec![
                (ProviderKind::Claude, a as Arc<dyn Reasoner>),
                (ProviderKind::Codex, b as Arc<dyn Reasoner>),
            ],
            latch.clone(),
        );
        fb.call(&text_only_opts(), "hi").await.unwrap();
        // #2802 — plus the margin, so the first probe lands after the reset.
        assert_eq!(latch.latched_until("claude"), Some(reset + LIMIT_RESET_MARGIN));
    }

    #[tokio::test]
    async fn capability_class_gates_the_chain() {
        let dir = tempfile::tempdir().unwrap();
        let a = Scripted::err(rate_limited);
        let b = Scripted::ok("should never serve write-tools");
        let fb = FallbackReasoner::for_tests(
            vec![
                (ProviderKind::Claude, a.clone() as Arc<dyn Reasoner>),
                (ProviderKind::Cerebras, b.clone() as Arc<dyn Reasoner>),
            ],
            latch_in(&dir),
        );
        // Write-tools preset (ingest-shaped): cerebras is text-only-eligible,
        // so the chain has no fallback and the typed error surfaces.
        let mut opts = text_only_opts();
        opts.allowed_tools = vec!["Read".into(), "Write".into(), "Edit".into()];
        let err = fb.call(&opts, "hi").await.unwrap_err();
        assert!(ReasonerError::find_in(&err).is_some());
        assert_eq!(b.count(), 0, "ineligible provider must not be tried");
    }

    #[tokio::test]
    async fn untyped_error_returns_immediately_without_failover() {
        let dir = tempfile::tempdir().unwrap();
        let a = Scripted::err(|| anyhow::anyhow!("triage parse failed: no JSON object"));
        let b = Scripted::ok("must not serve");
        let fb = FallbackReasoner::for_tests(
            vec![
                (ProviderKind::Claude, a.clone() as Arc<dyn Reasoner>),
                (ProviderKind::Codex, b.clone() as Arc<dyn Reasoner>),
            ],
            latch_in(&dir),
        );
        let err = fb.call(&text_only_opts(), "hi").await.unwrap_err();
        assert!(ReasonerError::find_in(&err).is_none());
        assert_eq!(b.count(), 0, "untyped errors must not trigger failover");
    }

    #[tokio::test]
    async fn run_capacity_exhaustion_never_fans_out_or_latches_provider() {
        let dir=tempfile::tempdir().unwrap();let latch=latch_in(&dir);
        let primary=Scripted::err(||ReasonerError::ResourceCapacity {provider:"codex".into(),message:"synthetic PID ceiling".into()}.into());
        let fallback=Scripted::ok("must not run");
        let chain=FallbackReasoner::for_tests(vec![(ProviderKind::Codex,primary),(ProviderKind::Claude,fallback.clone())],latch.clone());
        let error=chain.call(&text_only_opts(),"request").await.unwrap_err();
        assert!(matches!(ReasonerError::find_in(&error),Some(ReasonerError::ResourceCapacity {..})));
        assert_eq!(fallback.count(),0);
        assert!(latch.latched_until("codex").is_none());
    }

    #[tokio::test]
    async fn unverified_process_cleanup_blocks_fallback_without_latching() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        let primary = Scripted::err(|| ReasonerError::CleanupUncertain { provider:"claude".into() }.into());
        let fallback = Scripted::ok("must not run while old tools may be alive");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, primary), (ProviderKind::Codex, fallback.clone()),
        ], latch.clone());
        let error = chain.call(&text_only_opts(), "synthetic request").await.unwrap_err();
        assert!(matches!(ReasonerError::find_in(&error), Some(ReasonerError::CleanupUncertain { .. })));
        assert_eq!(fallback.count(), 0);
        assert!(latch.latched_until("claude").is_none());
    }

    /// #1774 — a deploy restart SIGTERMs the claude child: no latch (the
    /// cooldown file is shared with the next daemon process) and no
    /// failover into the dying cgroup; the typed error reaches the caller.
    #[tokio::test]
    async fn a_host_signal_neither_latches_nor_fails_over() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        let primary = Scripted::err(|| crate::reasoner::interrupted_error("claude", 15));
        let fallback = Scripted::ok("must not run inside a dying unit");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, primary), (ProviderKind::Codex, fallback.clone()),
        ], latch.clone());
        let error = chain.call(&text_only_opts(), "synthetic request").await.unwrap_err();
        assert!(matches!(ReasonerError::find_in(&error), Some(ReasonerError::Interrupted { signal: 15, .. })), "{error:#}");
        assert_eq!(fallback.count(), 0);
        assert!(latch.latched_until("claude").is_none());
    }

    /// #1040 C1/C2 — the real codex adapter behind the chain, fed the
    /// fault-injection shapes. A turn that ended on its own content (no final
    /// message, context overflow) neither latches codex nor advances the
    /// chain; quota and transport failures still do both.
    #[tokio::test]
    async fn codex_content_level_endings_neither_latch_nor_advance_but_outages_still_fail_over() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            ("empty", r#"echo '{"type":"turn.started"}'
echo '{"type":"turn.completed","usage":{"input_tokens":1}}'
"#, false),
            ("context-window", r#"echo '{"type":"turn.started"}'
echo '{"type":"turn.failed","error":{"message":"Codex ran out of room in the model context window. Start a new thread."}}'
exit 1
"#, false),
            ("usage-limit", r#"echo '{"type":"turn.failed","error":{"message":"You have hit your usage limit. Try again later."}}'
exit 1
"#, true),
            ("stream-disconnected", r#"echo '{"type":"turn.started"}'
echo '{"type":"turn.failed","error":{"message":"stream disconnected before completion: error sending request"}}'
exit 1
"#, true),
        ];
        for (name, body, provider_side) in cases {
            let bin = dir.path().join(format!("fake-codex-{name}"));
            augmentagent_test_support::write_executable(&bin, format!("#!/usr/bin/env bash\ncat >/dev/null\n{body}")).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let latch = CooldownLatch::at(dir.path().join(format!("{name}-cooldowns.json")));
            let backup = Scripted::ok("served by the next provider");
            let codex = crate::codex::CodexCliReasoner::with_bin(bin.to_string_lossy().into_owned());
            let chain = FallbackReasoner::for_tests(vec![
                (ProviderKind::Codex, Arc::new(codex) as Arc<dyn Reasoner>),
                (ProviderKind::Claude, backup.clone() as Arc<dyn Reasoner>),
            ], latch.clone());
            let result = chain.call(&text_only_opts(), "synthetic request").await;
            assert_eq!(latch.latched_until("codex").is_some(), provider_side, "{name}: latch");
            assert_eq!(backup.count(), usize::from(provider_side), "{name}: chain advance");
            match result {
                Ok(text) => assert!(provider_side && text == "served by the next provider", "{name}: {text}"),
                Err(err) => assert!(!provider_side && ReasonerError::find_in(&err).is_none(), "{name}: {err:#}"),
            }
        }
    }

    /// A mutating provider double: records `operations` in the request's
    /// journal (as the bridge or the primary hooks would), then ends with
    /// `outcome`. Captures every message it is handed.
    struct Journaling {
        operations: serde_json::Value,
        outcome: fn() -> anyhow::Error,
        messages: std::sync::Mutex<Vec<String>>,
    }

    impl Journaling {
        fn new(operations: serde_json::Value, outcome: fn() -> anyhow::Error) -> Arc<Self> {
            Arc::new(Self { operations, outcome, messages: std::sync::Mutex::new(Vec::new()) })
        }
        fn count(&self) -> usize {
            self.messages.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl Reasoner for Journaling {
        async fn call(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            self.messages.lock().unwrap().push(message.to_string());
            let path = opts.handoff_path.as_ref().expect("mutating calls carry an operation journal");
            let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(true)
                .mode(0o600).open(path)?;
            file.write_all(serde_json::json!({"version": 1, "operations": self.operations}).to_string().as_bytes())?;
            Err((self.outcome)())
        }
    }

    fn no_summary() -> anyhow::Error {
        crate::turn_failure::TurnFailure::empty_output("codex").into()
    }

    fn completed_operation() -> serde_json::Value {
        serde_json::json!([{"tool": "mcp__fixture__create", "arguments": {"title": "Synthetic"},
            "status": "completed", "result": {"content": [{"type": "text", "text": "synthetic-42"}]}}])
    }

    /// An ingest-shaped (WriteTools) request with a stable turn identity, so a
    /// caller retry addresses the same operation journal.
    fn write_request(dir: &tempfile::TempDir) -> ReasonerOpts {
        let wiki = dir.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        let mut opts = crate::reasoner::ingest_opts("Synthetic ingestion".into(), wiki);
        opts.settings_json = None; // #1094 hook ⇒ FullAgentic; this test wants the WriteTools shape
        opts.session_id = Some("synthetic-turn-1040".into());
        assert_eq!(classify(&opts), crate::providers::CapabilityClass::WriteTools);
        opts
    }

    /// #1040 C3 — the issue's scenario: the write happened, then the turn
    /// ended without a summary. Neither the chain nor a caller retry of the
    /// same request may dispatch it again.
    #[tokio::test]
    async fn completed_write_without_summary_is_not_redispatched_by_fallback_or_caller_retry() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        let primary = Journaling::new(completed_operation(), no_summary);
        let backup = Scripted::ok("must not repeat the completed write");
        let mut chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Codex, primary.clone() as Arc<dyn Reasoner>),
            (ProviderKind::Claude, backup.clone() as Arc<dyn Reasoner>),
        ], latch.clone());
        chain.handoff_root = Some(dir.path().join("private/handoffs"));
        let opts = write_request(&dir);
        let expected = crate::handoff_outcome::CompletedWithoutSummary { completed: 1 };
        for attempt in 0..3 {
            let err = chain.call(&opts, "Synthetic ingest request").await.unwrap_err();
            assert!(ReasonerError::find_in(&err).is_none(), "attempt {attempt} must stay untyped: {err:#}");
            assert_eq!(err.downcast_ref::<crate::handoff_outcome::CompletedWithoutSummary>(), Some(&expected),
                "attempt {attempt}: {err:#}");
            if attempt == 0 {
                assert!(format!("{err:#}").contains("codex produced no assistant text"),
                    "the provider's own ending stays in the chain: {err:#}");
            }
        }
        assert_eq!(primary.count(), 1, "a caller retry must not re-dispatch completed work");
        assert_eq!(backup.count(), 0, "the chain must not re-run completed work elsewhere");
        assert!(latch.active().is_empty(), "a content-level ending latches nothing");
    }

    /// #1069 review M1(b) — the journal sweep removes a request's journal
    /// before its verdict, so an interrupted sweep can leave a verdict without
    /// its journal. That request must still refuse dispatch. Only when the
    /// verdict is gone too (grace passed) does a replay start over in full.
    #[tokio::test]
    async fn a_verdict_that_outlives_its_journal_still_refuses_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let primary = Journaling::new(completed_operation(), no_summary);
        let mut chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Codex, primary.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        chain.handoff_root = Some(dir.path().join("private/handoffs"));
        let opts = write_request(&dir);
        let first = chain.call(&opts, "Synthetic ingest request").await.unwrap_err();
        assert!(first.downcast_ref::<crate::handoff_outcome::CompletedWithoutSummary>().is_some(), "{first:#}");
        let journal = crate::handoff::request_path(chain.handoff_root.as_ref().unwrap(), &opts).unwrap();
        std::fs::remove_file(&journal).unwrap();
        let replay = chain.call(&opts, "Synthetic ingest request").await.unwrap_err();
        assert!(replay.downcast_ref::<crate::handoff_outcome::CompletedWithoutSummary>().is_some(), "{replay:#}");
        assert_eq!(primary.count(), 1, "a half-swept request is not dispatched again");
        std::fs::remove_file(journal.with_file_name(crate::handoff::VERDICT_FILE)).unwrap();
        let _ = chain.call(&opts, "Synthetic ingest request").await;
        assert_eq!(primary.count(), 2, "with the verdict gone too, a replay runs the request again in full");
    }

    /// #1040 C3 negative control: with no completed operation there is
    /// nothing to protect, so the error stays the provider's own and a caller
    /// retry is dispatched normally.
    #[tokio::test]
    async fn content_level_end_without_completed_operations_stays_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let primary = Journaling::new(serde_json::json!([]), no_summary);
        let mut chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Codex, primary.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        chain.handoff_root = Some(dir.path().join("private/handoffs"));
        let opts = write_request(&dir);
        for _ in 0..2 {
            let err = chain.call(&opts, "Synthetic ingest request").await.unwrap_err();
            assert_eq!(err.to_string(), "codex produced no assistant text");
            assert!(err.downcast_ref::<crate::handoff_outcome::CompletedWithoutSummary>().is_none());
        }
        assert_eq!(primary.count(), 2);
    }

    /// A stub CLI that records one line per spawn in the returned file.
    fn counting_stub(dir: &tempfile::TempDir, name: &str, body: &str) -> (String, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.path().join(name);
        let count = dir.path().join(format!("{name}.count"));
        augmentagent_test_support::write_executable(&bin, format!("#!/usr/bin/env bash\ncat >/dev/null\necho spawn >> '{}'\n{body}", count.display())).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        (bin.to_string_lossy().into_owned(), count)
    }

    fn spawns(count: &std::path::Path) -> usize {
        std::fs::read_to_string(count).map(|text| text.lines().count()).unwrap_or(0)
    }

    /// A turn that began and failed with text the table does not recognise
    /// (a bad model override: codex 0.154's 404 shape).
    const UNRECOGNISED_TURN: &str = r#"echo '{"type":"turn.started"}'
echo '{"type":"turn.failed","error":{"message":"unexpected status 404 Not Found: model_not_found"}}'
exit 1
"#;

    /// #1069 review H1 — a text-only or read-only call cannot repeat a write,
    /// so an unrecognised codex failure there is an outage: codex is latched,
    /// the next provider serves, and later calls do not respawn codex (the
    /// triage re-poll storm the latch exists for).
    #[tokio::test]
    async fn unrecognised_codex_failure_on_text_and_read_calls_latches_and_fails_over() {
        let dir = tempfile::tempdir().unwrap();
        let mut read = text_only_opts();
        read.allowed_tools = vec!["Read".into(), "Grep".into()];
        for (label, opts) in [("text", text_only_opts()), ("read", read)] {
            let (bin, count) = counting_stub(&dir, &format!("fake-codex-{label}"), UNRECOGNISED_TURN);
            let latch = CooldownLatch::at(dir.path().join(format!("{label}-cooldowns.json")));
            let backup = Scripted::ok("served by the next provider");
            let chain = FallbackReasoner::for_tests(vec![
                (ProviderKind::Codex, Arc::new(crate::codex::CodexCliReasoner::with_bin(bin)) as Arc<dyn Reasoner>),
                (ProviderKind::Gemini, backup.clone() as Arc<dyn Reasoner>),
            ], latch.clone());
            for _ in 0..3 {
                assert_eq!(chain.call(&opts, "synthetic triage").await.unwrap(), "served by the next provider", "{label}");
            }
            assert!(latch.latched_until("codex").is_some(), "{label}: codex must be latched");
            assert_eq!(spawns(&count), 1, "{label}: a latched codex is not respawned per call");
            assert_eq!(backup.count(), 3, "{label}");
        }
    }

    /// #1069 review H1 — on a write-capable call an unrecognised failure is
    /// never re-dispatched and the first strikes latch nothing. Three in a row
    /// with no success between latch codex for the short outage cooldown, so
    /// later requests stop respawning it. The failed calls themselves are
    /// still never re-run on another provider.
    #[tokio::test]
    async fn repeated_unrecognised_write_failures_back_off_without_redispatch() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, count) = counting_stub(&dir, "fake-codex-write", UNRECOGNISED_TURN);
        let latch = latch_in(&dir);
        let backup = Scripted::ok("a new request served elsewhere");
        let chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Codex, Arc::new(crate::codex::CodexCliReasoner::with_bin(bin)) as Arc<dyn Reasoner>),
            (ProviderKind::Claude, backup.clone() as Arc<dyn Reasoner>),
        ], latch.clone());
        let opts = write_request(&dir);
        for strike in 1..=3 {
            let err = chain.call(&opts, "Synthetic ingest request").await.unwrap_err();
            assert!(ReasonerError::find_in(&err).is_none(), "strike {strike}: {err:#}");
            assert_eq!(backup.count(), 0, "strike {strike}: the failed write is never re-run elsewhere");
            assert_eq!(latch.latched_until("codex").is_some(), strike == 3, "strike {strike}: latch");
        }
        assert_eq!(chain.call(&opts, "Another synthetic ingest request").await.unwrap(), "a new request served elsewhere");
        assert_eq!(spawns(&count), 3, "a backed-off codex is not respawned");
    }

    /// #1069 review M3 — only a content-level ending earns the "completed
    /// without summary" verdict. A codex killed mid-turn after a write is an
    /// unrecognised ending: the request did not finish, so no verdict is
    /// recorded and a caller retry is dispatched again (resuming from the
    /// receipts, which stop the completed operation repeating). #1779: the
    /// stub crashes (SIGSEGV); a host-signal kill is typed `Interrupted`
    /// instead and has the same no-verdict, re-dispatchable outcome.
    #[tokio::test]
    async fn killed_mid_write_turn_is_not_marked_completed() {
        struct EffectThenKilled {
            inner: crate::codex::CodexCliReasoner,
            calls: AtomicUsize,
        }
        #[async_trait]
        impl Reasoner for EffectThenKilled {
            async fn call(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                self.calls.fetch_add(1, Ordering::SeqCst);
                let path = opts.handoff_path.as_ref().expect("mutating calls carry an operation journal");
                std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(path)?
                    .write_all(serde_json::json!({"version": 1, "operations": completed_operation()}).to_string().as_bytes())?;
                self.inner.call(opts, message).await
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (bin, count) = counting_stub(&dir, "fake-codex-killed", "echo '{\"type\":\"turn.started\"}'\nkill -SEGV $$\n");
        let primary = Arc::new(EffectThenKilled { inner: crate::codex::CodexCliReasoner::with_bin(bin), calls: AtomicUsize::new(0) });
        let mut chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Codex, primary.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        chain.handoff_root = Some(dir.path().join("private/handoffs"));
        let opts = write_request(&dir);
        for attempt in 0..2 {
            let err = chain.call(&opts, "Synthetic ingest request").await.unwrap_err();
            assert!(err.downcast_ref::<crate::handoff_outcome::CompletedWithoutSummary>().is_none(),
                "attempt {attempt}: an unfinished request is not completed: {err:#}");
            assert_eq!(err.downcast_ref::<crate::turn_failure::TurnFailure>().map(|f| f.class),
                Some(crate::turn_failure::FailureClass::Unrecognised), "attempt {attempt}");
        }
        assert_eq!(primary.calls.load(Ordering::SeqCst), 2, "the unfinished request is dispatched again");
        assert_eq!(spawns(&count), 2);
    }

    /// #1069 review M1(d) — a verdict is permanent, so none is recorded while
    /// any operation is uncertain. The request stays on the journal's own
    /// reconciliation gate instead, and says so.
    #[tokio::test]
    async fn uncertain_operations_block_on_reconciliation_not_on_a_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let mut rows = completed_operation();
        rows.as_array_mut().unwrap().push(serde_json::json!(
            {"tool": "mcp__fixture__update", "arguments": {}, "status": "started"}));
        let primary = Journaling::new(rows, no_summary);
        let mut chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Codex, primary.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        chain.handoff_root = Some(dir.path().join("private/handoffs"));
        let opts = write_request(&dir);
        for attempt in 0..2 {
            let err = chain.call(&opts, "Synthetic ingest request").await.unwrap_err();
            assert!(err.downcast_ref::<crate::handoff_outcome::CompletedWithoutSummary>().is_none(),
                "attempt {attempt}: {err:#}");
            assert!(format!("{err:#}").contains("reconciliation"), "attempt {attempt}: {err:#}");
        }
        assert_eq!(primary.count(), 2);
        assert!(primary.messages.lock().unwrap()[1].contains("started"), "the retry carries the uncertain receipt");
    }

    /// #1040 keeps the #1021 handoff contract: a provider-side interruption
    /// is not a finished turn, so the next provider still resumes the same
    /// write request from its receipts (the journal, not a re-run, is what
    /// stops a completed operation repeating).
    #[tokio::test]
    async fn provider_side_interruption_after_completed_operations_still_resumes_with_receipts() {
        struct Resuming(std::sync::Mutex<Vec<String>>);
        #[async_trait]
        impl Reasoner for Resuming {
            async fn call(&self, _: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
                self.0.lock().unwrap().push(message.to_string());
                Ok("resumed from receipts".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let primary = Journaling::new(completed_operation(), rate_limited);
        let backup = Arc::new(Resuming(std::sync::Mutex::new(Vec::new())));
        let mut chain = FallbackReasoner::for_tests(vec![
            (ProviderKind::Claude, primary.clone() as Arc<dyn Reasoner>),
            (ProviderKind::Codex, backup.clone() as Arc<dyn Reasoner>),
        ], latch_in(&dir));
        chain.handoff_root = Some(dir.path().join("private/handoffs"));
        let opts = write_request(&dir);
        assert_eq!(chain.call(&opts, "Synthetic ingest request").await.unwrap(), "resumed from receipts");
        assert_eq!(primary.count(), 1);
        let handed = backup.0.lock().unwrap().clone();
        assert_eq!(handed.len(), 1);
        assert!(handed[0].starts_with("Synthetic ingest request") && handed[0].contains("synthetic-42"),
            "the next provider must receive the completed receipt: {handed:?}");
    }

    #[tokio::test]
    async fn local_fault_tries_next_without_latching() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        let a = Scripted::err(|| {
            anyhow::Error::new(ReasonerError::Local {
                message: "claude config corrupted".into(),
            })
        });
        let b = Scripted::ok("served");
        let fb = FallbackReasoner::for_tests(
            vec![
                (ProviderKind::Claude, a as Arc<dyn Reasoner>),
                (ProviderKind::Codex, b as Arc<dyn Reasoner>),
            ],
            latch.clone(),
        );
        assert_eq!(fb.call(&text_only_opts(), "hi").await.unwrap(), "served");
        assert!(
            latch.latched_until("claude").is_none(),
            "local faults are not latched"
        );
    }

    #[tokio::test]
    async fn whole_chain_latched_fails_fast_with_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        let far = Utc::now() + chrono::Duration::hours(1);
        latch.latch("claude", far, "quota");
        latch.latch("codex", far, "quota");
        let a = Scripted::ok("unreachable");
        let b = Scripted::ok("unreachable");
        let fb = FallbackReasoner::for_tests(
            vec![
                (ProviderKind::Claude, a.clone() as Arc<dyn Reasoner>),
                (ProviderKind::Codex, b.clone() as Arc<dyn Reasoner>),
            ],
            latch,
        );
        let err = fb.call(&text_only_opts(), "hi").await.unwrap_err();
        let re = ReasonerError::find_in(&err).expect("typed chain-exhausted error");
        assert!(matches!(re, ReasonerError::Unavailable { .. }));
        assert_eq!(a.count() + b.count(), 0, "no spawns while fully latched");
    }

    #[tokio::test]
    async fn transcript_capture_is_forwarded_not_collapsed() {
        let dir = tempfile::tempdir().unwrap();
        let a = Scripted::ok("full transcript");
        let fb = FallbackReasoner::for_tests(
            vec![(ProviderKind::Claude, a.clone() as Arc<dyn Reasoner>)],
            latch_in(&dir),
        );
        fb.call_transcript(&text_only_opts(), "hi").await.unwrap();
        assert_eq!(
            a.transcript_calls.load(Ordering::SeqCst),
            1,
            "call_transcript must reach the provider's transcript path (#446)"
        );
    }

    #[tokio::test]
    async fn success_clears_a_stale_latch() {
        let dir = tempfile::tempdir().unwrap();
        let latch = latch_in(&dir);
        // Simulate a recovered provider whose latch just expired.
        latch.latch("claude", Utc::now() - chrono::Duration::seconds(1), "old");
        let a = Scripted::ok("back");
        let fb = FallbackReasoner::for_tests(
            vec![(ProviderKind::Claude, a as Arc<dyn Reasoner>)],
            latch.clone(),
        );
        fb.call(&text_only_opts(), "hi").await.unwrap();
        assert!(latch.active().is_empty(), "success clears the stale entry");
    }
}

#[cfg(test)]
#[path="fallback_review_recovery_tests.rs"]
mod review_recovery_tests;
