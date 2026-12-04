//! Health watchdog for the auto-PR loop (#997).
//!
//! Every outage this loop has had was plainly visible in
//! `~/.local/state/augmentagent/stderr.log` — and every one was found because
//! the owner noticed no PRs and asked. The loop cannot report its own death
//! (a wedged reasoner logs nothing; a dead tick task logs nothing), so this
//! runs OUT of process on a timer, reads the same evidence a human would, and
//! says so on Discord.
//!
//! The checks are one per real incident:
//!
//! | Code             | Incident it would have caught                       |
//! |------------------|-----------------------------------------------------|
//! | `daemon-down`    | the unit died or was left stopped                    |
//! | `reasoner-wedged`| 2026-09-04: CLI-gate permit leak, 15 h, no triage    |
//! | `loop-silent`    | a tick task that stopped without the process dying   |
//! | `disk-low`       | 2026-09-05→08: root full → false red main → deadlock |
//! | `red-main-stuck` | 2026-09-07: red verdict held behind a gave-up issue  |
//! | `refusal-loop`   | 2026-09-13/14: PR #987 re-refused daily on Cargo.lock|
//! | `updater-stalled`| 2026-09-14: diverged checkout, updater quietly stopped|
//! | `deploy-pinned`  | 2026-10-20→24: a drop-in pinned the unit to a frozen binary; 4 days of merges never ran (#1571) |
//! | `snapshot-budget`| 2026-11-01: protected snapshots filled the budget; rollouts were refused, then bypassed the cap (#1815) |
//! | `workflow-config-fault` | 2026-10-31: policy missing, five failed ticks/day, watchdog green (#1708) |
//! | `no-progress`    | nothing auto-merged in N days; Alert when a provider hold persists (Oct 27–31, #1708) |
//! | `draft-stale`    | a draft nobody will ever finish                     |
//! | `review-held`    | #1037: a draft held, unbilled, waiting on a reviewer (was billed daily) |
//!
//! Analysis is pure over [`HealthInputs`] so every rule is unit-tested
//! against the shape of the incident it exists for; collection is a thin
//! layer that fills the struct from the box.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

/// How loud a finding is. `Alert` means the loop is not working right now;
/// `Warn` means it is working but wasting itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Warn,
    Alert,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Warn => "WARN",
            Severity::Alert => "ALERT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    /// Stable identifier, so a notifier can dedupe across runs.
    pub code: &'static str,
    pub detail: String,
    /// What a human should do about it, concretely.
    pub fix: String,
}

/// #1030 — how recently a provider hold still explains a quiet loop. Longer
/// than the tick interval, so one pause covers the gap it causes.
const PROVIDER_HOLD_FRESH_MINS: i64 = 90;

/// #1409 — a previous disk reading older than this is no baseline for the
/// growth rule (the timer runs every 2 h; three missed runs is a gap).
const DISK_DROP_WINDOW_HOURS: f64 = 6.0;

/// Everything the rules judge. Absent log evidence usually stays quiet;
/// a known resource wait with unavailable capacity evidence remains visible.
#[derive(Debug, Clone, Default)]
pub struct HealthInputs {
    pub now_or_epoch: Option<DateTime<Utc>>,
    pub daemon_active: bool,
    /// Last completed poll of a channel whose polling REQUIRES a reasoner
    /// call. This is the liveness signal for the whole LLM path.
    pub last_reasoner_poll: Option<DateTime<Utc>>,
    /// Last line the auto-PR loop itself logged (any outcome, including an
    /// idle "daily cap reached").
    pub last_loop_line: Option<DateTime<Utc>>,
    /// Last commit on `origin/main` authored by anything.
    pub last_merge: Option<DateTime<Utc>>,
    /// `true` when the deployed build stamp matches `origin/main`. `false`
    /// means the daemon is running code older than main.
    pub deployed_is_current: Option<bool>,
    /// How long the deployed build has been behind `origin/main`, measured
    /// from that commit's own timestamp.
    pub deploy_lag_mins: Option<i64>,
    /// #1571 — `(what the unit's main process is executing, what the updater
    /// builds)`, both resolved. `None` when either cannot be read (launchd,
    /// no `/proc`, unit down): absence never fires the rule.
    pub running_binary: Option<(PathBuf, PathBuf)>,
    /// #1571 — the drop-ins on the unit that override `ExecStart`, for the
    /// fix text. An `Environment=` drop-in is legitimate and is not listed.
    pub unit_dropins: Vec<String>,
    pub free_gb_root: Option<f64>,
    pub free_gb_gate: Option<f64>,
    /// #1409 — every OTHER filesystem that holds build output or state
    /// (a symlinked `target/debug`, the temp dir, …), one entry per mount.
    pub free_gb_elsewhere: Vec<(String, f64)>,
    /// #1409 — filesystems that lost space fast since the previous check.
    pub disk_drops: Vec<crate::disk::FsDrop>,
    /// #1815 — the deploy snapshot root that the next prune still cannot
    /// bring under its budget. `None` when it can, or there is no root.
    pub snapshot_budget: Option<crate::deploy_snapshot::BudgetStatus>,
    /// When the cached red-`main` verdict was written, if `main` is currently
    /// recorded red.
    pub red_main_since: Option<DateTime<Utc>>,
    /// #1030 — when the loop last held a tick because every provider cleared
    /// for the build preset was latched on quota. A pause, not an outage, and
    /// it must not be triaged as one.
    pub last_provider_hold: Option<DateTime<Utc>>,
    /// #1708 — the latest build tick that failed on a typed admission or
    /// configuration fault (missing native policy, no eligible role
    /// provider), with its reason. Unlike a quota hold this is a fault: it
    /// alerts on first observation and resolves only when it stops recurring.
    pub last_config_fault: Option<(DateTime<Utc>, String)>,
    /// `(pr, reason, times seen)` for resume refusals in the scanned window.
    pub repeated_refusals: Vec<(u64, String, u32)>,
    /// Open PR numbers, when they could be listed. A refusal loop only
    /// matters while the PR is still there to be re-refused; once it is
    /// closed the finding is history, not a problem. `None` = unknown, in
    /// which case refusals are judged on the window alone.
    pub open_prs: Option<Vec<u64>>,
    /// `(pr, age in days)` for open agent drafts.
    pub draft_ages_days: Vec<(u64, i64)>,
    /// #1037 — drafts the resume lane is holding because no independent
    /// review is possible: `(pr, reason code, reason, days without a review)`.
    pub unreviewable_drafts: Vec<(u64, String, String, u32)>,
    /// Recently reconciled approved heads awaiting a named policy dependency.
    pub policy_held_drafts: Vec<(u64, String)>,
    /// Confirmed autonomous merges and separately held dispatch capacity.
    pub merge_allowance: Option<crate::autoship_workflow::MergeAllowance>,
    pub merge_allowance_error: Option<String>,
    /// #1705 — dispatched merges lacking a receipt; `None` when unreadable.
    pub merge_unresolved_holds: Option<Vec<crate::autoship_workflow::UnresolvedMergeHold>>,
    /// The worker-selected store those holds came from; resolution must target it.
    pub merge_store_path: Option<std::path::PathBuf>,
    /// Fresh local observation only; never execution or cleanup authority.
    pub native_state_capacity: Option<serde_json::Value>,
    /// Active, unpaused workflows waiting on resource admission.
    pub resource_capacity_waits: Option<u64>,
    pub resource_capacity_wait_error: bool,
    /// #2467 — the global rolling-24h model-call budget; `None` when unread.
    pub global_model_budget: Option<crate::autoship_workflow::GlobalModelBudget>,
    /// #1214 — open `agent-gave-up` issues grouped by reason code.
    pub gave_up_by_reason: Option<Vec<(String, u32)>>,
    /// #1708 — S's latest durable event per nonterminal workflow and whether
    /// that inventory is complete. `None` means it could not be read.
    pub workflow_progress: Option<WorkflowProgress>,
    /// Set when the worker store resolved but its events could not be read.
    /// Distinct from `None` progress with no error (not collected: quiet).
    pub workflow_progress_error: Option<String>,
    /// #2468 — the controller release the worker runs. `None` when no pin is
    /// recorded (not yet bootstrapped, or a host that does not pin).
    pub autoship_pin: Option<AutoshipPin>,
    /// #1658 — the optional model gateway's own health. `None` while routing
    /// is `direct`, and whenever the router configuration is absent or
    /// unreadable: a gateway that is not in the request path is not this
    /// box's health, and must not be reported as an outage.
    pub gateway_health: Option<GatewayHealth>,
}

/// #2468 — the pinned auto-ship controller against `origin/main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoshipPin {
    /// A full commit SHA, or "main" when the owner unpinned the worker.
    pub pinned: String,
    /// What the installed pinned binary was built from (the worker's stamp).
    pub installed: Option<String>,
    /// Commits on `origin/main` not in the pin; `None` when unknown.
    pub main_ahead: Option<u64>,
}

impl AutoshipPin {
    fn is_sha(&self) -> bool {
        self.pinned.len() == 40 && self.pinned.bytes().all(|b| b.is_ascii_hexdigit())
    }
    /// The pin moved but its build is not installed yet.
    fn pending(&self) -> bool {
        self.is_sha() && self.installed.as_deref() != Some(self.pinned.as_str())
    }
    fn line(&self) -> String {
        if !self.is_sha() {
            return "autoship controller: unpinned (the worker follows main deploys)".into();
        }
        let short = |s: &str| s.chars().take(12).collect::<String>();
        let ahead = self.main_ahead.map_or("an unknown number of".into(), |n| n.to_string());
        let mut line = format!("autoship controller: pinned to {}; main is {ahead} commit(s) ahead", short(&self.pinned));
        if self.pending() {
            line.push_str(&format!("; pin move pending (installed: {})",
                self.installed.as_deref().map_or("none".into(), short)));
        }
        line
    }
}

/// #1658 — what the monitoring probe found at a gateway that routing has
/// put in the request path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayHealth {
    /// The routing mode that put it there; never `direct`, by construction.
    pub mode: String,
    pub probe: GatewayProbe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayProbe {
    /// The endpoint could not be reached, or answered something that is not
    /// a monitoring payload. A classified reason, never a raw error or URL.
    Unreachable(String),
    /// An answer that was not a success status.
    Status(u16),
    Monitoring(GatewayMonitoring),
}

/// The fields of `GET /api/monitoring/health` the rule judges. The gateway
/// also knows which account owns each connection; only the configured name
/// or the provider is ever read, so no identity reaches a finding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatewayMonitoring {
    pub open_breakers: Vec<String>,
    pub unavailable: Vec<String>,
    pub healthy: u64,
    pub error: u64,
    pub exhausted: u64,
}

impl GatewayMonitoring {
    /// Every reason this payload is not a working gateway, in report order.
    fn faults(&self) -> Vec<String> {
        let shown = |names: &[String]| names.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        let mut out = Vec::new();
        if !self.open_breakers.is_empty() {
            out.push(format!(
                "{} connection(s) have an open circuit breaker: {}",
                self.open_breakers.len(),
                shown(&self.open_breakers)
            ));
        }
        if !self.unavailable.is_empty() {
            out.push(format!(
                "{} connection(s) are reported unavailable: {}",
                self.unavailable.len(),
                shown(&self.unavailable)
            ));
        }
        // All-zero counts say nothing; a gateway with no healthy connection
        // left, or as many broken as working, has no routed capacity.
        let failing = self.error + self.exhausted;
        if failing > 0 && failing >= self.healthy {
            out.push(format!(
                "{} failing and {} exhausted connection(s) against {} healthy",
                self.error, self.exhausted, self.healthy
            ));
        }
        out
    }
}

/// A connection label that is safe to publish. The gateway names connections
/// freely and an owner's are often named after the account that owns them, so
/// anything shaped like an address falls back to the provider.
fn connection_label(entry: &serde_json::Value, key: Option<&str>) -> String {
    let field = |name: &str| entry.get(name).and_then(serde_json::Value::as_str);
    [field("name"), key, field("provider")]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|label| !label.is_empty() && !label.contains('@'))
        .unwrap_or("an unnamed connection")
        .to_string()
}

/// #1658 — classify one monitoring payload. A body that reports no connection
/// status at all is not a healthy gateway: it is an answer we cannot read, and
/// reading it as green is how #1652 stayed invisible for a day.
fn classify_monitoring(body: &serde_json::Value) -> GatewayProbe {
    if !body["statusCounts"].is_object() {
        return GatewayProbe::Unreachable(
            "the monitoring response did not report connection status".into(),
        );
    }
    let open = |entry: &serde_json::Value| match entry.as_str() {
        Some(state) => state.eq_ignore_ascii_case("open"),
        None => {
            entry.get("state").and_then(|v| v.as_str())
                .is_some_and(|state| state.eq_ignore_ascii_case("open"))
                || entry.get("open").and_then(|v| v.as_bool()) == Some(true)
        }
    };
    let mut monitoring = GatewayMonitoring::default();
    match &body["circuitBreakers"] {
        serde_json::Value::Object(map) => {
            for (key, entry) in map.iter().filter(|(_, entry)| open(entry)) {
                monitoring.open_breakers.push(connection_label(entry, Some(key)));
            }
        }
        serde_json::Value::Array(entries) => {
            for entry in entries.iter().filter(|entry| open(entry)) {
                monitoring.open_breakers.push(connection_label(entry, None));
            }
        }
        _ => {}
    }
    for entry in body["connections"].as_array().into_iter().flatten() {
        let unavailable = entry.get("available").and_then(|v| v.as_bool()) == Some(false)
            || entry.get("status").and_then(|v| v.as_str())
                .is_some_and(|status| status.eq_ignore_ascii_case("unavailable"));
        if unavailable {
            monitoring.unavailable.push(connection_label(entry, None));
        }
    }
    let count = |name: &str| body["statusCounts"][name].as_u64().unwrap_or(0);
    monitoring.healthy = count("healthy");
    monitoring.error = count("error");
    monitoring.exhausted = count("exhausted");
    GatewayProbe::Monitoring(monitoring)
}

/// #1658 — the gateway is in the request path and not serving. The daemon's
/// own breaker falls back to the direct CLI, so this says what it is: routed
/// capacity is gone until the gateway's connections are fixed.
fn gateway_finding(health: &GatewayHealth) -> Option<Finding> {
    let reason = match &health.probe {
        GatewayProbe::Unreachable(why) => why.clone(),
        GatewayProbe::Status(code) => format!("the monitoring endpoint answered HTTP {code}"),
        GatewayProbe::Monitoring(monitoring) => match monitoring.faults() {
            faults if faults.is_empty() => return None,
            faults => faults.join("; "),
        },
    };
    Some(Finding {
        severity: Severity::Alert,
        code: "gateway-unhealthy",
        detail: format!(
            "routing is `{}`, so model calls go through the gateway, but {reason}",
            health.mode
        ),
        fix: "Reconnect or re-authorize the connections the gateway reports down \
              (`GET /api/providers` names them). Setting `mode` to `direct` in \
              model-router.json takes the gateway out of the request path meanwhile."
            .into(),
    })
}

/// #1708 — S runtime events as the watchdog reads them.
#[derive(Debug, Clone, Default)]
pub struct WorkflowProgress {
    pub events: Vec<augmentagent_channel_core::autoship_workflow_contract::WorkflowEvent>,
    pub inventory_complete: bool,
    /// S's persisted stage activity (effective inactivity deadline) for each
    /// workflow above that has one. Missing legacy activity is simply absent.
    pub activities: Vec<(String, crate::autoship_workflow::activity::Activity)>,
    /// #2373: when each workflow now in a CapacityWait entered it. Repeated
    /// re-holds of the same wait do not restart this clock.
    pub capacity_waits: Vec<(String, i64)>,
}

impl WorkflowProgress {
    /// A complete, empty inventory: the known idle state.
    pub fn default_complete() -> Self { Self { inventory_complete: true, ..Default::default() } }
}

/// #1708 — why a review/CI-blocked workflow cannot advance: a finding code
/// (None = ordinary waiting, reported only) and a human description. CI and
/// review causes stay separate; nothing is inferred from an unknown code.
fn blocked_reason(code: &str) -> Option<(Option<&'static str>, &'static str)> {
    Some(match code {
        "ci_pending" => (None, "CI pending"),
        "ci_failed" | "ci_repair_budget_exhausted" | "ci_repair_unchanged" => (Some("blocked-ci-failed"), "CI failed"),
        "review_pending" | "review_scope" | "review_started" => (None, "independent review pending"),
        "review_changes_requested" | "review_failed" => (Some("blocked-review-rejected"), "review requested changes"),
        "review_main_changed" | "review_main_dependency_changed" => (Some("blocked-review-expired"), "review invalidated by a main change"),
        other if other.starts_with("review_recovery") || other == "review_evidence_recovery" => (Some("blocked-review-recovering"), "review evidence recovering"),
        other if other.starts_with("ci_") => (Some("blocked-ci-unknown"), "CI state unknown or unavailable"),
        _ => return None,
    })
}

/// `(workflow, stage, description, finding code, wake action)` for every
/// review/CI-blocked workflow in S's inventory.
fn blocked_workflows(progress: &WorkflowProgress) -> Vec<(String, String, &'static str, Option<&'static str>, String)> {
    use augmentagent_channel_core::autoship_workflow_contract::WorkflowStage as S;
    progress.events.iter()
        .filter(|e| matches!(e.stage, S::Review | S::AwaitChecks | S::Merge | S::Held))
        .filter_map(|e| {
            let (code, why) = blocked_reason(&e.reason_code)?;
            let stage = serde_json::to_value(e.stage).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
            Some((e.workflow_id.clone(), stage, why, code, e.next.action.clone()))
        })
        .collect()
}

/// Read S's latest workflow events from the worker's store, read-only.
pub fn workflow_progress_at(path: &Path, now_ms: i64) -> Option<WorkflowProgress> {
    let store = crate::autoship_workflow::WorkflowStore::open_read_only(path).ok()??;
    let (events, inventory_complete) = store.latest_workflow_events(now_ms).ok()?;
    let mut activities = Vec::new();
    let mut capacity_waits = Vec::new();
    for event in &events {
        if matches!(event.outcome, augmentagent_channel_core::autoship_workflow_contract::WorkflowOutcome::CapacityWait) {
            if let Some(since) = store.capacity_wait_since(&event.workflow_id).ok()? {
                capacity_waits.push((event.workflow_id.clone(), since));
            }
        }
        if let Some(activity) = store.activity_status(&event.workflow_id).ok()? {
            activities.push((event.workflow_id.clone(), activity));
        }
    }
    Some(WorkflowProgress { events, inventory_complete, activities, capacity_waits })
}

/// Thresholds, so a noisy box can be tuned without a rebuild.
#[derive(Debug, Clone, Copy)]
pub struct Thresholds {
    pub reasoner_silent_mins: i64,
    pub loop_silent_mins: i64,
    pub free_gb_floor: f64,
    /// GB a filesystem may lose between two checks before it is a finding.
    pub disk_drop_gb: f64,
    pub no_merge_days: i64,
    pub deploy_lag_mins: i64,
    pub red_main_hours: i64,
    pub draft_stale_days: i64,
    /// #1708 — minutes an active, non-waiting workflow may go without S
    /// recording meaningful progress. Above every S stage budget.
    pub workflow_progress_stale_mins: i64,
    /// #2373 — minutes a CapacityWait may last without useful progress. The
    /// acceptance ladder falls back from a latched reviewer after 2 h, so a
    /// wait past this has no automatic exit left and must reach the owner.
    pub capacity_wait_stale_mins: i64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            // The loop polls every 30 min and the mail channel more often, so
            // 45 min of silence from the reasoner path is already abnormal.
            reasoner_silent_mins: 45,
            // A tick is 30 min; three missed ticks is not a slow build.
            loop_silent_mins: 95,
            // A workspace test build needs well over this.
            free_gb_floor: 15.0,
            // One heavy day of builds is 30-40 GB; a check runs every 2 h.
            disk_drop_gb: 20.0,
            no_merge_days: 3,
            // The updater ticks every 5 min and a full rebuild is minutes;
            // an hour behind means it is not deploying, not merely slow.
            deploy_lag_mins: 60,
            red_main_hours: 6,
            draft_stale_days: 5,
            // S's largest stage budget is 90 min (verify); six hours without a
            // recorded gate or guarded step is not slow work.
            workflow_progress_stale_mins: 360,
            capacity_wait_stale_mins: 360,
        }
    }
}

fn mins_since(now: DateTime<Utc>, then: DateTime<Utc>) -> i64 {
    (now - then).num_minutes()
}

/// The rules. Order is severity-then-cause, so the first line of a Discord
/// message is the thing to act on.
pub fn analyze(i: &HealthInputs, t: &Thresholds) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    let Some(now) = i.now_or_epoch else {
        return out;
    };

    // #1030 C5 — a fresh hold EXPLAINS the quiet, so the findings it accounts
    // for must not also fire. Reporting "the loop is silent" next to "the loop
    // is deliberately paused" is precisely the outage triage this rule exists
    // to prevent: a reader goes looking for a fault that is not there.
    let held_recently = i
        .last_provider_hold
        .is_some_and(|held| (now - held).num_minutes().max(0) <= PROVIDER_HOLD_FRESH_MINS);
    // #1708 — autonomous progress is the confirmed-merge ledger, never the
    // latest main commit. When the ledger is readable it is authoritative; a
    // manual commit fed through `last_merge` cannot reset it. `last_merge`
    // stands in only where no allowance was read (older collectors/tests).
    let last_autonomous = match i.merge_allowance {
        Some(a) => a.last_merged_at_ms.and_then(DateTime::from_timestamp_millis),
        None => i.last_merge,
    };
    // #1708 — a configuration fault recurs on every tick, so one older than
    // the hold window has stopped recurring: that is the observed recovery.
    let config_fault = i.last_config_fault.as_ref()
        .filter(|(at, _)| (now - *at).num_minutes().max(0) <= PROVIDER_HOLD_FRESH_MINS);
    let stalled_days = last_autonomous
        .map(|last| (now - last).num_days())
        .filter(|days| *days >= t.no_merge_days);

    if !i.daemon_active {
        out.push(Finding {
            severity: Severity::Alert,
            code: "daemon-down",
            detail: "augmentagent.service is not active".into(),
            fix: crate::platform::daemon_start_hint().into(),
        });
        // Everything below measures a running daemon; don't pile on.
        return out;
    }

    if let Some(finding)=capacity_finding(i) {out.push(finding);}

    if let Some(finding) = i.gateway_health.as_ref().and_then(gateway_finding) {
        out.push(finding);
    }

    if let Some(last) = i.last_reasoner_poll {
        let age = mins_since(now, last);
        if age >= t.reasoner_silent_mins {
            out.push(Finding {
                severity: Severity::Alert,
                code: "reasoner-wedged",
                detail: format!(
                    "no reasoner-backed poll completed for {age} min (last {}). \
                     Email triage is stopped, not just the loop.",
                    last.format("%Y-%m-%d %H:%MZ")
                ),
                fix: format!(
                    "Check for a leaked CLI-gate permit (no children under the \
                     daemon PID, no watchdog warning), then `{}`.",
                    crate::platform::daemon_restart_hint()
                ),
            });
        }
    }

    // A paused loop is quiet on purpose; the hold above already said so.
    if let Some(last) = i.last_loop_line.filter(|_| !held_recently) {
        let age = mins_since(now, last);
        if age >= t.loop_silent_mins {
            out.push(Finding {
                severity: Severity::Alert,
                code: "loop-silent",
                detail: format!(
                    "the auto-PR loop has logged nothing for {age} min (last {})",
                    last.format("%Y-%m-%d %H:%MZ")
                ),
                fix: "The tick task may have died while the process lives; \
                      restart the daemon and check for a panic in stderr.log."
                    .into(),
            });
        }
    }

    // #1030 — a quota pause looks exactly like a stalled loop from the
    // outside: no PRs, no merges, ticks that end without producing anything.
    // Saying so explicitly is the difference between "wait" and "go and fix
    // something", and the two get triaged very differently at 2am.
    if let Some(held) = i.last_provider_hold {
        let age = (now - held).num_minutes().max(0);
        if age <= PROVIDER_HOLD_FRESH_MINS {
            // #1708 — a hold explains a pause, not days without shipping.
            // Oct 27–31 the hold was renewed every tick while nothing merged.
            let detail = match stalled_days.filter(|_| config_fault.is_none()) {
                None if config_fault.is_some() => format!(
                    "the build lane is held on provider availability (last held \
                     {age} min ago) while a configuration fault persists; see \
                     workflow-config-fault."
                ),
                None => format!(
                    "the build lane is paused: every provider cleared for it is \
                     on a quota cooldown (last held {age} min ago). Nothing is \
                     broken and nothing was spent."
                ),
                Some(days) => format!(
                    "the build lane is held on provider availability (last held \
                     {age} min ago) and no autonomous merge has been confirmed for \
                     {days} days: this is a persistent provider fault, not a pause."
                ),
            };
            out.push(Finding {
                severity: Severity::Warn,
                code: "provider-hold",
                detail,
                fix: "Wait for the cooldown, or widen the chain for this \
                      preset. `augmentagent reasoner-selftest` shows which \
                      providers are latched and until when."
                    .into(),
            });
        }
    }

    // #1708 — first observation alerts. Missing configuration spends no
    // allowance or model calls, which is exactly why it must not look idle.
    if let Some((at, reason)) = config_fault {
        out.push(Finding {
            severity: Severity::Alert,
            code: "workflow-config-fault",
            detail: format!(
                "build ticks are failing on workflow configuration (last {}): {reason}",
                at.format("%Y-%m-%d %H:%MZ")
            ),
            fix: "Select the shared native policy through the supported installer \
                  and verify builder, reviewer and adjudicator readiness; no \
                  shipping allowance or model call is spent while this persists."
                .into(),
        });
    }

    let disks = [("/", i.free_gb_root), ("the gate target", i.free_gb_gate)]
        .into_iter()
        .chain(i.free_gb_elsewhere.iter().map(|(l, gb)| (l.as_str(), Some(*gb))));
    for (label, free) in disks {
        if let Some(gb) = free {
            if gb < t.free_gb_floor {
                out.push(Finding {
                    severity: Severity::Alert,
                    code: "disk-low",
                    detail: format!(
                        "{label} has {gb:.1} GB free, below the {:.0} GB a workspace \
                         test build needs",
                        t.free_gb_floor
                    ),
                    fix: "Automatic cleanup could not restore build headroom. Inspect \
                          `augmentagent disk prune --dry-run` for busy or unmanaged targets."
                        .into(),
                });
            }
        }
    }

    // #1409 — a runaway writer, caught before the floor: a build cache that
    // adds tens of GB between two checks fills the volume within the day.
    for d in &i.disk_drops {
        if d.lost_gb >= t.disk_drop_gb {
            out.push(Finding {
                severity: Severity::Warn,
                code: "disk-shrinking",
                detail: format!(
                    "{} lost {:.0} GB in {:.1} h ({:.1} GB left)",
                    d.label, d.lost_gb, d.hours, d.free_gb
                ),
                fix: "`augmentagent disk prune --dry-run` shows what is cold; \
                      `augmentagent disk status` shows what lives on each filesystem."
                    .into(),
            });
        }
    }

    // #1815 — only pinned, referenced, newest-per-database or evidence
    // material is left, so `deploy snapshot` refuses new rollback points.
    // Deploys still work; this needs an owner decision, not an agent.
    if let Some(b) = &i.snapshot_budget {
        let gib = |v: u64| v as f64 / (1024.0 * 1024.0 * 1024.0);
        let shown: Vec<String> = b.blockers.iter().take(5)
            .map(|(name, why, bytes)| format!("{name} ({why}, {:.1} GiB)", gib(*bytes))).collect();
        let more = b.blockers.len().saturating_sub(5);
        out.push(Finding {
            severity: Severity::Warn,
            code: "snapshot-budget",
            detail: format!(
                "deploy snapshots hold {:.1} GiB against a {:.1} GiB budget and nothing more can be evicted, \
                 so new rollback snapshots are refused; held by: {}{}",
                gib(b.after_bytes), gib(b.budget_bytes), shown.join(", "),
                if more > 0 { format!(" +{more} more") } else { String::new() }
            ),
            fix: "Owner: release an obsolete pin with `augmentagent deploy unpin NAME` \
                  (`augmentagent deploy list` shows pins; check forensic evidence and adopted \
                  rollouts first). Referenced snapshots free up when their process stops. \
                  Do not raise the budget to get past it."
                .into(),
        });
    }

    if let Some(since) = i.red_main_since {
        let hours = (now - since).num_hours();
        if hours >= t.red_main_hours {
            out.push(Finding {
                severity: Severity::Alert,
                code: "red-main-stuck",
                detail: format!(
                    "`main` has been recorded red for {hours} h; every gate is \
                     failing until it clears"
                ),
                fix: "Verify main by hand (`cargo test -p <the named crate>`). If it \
                      is green, the verdict came from an infrastructure failure: \
                      remove autopr-baseline.json and let the loop re-check."
                    .into(),
            });
        }
    }

    for (pr, reason, times) in &i.repeated_refusals {
        let still_open = i.open_prs.as_ref().is_none_or(|open| open.contains(pr));
        if *times >= 2 && still_open {
            out.push(Finding {
                severity: Severity::Warn,
                code: "refusal-loop",
                detail: format!(
                    "PR #{pr} has been refused {times} times for the same reason \
                     ({reason}); each one can cost a daily slot"
                ),
                fix: "A refusal that repeats is deterministic: close the PR or \
                      remove the cause, rather than letting it recur."
                    .into(),
            });
        }
    }

    // #1571 — the unit is not running what the updater builds. A systemd
    // drop-in that overrides ExecStart turns every deploy into a verified
    // bounce back onto the old binary; the stamp is withheld, so this also
    // EXPLAINS `updater-stalled` and must not be reported next to it.
    let pinned = i.running_binary.as_ref().filter(|(running, built)| running != built);
    if let Some((running, built)) = pinned {
        let overrides = if i.unit_dropins.is_empty() {
            "no drop-in is listed, so check the unit's ExecStart and its launcher".to_string()
        } else {
            format!("retire {}", i.unit_dropins.join(", "))
        };
        out.push(Finding {
            severity: Severity::Alert,
            code: "deploy-pinned",
            detail: format!(
                "augmentagent.service is executing {} instead of the binary the updater \
                 builds ({}); every merge since is built and never run",
                running.display(),
                built.display()
            ),
            fix: format!(
                "{overrides}, then `systemctl --user daemon-reload && systemctl --user \
                 restart augmentagent.service`, and confirm /proc/<MainPID>/exe is the \
                 target/release binary (#1571)."
            ),
        });
    }

    if i.deployed_is_current == Some(false) && pinned.is_none() {
        if let Some(lag) = i.deploy_lag_mins.filter(|l| *l >= t.deploy_lag_mins) {
            out.push(Finding {
                severity: Severity::Alert,
                code: "updater-stalled",
                detail: format!(
                    "the daemon has been running code {lag} min older than origin/main; \
                     merges are landing but not reaching the box"
                ),
                fix: "Check `update.log`. A diverged deploy checkout is the usual \
                      cause — the updater now preserves and resets by itself, so a \
                      persistent stall means a dirty tree or a failing build."
                    .into(),
            });
        }
    }

    // #2468 — the owner moved the pin and the updater has not installed it.
    if let Some(pin) = i.autoship_pin.as_ref().filter(|p| p.pending()) {
        out.push(Finding {
            severity: Severity::Warn,
            code: "autoship-pin-pending",
            detail: format!(
                "the auto-ship worker is pinned to {} but its installed build is {}; \
                 it keeps running the installed build until the pinned one is built",
                pin.pinned, pin.installed.as_deref().unwrap_or("none")
            ),
            fix: "Check `update.log` for AUTOSHIP PIN lines; `scripts/autoship-pin.sh status` \
                  shows the pin. A failed pinned build retries every updater tick."
                .into(),
        });
    }

    if let Some(error) = &i.merge_allowance_error {
        out.push(Finding { severity: Severity::Alert, code: "merge-accounting-unavailable",
            detail: format!("Cannot read authoritative merge allowance: {error}"),
            fix: "Inspect the workflow store and restore access; never reset the ledger to regain capacity.".into() });
    }
    if let Some(a) = i.merge_allowance {
        if a.last_merged_at_ms.is_none() {
            out.push(Finding { severity: Severity::Warn, code: "autonomous-progress-unproven",
                detail: "No confirmed autonomous merge is recorded since allowance activation; main commits do not prove autoship progress.".into(),
                fix: "Check provider readiness and workflow blockers; verify an accepted autonomous merge receipt.".into() });
        }
        // Without the dispatch ledger, fall back to the conservative oldest hold.
        if i.merge_unresolved_holds.is_none()
            && a.oldest_pending_at_ms.is_some_and(|at| now.timestamp_millis().saturating_sub(at) >= 15 * 60_000) {
            out.push(Finding { severity: Severity::Alert, code: "merge-reconciliation-required",
                detail: format!("{} pending merge capacity hold(s); oldest unresolved for at least 15 minutes. These are not confirmed shipments.", a.pending),
                fix: "Inspect the durable merge intent and remote evidence before resolving; do not replay an uncertain mutation.".into() });
        }
    }
    // #1705 — ambiguity starts when the remote mutation was authorized.
    if let Some(holds) = &i.merge_unresolved_holds {
        use crate::autoship_workflow::merge_escalation as escalation;
        let overdue = escalation::overdue_merge_holds(holds, now.timestamp_millis());
        if !overdue.is_empty() {
            out.push(Finding { severity: Severity::Alert, code: "merge-reconciliation-required",
                detail: escalation::merge_escalation_detail(&overdue, now.timestamp_millis()),
                fix: escalation::merge_escalation_fix(&overdue, i.merge_store_path.as_deref()) });
        }
    }

    // #1708 — a fresh provider hold no longer masks this: a hold that keeps
    // recurring for days is the fault, so it escalates rather than excuses.
    if let (Some(last), Some(days)) = (last_autonomous, stalled_days) {
        out.push(Finding {
            severity: if held_recently || config_fault.is_some() { Severity::Alert } else { Severity::Warn },
            code: "no-progress",
            detail: if held_recently {
                format!(
                    "no confirmed autonomous merge for {days} days (last {}) while \
                     the build lane keeps being held on provider availability",
                    last.format("%Y-%m-%d")
                )
            } else {
                format!(
                    "no confirmed autonomous merge for {days} days (last {})",
                    last.format("%Y-%m-%d")
                )
            },
            fix: "Read the last few `auto-PR:` lines in stderr.log — the loop \
                  records why each run ended."
                .into(),
        });
    }

    // #1708 — unknown inventory is never green. Complete only proves every
    // nonterminal workflow has a durable S event; it says nothing about
    // eligible issues not yet admitted, so it never suppresses other rules.
    match &i.workflow_progress {
        None if i.workflow_progress_error.is_none() => {}
        None => out.push(Finding { severity: Severity::Warn, code: "workflow-inventory-unknown",
            detail: format!("Workflow runtime events could not be read ({}); active work and idleness are unknown.",
                i.workflow_progress_error.as_deref().unwrap_or_default()),
            fix: "Check the worker's workflow store and effective configuration; do not treat silence as idle.".into() }),
        Some(p) if !p.inventory_complete => out.push(Finding { severity: Severity::Warn, code: "workflow-inventory-unknown",
            detail: format!("Workflow inventory is incomplete: {} workflow(s) have durable runtime events, but at least one nonterminal workflow has none (legacy or unprojected). Idleness and stalls cannot be proven for it.", p.events.len()),
            fix: "Inspect nonterminal workflows with `augmentagent autopr status`; their next real transition records an event.".into() }),
        Some(_) => {}
    }

    // #1708 — review and CI blockers, each its own finding; pending CI or
    // pending review is ordinary waiting and only appears in the report.
    if let Some(progress) = &i.workflow_progress {
        let blocked = blocked_workflows(progress);
        for code in ["blocked-ci-failed", "blocked-ci-unknown", "blocked-review-rejected", "blocked-review-expired", "blocked-review-recovering"] {
            let rows: Vec<String> = blocked.iter().filter(|b| b.3 == Some(code))
                .map(|(id, stage, why, _, wake)| format!("{id} ({stage}): {why}; wakes: {wake}")).collect();
            if rows.is_empty() { continue; }
            out.push(Finding {
                severity: Severity::Warn,
                code,
                detail: rows.iter().take(5).cloned().collect::<Vec<_>>().join("; "),
                fix: match code {
                    "blocked-ci-failed" => "CI repair (C) owns the next attempt; a new head then needs fresh CI and independent review.",
                    "blocked-ci-unknown" => "CI evidence is unavailable; it is never treated as passing. Restore the evidence source.",
                    "blocked-review-rejected" => "A builder revision is required, followed by a fresh independent review of the new head.",
                    "blocked-review-expired" => "The approval no longer matches the current head or main; a re-review of the current head is required.",
                    _ => "Review evidence recovery is in progress; no approval is reused until it completes.",
                }.into(),
            });
        }
    }

    // #1708 — S's persisted per-stage inactivity deadline is the primary
    // stall signal. Waits suspend S's clock (no deadline), heartbeats never
    // extend it; health only reads the effective persisted threshold.
    if let Some(progress) = &i.workflow_progress {
        let late: Vec<String> = progress.activities.iter()
            .filter(|(_, a)| a.expired(now.timestamp_millis()))
            .map(|(id, a)| {
                let stage = serde_json::to_value(a.stage).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
                let budget = a.inactivity_budget_ms.map_or("unknown".into(), |ms| format!("{} min", ms / 60_000));
                let deadline = a.inactivity_deadline_at.and_then(DateTime::from_timestamp_millis)
                    .map_or("unknown".into(), |at| at.format("%Y-%m-%d %H:%MZ").to_string());
                format!("{id} ({stage}: {budget} budget passed at {deadline}; reason {})", a.reason_code)
            })
            .collect();
        if !late.is_empty() {
            out.push(Finding {
                severity: Severity::Alert,
                code: "stage-inactivity-deadline",
                detail: format!("{} workflow(s) passed their stage inactivity deadline: {}", late.len(), late.iter().take(5).cloned().collect::<Vec<_>>().join("; ")),
                fix: "Inspect with `augmentagent autopr status --workflow ID`. The stage made no meaningful progress within its budget; heartbeats do not extend it.".into(),
            });
        }
    }

    // #1708 — liveness is S's durable meaningful progress, not heartbeats or
    // log lines. Waiting workflows (owner pause, quota, capacity, dependency,
    // configuration) are reported by their own blockers, not as stalls.
    if let Some(progress) = &i.workflow_progress {
        use augmentagent_channel_core::autoship_workflow_contract::WorkflowOutcome as O;
        let stale: Vec<String> = progress.events.iter()
            .filter(|e| !matches!(e.outcome, O::DependencyWait | O::QuotaWait | O::CapacityWait | O::ConfigurationFault))
            .filter(|e| e.last_meaningful_progress_at_ms > 0)
            .filter_map(|e| {
                let mins = (now.timestamp_millis() - e.last_meaningful_progress_at_ms) / 60_000;
                (mins >= t.workflow_progress_stale_mins).then(|| {
                    let stage = serde_json::to_value(e.stage).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
                    format!("{} ({stage}: {}; last useful progress {} min ago)", e.workflow_id, e.reason_code, mins)
                })
            })
            .collect();
        if !stale.is_empty() {
            out.push(Finding {
                severity: Severity::Alert,
                code: "workflow-progress-stale",
                detail: format!("{} active workflow(s) without useful progress: {}. Heartbeats and log activity do not count.",
                    stale.len(), stale.iter().take(5).cloned().collect::<Vec<_>>().join("; ")),
                fix: "Inspect each with `augmentagent autopr status --workflow ID`; a live lease without a recorded gate or guarded step is stuck, not slow.".into(),
            });
        }
        // #2373 — a capacity wait is a wait, never a permanent park.
        let capacity: Vec<String> = progress.events.iter()
            .filter(|e| matches!(e.outcome, O::CapacityWait))
            .filter_map(|e| {
                let since = progress.capacity_waits.iter().find(|(id, _)| *id == e.workflow_id)?.1;
                let mins = (now.timestamp_millis() - since) / 60_000;
                (mins >= t.capacity_wait_stale_mins).then(|| {
                    let stage = serde_json::to_value(e.stage).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
                    format!("{} ({stage}: {}; waiting {} min)", e.workflow_id, e.reason_code, mins)
                })
            })
            .collect();
        if !capacity.is_empty() {
            out.push(Finding {
                severity: Severity::Alert,
                code: "capacity-wait-stale",
                detail: format!("{} workflow(s) in a capacity wait past {} min: {}",
                    capacity.len(), t.capacity_wait_stale_mins, capacity.iter().take(5).cloned().collect::<Vec<_>>().join("; ")),
                fix: "No provider has served these for hours. Check `codex login status` / `claude` on the worker, `AUGMENTAGENT_AUTOPR_REVIEWERS`, and the reasoner-cooldowns.json file in the autoship state dir.".into(),
            });
        }
    }

    // #1037 — drafts held because no independent review is possible. From
    // outside this looks like a wedged loop: a draft that never moves, ticks
    // that end with nothing. It is neither broken nor spending, and which of
    // the three reasons holds it decides who does what, so each gets its fix.
    let held: Vec<&(u64, String, String, u32)> = i
        .unreviewable_drafts
        .iter()
        .filter(|(pr, ..)| i.open_prs.as_ref().is_none_or(|open| open.contains(pr)))
        .collect();
    if !held.is_empty() {
        let budget = crate::self_improve::REVIEW_UNAVAILABLE_ALERT_DAYS;
        let which = held
            .iter()
            .map(|(pr, _, reason, days)| format!("#{pr} {reason} (waiting {days} days)"))
            .collect::<Vec<_>>()
            .join("; ");
        let mut fixes: Vec<&str> = Vec::new();
        for (_, code, ..) in &held {
            let fix = match code.as_str() {
                "provenance-unknown" => {
                    "provenance unknown: a human reviews it and merges or closes it, since the \
                     loop cannot vouch for any model's review of it"
                }
                "reviewer-latched" => "reviewer latched: nothing to do, it retries after the reset",
                "review-evidence-budget" => {
                    "review evidence exceeds its bounded budget: decompose the evidence before retrying"
                }
                "review-recovery-required" => {
                    "review evidence or controller recovery required: inspect the protected failure before retrying"
                }
                "review-main-advanced" => {
                    "main advanced: preserved work is queued for integration and fresh verification"
                }
                "no-reviewer-capacity" => {
                    "no reviewer capacity: check `augmentagent doctor` and \
                     `augmentagent reasoner-selftest`"
                }
                _ => "review unavailable: inspect the recorded controller blocker before retrying",
            };
            if !fixes.contains(&fix) {
                fixes.push(fix);
            }
        }
        out.push(Finding {
            severity: if held.iter().any(|(_, _, _, days)| *days >= budget) {
                Severity::Alert
            } else {
                Severity::Warn
            },
            code: "review-held",
            detail: format!(
                "these drafts are awaiting independent review completion: {which}. Drafts remain queued for recovery; \
                 waits of {budget} days or more are escalated."
            ),
            fix: fixes.join(". "),
        });
    }

    let policy_held: Vec<_> = i.policy_held_drafts.iter()
        .filter(|(pr, _)| i.open_prs.as_ref().is_none_or(|open| open.contains(pr)))
        .collect();
    if !policy_held.is_empty() {
        out.push(Finding {
            severity: Severity::Warn,
            code: "policy-held",
            detail: format!("Approved PRs held without billed rebuild/review: {}",
                policy_held.iter().map(|(pr, reason)| format!("#{pr}: {reason}")).collect::<Vec<_>>().join("; ")),
            fix: "Free reconciliation rechecks the named dependency. A changed head requires fresh review; changed policy can release the existing approval.".into(),
        });
    }
    let stale: Vec<String> = i
        .draft_ages_days
        .iter()
        // A held draft is already reported, with its reason, just above.
        .filter(|(pr, _)| !held.iter().any(|(h, ..)| h == pr))
        .filter(|(pr, _)| !policy_held.iter().any(|(h, _)| h == pr))
        .filter(|(_, d)| *d >= t.draft_stale_days)
        .map(|(pr, d)| format!("#{pr} ({d}d)"))
        .collect();
    if !stale.is_empty() {
        out.push(Finding {
            severity: Severity::Warn,
            code: "draft-stale",
            detail: format!("agent drafts open with no resolution: {}", stale.join(", ")),
            fix: "Each is a run's work nobody will finish; merge, take over, or close."
                .into(),
        });
    }

    if let Some(b) = i.global_model_budget.filter(|b| b.exhausted()) {
        out.push(Finding {
            severity: Severity::Warn,
            code: "global-model-budget-exhausted",
            detail: format!("{}. No new paid autoship work starts; merges and finalize continue.", global_budget_line(&b)),
            fix: "Wait for the rolling window to reopen, or raise AUTOSHIP_GLOBAL_DAILY_MODEL_CALLS deliberately.".into(),
        });
    }

    out.sort_by(|a, b| b.severity.cmp(&a.severity));
    out
}

/// #2467 — the global model budget as `autopr health` prints it.
pub(crate) fn global_budget_line(b: &crate::autoship_workflow::GlobalModelBudget) -> String {
    let reopens = b.reopens_at_ms.and_then(DateTime::from_timestamp_millis)
        .map(|at| format!("; reopens {}", at.format("%Y-%m-%d %H:%M UTC"))).unwrap_or_default();
    format!("global model calls (rolling 24h): {} of {} used; remaining: {}{reopens}", b.used, b.cap, b.remaining())
}

/// One Discord/stdout message for a set of findings. `None` when healthy —
/// a watchdog that pings on every clean run trains you to ignore it.
/// #1215 — the text output: the report (or the healthy line), then today's
/// budget, which is the first thing a reader asks when nothing shipped.
pub fn render_text(findings: &[Finding], i: &HealthInputs) -> String {
    let mut out = report(findings).unwrap_or_else(|| "✓ auto-PR loop healthy".to_string());
    if let Some(pin) = &i.autoship_pin {
        out.push_str(&format!("\n{}", pin.line()));
    }
    if let Some(r) = i.merge_allowance {
        out.push_str(&format!("\nconfirmed auto-merges today (UTC): {} of {}; remaining allowance: {}; pending capacity holds: {}; available to dispatch: {}",
            r.confirmed, r.cap, r.remaining, r.pending, r.available));
        if let Some(now) = i.now_or_epoch {
            out.push_str(&format!("\n{}", crate::autoship_workflow::merge_escalation::allowance_clock_line(
                now, r.last_merged_at_ms, &chrono::Local)));
        }
    } else if let Some(error) = &i.merge_allowance_error {
        out.push_str(&format!("\nmerge allowance unavailable: {error}"));
    }
    out.push_str(&match &i.workflow_progress {
        None if i.workflow_progress_error.is_none() => String::new(),
        None => "\nworkflows: unknown (inventory unreadable)".to_string(),
        Some(p) if !p.inventory_complete => format!("\nworkflows: {} with events; inventory incomplete", p.events.len()),
        Some(p) if p.events.is_empty() => "\nworkflows: idle (0 active; inventory complete)".to_string(),
        Some(p) => format!("\nworkflows: {} active; inventory complete", p.events.len()),
    });
    if let Some(progress) = &i.workflow_progress {
        for (id, stage, why, _, wake) in blocked_workflows(progress).iter().take(20) {
            out.push_str(&format!("\n  blocked: {id} ({stage}): {why}; wakes: {wake}"));
        }
    }
    if let Some(b) = i.global_model_budget {
        out.push_str(&format!("\n{}", global_budget_line(&b)));
    }
    if let Some(groups) = &i.gave_up_by_reason {
        let total: u32 = groups.iter().map(|(_, n)| n).sum();
        out.push_str(&format!("\ngave-up by reason ({total}):"));
        for (code, n) in groups {
            out.push_str(&format!("\n  {n:>4}  {code}"));
        }
    }
    out
}

pub fn report(findings: &[Finding]) -> Option<String> {
    if findings.is_empty() {
        return None;
    }
    let alerts = findings
        .iter()
        .filter(|f| f.severity == Severity::Alert)
        .count();
    let mut s = if alerts > 0 {
        format!("🚨 auto-PR loop unhealthy — {alerts} alert(s)\n")
    } else {
        "⚠️ auto-PR loop is running but wasting itself\n".to_string()
    };
    for f in findings {
        s.push_str(&format!(
            "\n**{} {}** — {}\n↳ {}\n",
            f.severity.as_str(),
            f.code,
            f.detail,
            f.fix
        ));
    }
    Some(s)
}

// ---------------------------------------------------------------------------
// Collection
// ---------------------------------------------------------------------------

/// Drop ANSI SGR sequences. The daemon writes coloured tracing output, so a
/// raw log line carries escapes in the middle of the text — they broke both
/// timestamp parsing and the refusal grouping until this existed.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // CSI is `ESC [ <params> <final byte in @..~>`. The `[` is itself in
        // that range, so it must be consumed BEFORE scanning for the final
        // byte or the sequence ends on its own introducer.
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // A two-character escape: drop both.
            Some(_) => {}
            None => break,
        }
    }
    out
}

/// The daemon's tracing lines begin with an RFC3339 timestamp, possibly
/// behind a colour escape.
pub fn line_timestamp(line: &str) -> Option<DateTime<Utc>> {
    let cleaned = strip_ansi(line);
    let tok = cleaned.split_whitespace().next()?;
    DateTime::parse_from_rfc3339(tok)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Most recent timestamp on a line containing `needle`.
pub fn last_timestamp_with(log: &str, needle: &str) -> Option<DateTime<Utc>> {
    log.lines()
        .rev()
        .find(|l| l.contains(needle))
        .and_then(line_timestamp)
}

/// Typed admission/configuration reasons the worker reports when a build
/// tick cannot start. Each names configuration, not a transient fault.
const CONFIG_FAULT_MARKERS: [&str; 4] = [
    "execution-readiness-blocked",
    "workflow-role:",
    "workflow-deployment:",
    "workflow-resource:declaration-missing",
];

/// #1708 — the most recent `auto-PR tick failed:` line whose reason is a
/// typed configuration fault, with that reason (bounded for display).
pub fn last_config_fault(log: &str) -> Option<(DateTime<Utc>, String)> {
    log.lines().rev().find_map(|raw| {
        let line = strip_ansi(raw);
        let (_, reason) = line.split_once("auto-PR tick failed: ")?;
        if !CONFIG_FAULT_MARKERS.iter().any(|marker| reason.contains(marker)) {
            return None;
        }
        Some((line_timestamp(&line)?, reason.trim().chars().take(300).collect()))
    })
}

/// `(pr, reason, count)` for resume refusals — the signature of a loop that
/// is spending slots to reach the same verdict again and again.
///
/// Only refusals at or after `since` count. The log tail spans days, so an
/// unbounded scan keeps reporting a PR that was closed last week — and a
/// watchdog that alerts on solved problems is one you learn to ignore. A
/// line with no parsable timestamp is skipped for the same reason.
pub fn scan_repeated_refusals(log: &str, since: DateTime<Utc>) -> Vec<(u64, String, u32)> {
    let mut seen: std::collections::BTreeMap<(u64, String), u32> = Default::default();
    for raw in log.lines() {
        let line = strip_ansi(raw);
        match line_timestamp(&line) {
            Some(ts) if ts >= since => {}
            _ => continue,
        }
        let Some(rest) = line.split("PR #").nth(1) else {
            continue;
        };
        let Some((num, tail)) = rest.split_once(": ") else {
            continue;
        };
        let Ok(pr) = num.trim().parse::<u64>() else {
            continue;
        };
        if !(tail.contains("resume refused") || tail.contains("resume skipped")) {
            continue;
        }
        // Normalise away the trailing run counters so identical verdicts group.
        let tail = tail.split_once(" attempts_today").map_or(tail, |(reason, _)| reason);
        let reason = tail
            .split(" runs_today")
            .next()
            .unwrap_or(tail)
            .trim()
            .trim_end_matches([';', ','])
            .to_string();
        *seen.entry((pr, reason)).or_insert(0) += 1;
    }
    seen.into_iter()
        .map(|((pr, reason), n)| (pr, reason, n))
        .collect()
}

fn state_dir() -> PathBuf {
    augmentagent_channel_core::state_dir::state_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn free_gb(path: &Path) -> Option<f64> {
    // `-P` is the POSIX layout both GNU and BSD df print (#1079: macOS df has
    // no `--output`): the fourth column of the data line is available KB.
    let out = std::process::Command::new("df")
        .args(["-P", "-k"])
        .arg(path)
        .output()
        .ok()?;
    parse_df_avail_kb(&String::from_utf8_lossy(&out.stdout)).map(|kb| kb / 1024.0 / 1024.0)
}

fn parse_df_avail_kb(text: &str) -> Option<f64> {
    text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()
}

fn daemon_active() -> bool {
    if crate::platform::ServiceManager::detect().is_launchd() {
        return crate::platform::unit_is_active("augmentagent.service") == Some(true);
    }
    std::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "augmentagent.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The cache's current red-`main` record: the commit it judged, the durable
/// "red since" stamp (#1171) when the loop wrote one, and the file mtime as the
/// pre-#1171 fallback. `None` when the cache does not record `main` red.
#[derive(Debug, Clone)]
struct BaselineRed {
    sha: String,
    red_since: Option<DateTime<Utc>>,
    mtime: DateTime<Utc>,
}

/// Read [`BaselineRed`] from `autopr-baseline.json`. A record counts as red
/// when it has failing tests OR a gate error (`main` did not build).
fn read_baseline_red(dir: &Path) -> Option<BaselineRed> {
    let p = dir.join("autopr-baseline.json");
    let raw = std::fs::read_to_string(&p).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let failing = v.get("failing").and_then(|f| f.as_array()).map(|a| !a.is_empty());
    let build_err = v.get("gate_err").map(|g| !g.is_null());
    if failing != Some(true) && build_err != Some(true) {
        return None;
    }
    let sha = v
        .get("sha")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();
    let red_since = v
        .get("red_since")
        .and_then(|s| s.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc));
    let mtime = std::fs::metadata(&p).ok()?.modified().ok()?;
    Some(BaselineRed {
        sha,
        red_since,
        mtime: DateTime::<Utc>::from(mtime),
    })
}

/// When `main` went red, for the `red-main-stuck` rule — the durable stamp
/// when present, else the file mtime (#1171). A verdict cached for a commit
/// that is no longer `origin/main` is stale: `main`'s current state is unknown
/// until the loop re-checks, so it is NOT reported as red — reporting it would
/// alert on history, or on a commit that may since have gone green.
fn resolve_red_since(red: Option<BaselineRed>, current_main: Option<&str>) -> Option<DateTime<Utc>> {
    let red = red?;
    match current_main {
        // The verdict is about the main we have right now: trust it, and prefer
        // the durable stamp over the mtime the loop resets on every rewrite.
        Some(cur) if cur == red.sha => Some(red.red_since.unwrap_or(red.mtime)),
        // A superseded commit: the verdict is history, not the present state.
        Some(_) => None,
        // Offline / unknowable main: best-effort rather than going blind.
        None => Some(red.red_since.unwrap_or(red.mtime)),
    }
}

/// `origin/main` as this checkout already knows it. No fetch — the watchdog
/// reads state, it does not move refs. `None` when git cannot answer.
fn current_origin_main(repo_root: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "origin/main"])
        .current_dir(repo_root)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

/// Every open PR number, or `None` when `gh` could not be asked — unknown
/// must not silence a real finding.
fn open_pr_numbers() -> Option<Vec<u64>> {
    let out = std::process::Command::new("gh")
        .args(["pr", "list", "--state", "open", "--limit", "100", "--json", "number"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(
        v.as_array()?
            .iter()
            .filter_map(|p| p.get("number")?.as_u64())
            .collect(),
    )
}

fn open_draft_ages(now: DateTime<Utc>) -> Vec<(u64, i64)> {
    let out = std::process::Command::new("gh")
        .args([
            "pr", "list", "--state", "open", "--limit", "50", "--json",
            "number,isDraft,headRefName,createdAt",
        ])
        .output()
        .ok();
    let Some(out) = out.filter(|o| o.status.success()) else {
        return Vec::new();
    };
    let v: serde_json::Value = match serde_json::from_slice(&out.stdout) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    v.as_array()
        .map(|a| {
            a.iter()
                .filter(|p| p.get("isDraft").and_then(|d| d.as_bool()) == Some(true))
                .filter(|p| {
                    p.get("headRefName")
                        .and_then(|h| h.as_str())
                        .is_some_and(|h| h.starts_with("agent-fix/"))
                })
                .filter_map(|p| {
                    let n = p.get("number")?.as_u64()?;
                    let created = p.get("createdAt")?.as_str()?;
                    let dt = DateTime::parse_from_rfc3339(created).ok()?;
                    Some((n, (now - dt.with_timezone(&Utc)).num_days()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Is the deployed build at `origin/main`, and if not, how stale is it?
/// Measured from the commit date of what is deployed, so the answer does not
/// depend on when the updater last ran.
fn deploy_state(repo_root: &Path, state_dir: &Path) -> (Option<bool>, Option<i64>) {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(repo_root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let Some(remote) = git(&["rev-parse", "origin/main"]) else {
        return (None, None);
    };
    let Ok(built) = std::fs::read_to_string(state_dir.join("built-commit")) else {
        return (None, None);
    };
    let built = built.trim().to_string();
    if built.is_empty() {
        return (None, None);
    }
    if built == remote {
        return (Some(true), Some(0));
    }
    // Age of the deployed commit, not of the stamp file: a rebuild that never
    // happened leaves the stamp fresh and the code old.
    let lag = git(&["log", "-1", "--format=%cI", &built])
        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| (Utc::now() - d.with_timezone(&Utc)).num_minutes());
    (Some(false), lag)
}

/// #2468 — the recorded pin (`~/.config/augmentagent/autoship-pin`), the
/// build the worker has installed, and how far `origin/main` is ahead.
fn autoship_pin_state(repo_root: &Path, config_dir: &Path, state_dir: &Path) -> Option<AutoshipPin> {
    let read = |path: PathBuf| {
        std::fs::read_to_string(path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    };
    let pinned = read(config_dir.join("autoship-pin"))?;
    let installed = read(state_dir.join("autoship-pinned-built"));
    let mut pin = AutoshipPin { pinned, installed, main_ahead: None };
    if pin.is_sha() {
        pin.main_ahead = std::process::Command::new("git")
            .args(["rev-list", "--count", &format!("{}..origin/main", pin.pinned)])
            .current_dir(repo_root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok());
    }
    Some(pin)
}

fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join("augmentagent")
}

/// #1571 — a binary rebuilt under a running process reads as
/// `/path (deleted)`; that is a pending restart, not a different binary.
fn strip_deleted(exe: PathBuf) -> PathBuf {
    let s = exe.to_string_lossy();
    match s.strip_suffix(" (deleted)") {
        Some(base) => PathBuf::from(base),
        None => exe,
    }
}

/// #1571 — the drop-ins among `paths` that override `ExecStart`. Only those
/// are worth naming: an `Environment=` drop-in is legitimate configuration.
fn exec_override_dropins(paths: &str) -> Vec<String> {
    paths
        .split_whitespace()
        .filter(|p| {
            std::fs::read_to_string(p)
                .map(|body| body.lines().any(|l| l.trim_start().starts_with("ExecStart=")))
                .unwrap_or(false)
        })
        .map(str::to_string)
        .collect()
}

/// #1571 — what `augmentagent.service` is executing versus what the updater
/// builds, plus the drop-ins that override its `ExecStart`. The expected
/// binary is resolved against the UNIT's working directory (the deploy
/// checkout), not the caller's: `autopr-health` run from a worktree with its
/// own build must not call the deploy pinned. systemd + `/proc` only;
/// anything unreadable is `None`, never a finding.
fn running_binary(repo_root: &Path) -> (Option<(PathBuf, PathBuf)>, Vec<String>) {
    if crate::platform::ServiceManager::detect().is_launchd() {
        return (None, Vec::new());
    }
    let show = |prop: &str| {
        std::process::Command::new("systemctl")
            .args(["--user", "show", "augmentagent.service", "-p", prop, "--value"])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let dropins = show("DropInPaths")
        .map(|s| exec_override_dropins(&s))
        .unwrap_or_default();
    let pair = (|| {
        let pid: u32 = show("MainPID")?.parse().ok().filter(|p| *p > 0)?;
        let running = strip_deleted(std::fs::read_link(format!("/proc/{pid}/exe")).ok()?);
        let deploy_root = show("WorkingDirectory")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| repo_root.to_path_buf());
        let built = deploy_root.join("target/release/augmentagent").canonicalize().ok()?;
        Some((running, built))
    })();
    (pair, dropins)
}

/// Project numeric capacity measurements without private paths or native IDs.
fn native_capacity_detail(report:&serde_json::Value)->Option<(bool,String)> {
    if report["live_verified"]!=false {return None;}
    let status=report["status"].as_str()?;
    if !matches!(status,"capacity-observed"|"capacity-exhausted") {return None;}
    let retained=report["retained_sessions"].as_u64()?;
    let additional=report["additional_sessions"].as_u64()?;
    let required=report["required_reserved_bytes"].as_u64()?;
    let budget=report["max_state_bytes"].as_u64()?;
    let free=report["filesystem_available_bytes"].as_u64()?;
    let blockers=report["blockers"].as_array()?.iter().map(|value|value.as_str()).collect::<Option<Vec<_>>>()?;
    if blockers.iter().any(|b|!matches!(*b,"session-count"|"reserved-bytes"|"stored-bytes"|"filesystem-free-bytes"))
        || (status=="capacity-exhausted")==blockers.is_empty() {return None;}
    let gib=1024u64.pow(3) as f64;
    Some((!blockers.is_empty(),format!("{retained} retained + {additional} additional native sessions require {:.2} GiB reservations against {:.2} GiB budget; {:.2} GiB filesystem available; storage blockers: {}.",
        required as f64/gib,budget as f64/gib,free as f64/gib,if blockers.is_empty(){"none".into()}else{blockers.join(", ")})))
}

fn capacity_finding(i:&HealthInputs)->Option<Finding> {
    let waiting=i.resource_capacity_waits.unwrap_or(0);
    let wait_detail=i.resource_capacity_waits.map(|n|format!("{n} workflow(s) waiting on resource capacity."))
        .unwrap_or_else(||"Workflow wait count unavailable.".into());
    let fix="Inspect native capacity and the workflow's resource refusal. Free disk and reservation budget are separate limits. Preserve owner holds, reservations and accounting; confirm real workflow progress after any approved recovery.".to_owned();
    if i.resource_capacity_wait_error {
        return Some(Finding{severity:Severity::Alert,code:"capacity-state-unavailable",
            detail:"Protected workflow capacity waits could not be read; no healthy queue count is established.".into(),fix});
    }
    match i.native_state_capacity.as_ref().and_then(native_capacity_detail) {
        Some((true,detail))=>Some(Finding{severity:if waiting>0 {Severity::Alert}else{Severity::Warn},code:"native-state-capacity",
            detail:format!("{detail} {wait_detail}"),fix}),
        Some((false,detail)) if waiting>0=>Some(Finding{severity:Severity::Alert,code:"resource-capacity-waiting",
            detail:format!("{waiting} workflow(s) still waiting on resource capacity. {detail} Storage headroom alone does not prove workflow readiness or recovery."),fix}),
        Some((false,detail)) if i.resource_capacity_waits.is_none()=>Some(Finding{severity:Severity::Warn,code:"capacity-state-unavailable",
            detail:format!("{wait_detail} {detail} Storage headroom does not establish queue health."),fix}),
        None if waiting>0 || i.native_state_capacity.is_some()=>Some(Finding{severity:if waiting>0 {Severity::Alert}else{Severity::Warn},code:"native-capacity-unobserved",
            detail:format!("Native capacity observation unavailable. {wait_detail} No headroom or readiness is established."),fix}),
        _=>None,
    }
}

/// #1658 — the monitoring probe is a loopback GET; a gateway that cannot
/// answer it in seconds is already the finding.
const GATEWAY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// #1658 — probe `GET /api/monitoring/health` while routing is not direct.
/// The access token travels in the header and nothing from the response or
/// the transport error is echoed verbatim: a finding carries no secret.
async fn probe_gateway_health(
    config: &augmentagent_channel_core::model_router::RouterConfig,
) -> Option<GatewayHealth> {
    if !config.enabled() {
        return None;
    }
    let url = format!("{}/api/monitoring/health", config.base_url.trim_end_matches("/v1"));
    let probe = match reqwest::Client::new()
        .get(&url)
        .bearer_auth(&config.api_key)
        .timeout(GATEWAY_PROBE_TIMEOUT)
        .send()
        .await
    {
        Err(e) if e.is_timeout() => {
            GatewayProbe::Unreachable("the monitoring endpoint did not answer in time".into())
        }
        Err(e) if e.is_connect() => {
            GatewayProbe::Unreachable("the gateway refused the monitoring connection".into())
        }
        Err(_) => GatewayProbe::Unreachable("the monitoring endpoint could not be reached".into()),
        Ok(response) if response.status() != reqwest::StatusCode::OK => {
            GatewayProbe::Status(response.status().as_u16())
        }
        Ok(response) => match response.json::<serde_json::Value>().await {
            Ok(body) => classify_monitoring(&body),
            Err(_) => {
                GatewayProbe::Unreachable("the monitoring response was not readable JSON".into())
            }
        },
    };
    Some(GatewayHealth { mode: config.mode.clone(), probe })
}

/// Both metrics come from one verified worker-selected store; no initialization.
struct WorkflowMetrics {
    allowance:Option<crate::autoship_workflow::MergeAllowance>,
    allowance_error:Option<String>,
    unresolved_holds:Option<Vec<crate::autoship_workflow::UnresolvedMergeHold>>,
    capacity_waits:Option<u64>,
    capacity_wait_error:bool,
    global_model_budget:Option<crate::autoship_workflow::GlobalModelBudget>,
}
fn workflow_metrics(config:&crate::autoship_deployment::WorkerWorkflowConfiguration,now:i64)
    ->anyhow::Result<WorkflowMetrics> {
    let store=crate::autoship_workflow::WorkflowStore::open_read_only(&config.path)?
        .ok_or_else(||anyhow::anyhow!("worker workflow store is missing"))?;
    let (allowance,allowance_error)=match store.merge_allowance(now,config.daily_cap) {
        Ok(value)=>(Some(value),None),Err(_)=>(None,Some("worker merge allowance unavailable".into())),
    };
    let unresolved_holds=store.unresolved_merge_holds().ok();
    let (capacity_waits,capacity_wait_error)=match store.resource_capacity_wait_count() {
        Ok(value)=>(Some(value),false),Err(_)=>(None,true),
    };
    let global_model_budget=store.global_model_budget(now).ok();
    Ok(WorkflowMetrics{allowance,allowance_error,unresolved_holds,capacity_waits,capacity_wait_error,global_model_budget})
}

/// Gather everything the rules need from this box.
pub async fn collect(repo_root: &Path) -> HealthInputs {
    let now = Utc::now();
    let dir = state_dir();
    // #1413 — right after a rotation the live log is nearly empty; the tail
    // of the rotated one keeps the last hours in view.
    let log = crate::log_rotate::tail_with_rotated(&dir.join("stderr.log"), 4 * 1024 * 1024)
        .unwrap_or_default();
    let gate_dir = crate::disk::gate_target_dir();

    let deploy = deploy_state(repo_root, &dir);
    let (running_binary, unit_dropins) = running_binary(repo_root);
    // #1409 — everything beyond `/` and the gate cache, de-duplicated by
    // mount, plus how fast each is shrinking since the last check.
    let filesystems = crate::disk::read_filesystems(repo_root);
    let already = [Path::new("/"), gate_dir.as_path()].map(crate::disk::device_id);
    let free_gb_elsewhere = filesystems
        .iter()
        .filter(|r| !already.contains(&Some(r.dev)))
        .map(|r| (r.label(), r.free_gb))
        .collect();
    let disk_drops = crate::disk::fs_drops(
        &crate::disk::load_readings(),
        &filesystems,
        now,
        0.0,
        DISK_DROP_WINDOW_HOURS,
    );
    crate::disk::save_readings(&filesystems, now);
    // #1658 — a missing or unreadable router configuration is direct routing
    // as far as this rule is concerned: quiet, never an outage.
    let gateway_health = match augmentagent_channel_core::model_router::load() {
        Ok(Some(config)) => probe_gateway_health(&config).await,
        _ => None,
    };
    let mut merge_store_path=None;
    let mut workflow_progress=None;
    let mut workflow_progress_error=None;
    let mut global_model_budget=None;
    let (merge_allowance,merge_allowance_error,merge_unresolved_holds,native_state_capacity,resource_capacity_waits,resource_capacity_wait_error)=
        match crate::autoship_deployment::worker_workflow_configuration().await {
        Ok(config)=>{
            merge_store_path=Some(config.path.clone());
            workflow_progress=workflow_progress_at(&config.path,now.timestamp_millis());
            if workflow_progress.is_none() {workflow_progress_error=Some("worker workflow events unavailable".into());}
            let native=config.native_policy.as_deref().map(|path| {
                serde_json::to_value(augmentagent_channel_core::native_vm::state_capacity::inspect_at(Some(path)))
                    .expect("native capacity report serializes")
            });
            match workflow_metrics(&config,now.timestamp_millis()) {
                Ok(metrics)=>{global_model_budget=metrics.global_model_budget;(metrics.allowance,metrics.allowance_error,metrics.unresolved_holds,native,metrics.capacity_waits,metrics.capacity_wait_error)},
                Err(_)=>(None,Some("worker workflow metrics unavailable".into()),None,native,None,true),
            }
        }
        Err(_)=>(None,Some("effective worker configuration unavailable".into()),None,None,None,true),
    };
    HealthInputs {
        now_or_epoch: Some(now),
        daemon_active: daemon_active(),
        last_reasoner_poll: last_timestamp_with(&log, r#"poll complete channel="gmail""#),
        last_loop_line: last_timestamp_with(&log, "augmentagent::self_improve"),
        // #1030 — the loop logs this exact phrase when every provider cleared
        // for the build preset is on a quota cooldown.
        last_provider_hold: last_timestamp_with(&log, "auto-PR held: no provider can serve"),
        last_config_fault: last_config_fault(&log),
        last_merge: merge_allowance.and_then(|a| a.last_merged_at_ms).and_then(DateTime::from_timestamp_millis),
        deployed_is_current: deploy.0,
        deploy_lag_mins: deploy.1,
        running_binary,
        unit_dropins,
        free_gb_root: free_gb(Path::new("/")),
        free_gb_elsewhere,
        disk_drops,
        snapshot_budget: crate::deploy_snapshot::snapshot_root()
            .and_then(|root| crate::deploy_snapshot::budget_status(&root)),
        free_gb_gate: gate_dir
            .exists()
            .then(|| free_gb(&gate_dir))
            .flatten(),
        red_main_since: resolve_red_since(
            read_baseline_red(&dir),
            current_origin_main(repo_root).as_deref(),
        ),
        repeated_refusals: scan_repeated_refusals(&log, now - chrono::Duration::days(3)),
        open_prs: open_pr_numbers(),
        draft_ages_days: open_draft_ages(now),
        unreviewable_drafts: crate::self_improve::unreviewable_drafts(),
        policy_held_drafts: crate::self_improve::policy_held_drafts(),
        merge_allowance,
        merge_allowance_error,
        merge_unresolved_holds,
        merge_store_path,
        native_state_capacity,
        resource_capacity_waits,
        resource_capacity_wait_error,
        global_model_budget,
        gave_up_by_reason: crate::self_improve::gave_up_breakdown_live(repo_root),
        workflow_progress,
        workflow_progress_error,
        autoship_pin: autoship_pin_state(repo_root, &config_dir(), &dir),
        gateway_health,
    }
}

/// Entry point for the `autopr-health` subcommand. Exit code 0 when healthy
/// or only warnings, 1 when anything is an alert, so a timer/CI can gate on it.
pub async fn run(repo_root: &Path, notify: bool, json: bool) -> anyhow::Result<i32> {
    run_for_role(crate::autopr_host_role::current(), repo_root, notify, json).await
}

/// #3037 — on a daemon-only host the worker (and everything this checks
/// about it) lives on another machine: say so, report nothing, exit 0. An
/// invalid role refuses with `autopr-host-role-invalid`.
async fn run_for_role(role: anyhow::Result<crate::autopr_host_role::HostRole>, repo_root: &Path, notify: bool, json: bool) -> anyhow::Result<i32> {
    if role? == crate::autopr_host_role::HostRole::DaemonOnly {
        const REMOTE: &str = "auto-ship worker hosted remotely (daemon-only)";
        if json { println!("[]"); eprintln!("{REMOTE}"); } else { println!("{REMOTE}"); }
        return Ok(0);
    }
    // Cleanup is best effort and uses the same exclusion as builds. Busy
    // storage remains visible in the findings and is retried next health tick.
    let thresholds = Thresholds { free_gb_floor: crate::build_storage::admission_floor_gb(), ..Default::default() };
    let before = crate::disk::read_filesystems(repo_root);
    let mut cleanup_detail = String::new();
    if before.iter().any(|r| r.free_gb < thresholds.free_gb_floor) {
        let mut cleanup = Vec::new();
        let result = crate::disk::run_prune(repo_root, &crate::disk::Options::default(), &mut cleanup);
        cleanup_detail = String::from_utf8_lossy(&cleanup).into_owned();
        if let Err(error) = &result { cleanup_detail.push_str(&format!("cleanup failed: {error:#}")); }
        tracing::info!(result = ?result, cleanup = %cleanup_detail, "disk pressure reconciliation");
    }
    let inputs = collect(repo_root).await;
    let mut findings = analyze(&inputs, &thresholds);
    if let Some(finding) = deployment_finding(&crate::autoship_deployment::inspect(repo_root).await) {
        findings.push(finding);
    }
    for finding in findings.iter_mut().filter(|f| f.code == "disk-low") {
        if !cleanup_detail.is_empty() {
            finding.fix.push_str(&format!(" Cleanup result: {}", cleanup_detail.chars().take(800).collect::<String>()));
        }
    }

    if json {
        let payload: Vec<_> = findings
            .iter()
            .map(|f| {
                serde_json::json!({
                    "severity": f.severity.as_str(),
                    "code": f.code,
                    "detail": f.detail,
                    "fix": f.fix,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("{}", render_text(&findings, &inputs));
    }

    if notify {
        if let Some(text) = report(&findings) {
            notify_owner_of(&text).await;
        }
    }

    Ok(i32::from(
        findings.iter().any(|f| f.severity == Severity::Alert),
    ))
}

/// #1295 — routed like every health alert: the Discord webhook
/// (`DISCORD_WEBHOOK_URL`) and/or Slack, per
/// `AUGMENTAGENT_NOTIFY_SURFACES[_HEALTH]`. Best-effort; the router logs a
/// failed surface.
async fn notify_owner_of(text: &str) {
    let clipped: String = text.chars().take(1800).collect();
    let _ = crate::notify::notify_owner(crate::notify::Notice::new("autopr_health", clipped)).await;
}

#[cfg(test)]
mod tests {
    // (tests continue below; the #1030 case is appended at the end)
    use super::*;
    #[tokio::test]
    async fn daemon_only_role_reports_no_findings() {
        use crate::autopr_host_role::HostRole;
        // A repo root with nothing in it: any real check would alert.
        let root = tempfile::tempdir().unwrap();
        for json in [false, true] {
            assert_eq!(run_for_role(Ok(HostRole::DaemonOnly), root.path(), false, json).await.unwrap(), 0);
        }
        let error = run_for_role(Err(anyhow::anyhow!("autopr-host-role-invalid: fixture")), root.path(), false, false)
            .await.expect_err("an invalid role refuses");
        assert!(format!("{error:#}").contains("autopr-host-role-invalid"));
    }
    #[test]
    fn workflow_metrics_read_worker_store_and_cap_without_creating_a_fallback_store() {
        use crate::autoship_workflow::{Binding,Stage,WorkflowStore};
        let root=tempfile::tempdir().unwrap();let path=root.path().canonicalize().unwrap().join("worker.db");
        let mut store=WorkflowStore::open(&path).unwrap();
        store.register("owner/repo#1","fix",Binding {head:"head".into(),contract:"contract".into(),evidence_hash:"evidence".into()},10).unwrap();
        let lease=store.claim("owner/repo#1","worker",20,60_000).unwrap().unwrap();
        let mut cp=store.snapshot(&lease.workflow).unwrap().unwrap().checkpoint;cp.stage=Stage::Verify;
        store.checkpoint(&lease,&cp,21).unwrap();store.defer_run_capacity(&lease,Some(&"a".repeat(64)),30).unwrap();
        let before=store.snapshot(&lease.workflow).unwrap();let events=store.events(&lease.workflow).unwrap();
        let config=crate::autoship_deployment::WorkerWorkflowConfiguration {path,daily_cap:7,native_policy:None};
        let metrics=workflow_metrics(&config,31).unwrap();let allowance=metrics.allowance.unwrap();let waits=metrics.capacity_waits.unwrap();
        assert_eq!(allowance.cap,7);assert_eq!(waits,1);
        assert_eq!(store.snapshot(&lease.workflow).unwrap(),before);assert_eq!(store.events(&lease.workflow).unwrap(),events);
        let missing=root.path().join("missing.db");
        assert!(workflow_metrics(&crate::autoship_deployment::WorkerWorkflowConfiguration {path:missing.clone(),daily_cap:5,native_policy:None},31).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn worker_selected_store_supplies_both_allowance_and_capacity_metrics() {
        use crate::autoship_workflow::{Binding,WorkflowStore};
        let root=tempfile::tempdir().unwrap();let canonical=root.path().canonicalize().unwrap();let worker=canonical.join("worker.db");
        let decoy=canonical.join("observer.db");
        let mut store=WorkflowStore::open(&worker).unwrap();
        store.register("owner/repo#1","fix",Binding{head:"head".into(),contract:"contract".into(),evidence_hash:"evidence".into()},10).unwrap();
        let lease=store.claim("owner/repo#1","worker",20,60_000).unwrap().unwrap();
        store.defer_run_capacity(&lease,None,30).unwrap();
        let before=store.snapshot(&lease.workflow).unwrap();let events=store.events(&lease.workflow).unwrap();
        let observer=WorkflowStore::open(&decoy).unwrap();assert_eq!(observer.resource_capacity_wait_count().unwrap(),0);
        let config=crate::autoship_deployment::WorkerWorkflowConfiguration{path:worker,daily_cap:7,native_policy:None};
        let metrics=workflow_metrics(&config,31).unwrap();let allowance=metrics.allowance.unwrap();
        assert_eq!(allowance.cap,7);assert_eq!(allowance.confirmed,0);assert_eq!(metrics.capacity_waits,Some(1));
        assert!(metrics.allowance_error.is_none());assert!(!metrics.capacity_wait_error);
        assert_eq!(store.snapshot(&lease.workflow).unwrap(),before);assert_eq!(store.events(&lease.workflow).unwrap(),events);
        let absent=root.path().join("missing.db");
        assert!(workflow_metrics(&crate::autoship_deployment::WorkerWorkflowConfiguration{path:absent.clone(),daily_cap:7,native_policy:None},31).is_err());
        assert!(!absent.exists(),"health initialized an absent worker store");
    }

    #[test]
    fn worker_metric_read_errors_do_not_discard_the_other_observation() {
        use crate::autoship_workflow::{Binding,WorkflowStore};
        for break_capacity in [true,false] {
            let root=tempfile::tempdir().unwrap();let path=root.path().canonicalize().unwrap().join("worker.db");
            let mut store=WorkflowStore::open(&path).unwrap();
            store.register("owner/repo#1","fix",Binding{head:"head".into(),contract:"contract".into(),evidence_hash:"evidence".into()},10).unwrap();
            let db=rusqlite::Connection::open(&path).unwrap();
            if break_capacity {
                db.execute("UPDATE workflow SET checkpoint='broken'",[]).unwrap();
                assert_eq!(store.merge_allowance(31,7).unwrap().cap,7);
                assert!(store.resource_capacity_wait_count().is_err());
            } else {
                db.execute_batch("ALTER TABLE merge_allowance_dispatch RENAME COLUMN merged_at_ms TO fixture_broken_column").unwrap();
                assert!(store.merge_allowance(31,7).is_err());
                assert_eq!(store.resource_capacity_wait_count().unwrap(),0);
            }
            let config=crate::autoship_deployment::WorkerWorkflowConfiguration{path,daily_cap:7,native_policy:None};
            let metrics=workflow_metrics(&config,31).expect("one failed metric discarded the independent healthy observation");
            let mut input=healthy();
            if break_capacity {
                assert_eq!(metrics.allowance.unwrap().cap,7);assert!(metrics.allowance_error.is_none());
                assert!(metrics.capacity_waits.is_none());assert!(metrics.capacity_wait_error);
            } else {
                assert!(metrics.allowance.is_none());assert!(metrics.allowance_error.is_some());
                assert_eq!(metrics.capacity_waits,Some(0));assert!(!metrics.capacity_wait_error);
            }
            input.merge_allowance_error=metrics.allowance_error;
            input.resource_capacity_waits=metrics.capacity_waits;
            input.resource_capacity_wait_error=metrics.capacity_wait_error;
            let found=analyze(&input,&Thresholds::default());
            assert_eq!(found.iter().any(|f|f.code=="merge-accounting-unavailable"),!break_capacity);
            assert_eq!(found.iter().any(|f|f.code=="capacity-state-unavailable"),break_capacity);
        }
    }

    fn native_capacity_sample(budget:u64)->serde_json::Value {
        let gib=1024u64.pow(3);
        serde_json::json!({"status":if budget<9*gib {"capacity-exhausted"}else{"capacity-observed"},
            "live_verified":false,"retained_sessions":8,"additional_sessions":1,"max_sessions":16,
            "session_reserved_bytes":gib,"required_reserved_bytes":9*gib,"max_state_bytes":budget,
            "stored_bytes":4096,"filesystem_available_bytes":100*gib,
            "blockers":if budget<9*gib {vec!["reserved-bytes"]}else{vec![]}})
    }

    #[test]
    fn native_capacity_health_distinguishes_budget_from_ample_disk_space() {
        let mut input=healthy();input.native_state_capacity=Some(native_capacity_sample(8*1024u64.pow(3)));
        input.resource_capacity_waits=Some(3);
        let findings=analyze(&input,&Thresholds::default());
        let finding=findings.iter().find(|f|f.code=="native-state-capacity").expect("logical native budget exhaustion was invisible");
        assert_eq!(finding.severity,Severity::Alert);
        for text in ["9.00 GiB","8.00 GiB","100.00 GiB","3 workflow"] {assert!(finding.detail.contains(text),"{text}: {}",finding.detail);}
        assert!(!findings.iter().any(|f|f.code=="disk-low"));
    }

    #[test]
    fn native_capacity_health_keeps_waits_unproven_after_headroom_changes() {
        let mut input=healthy();input.native_state_capacity=Some(native_capacity_sample(16*1024u64.pow(3)));
        input.resource_capacity_waits=Some(3);
        assert!(analyze(&input,&Thresholds::default()).iter().any(|f|f.code=="resource-capacity-waiting"));
        input.resource_capacity_waits=Some(0);
        assert!(analyze(&input,&Thresholds::default()).is_empty());
        input.native_state_capacity=Some(native_capacity_sample(8*1024u64.pow(3)));
        let finding=analyze(&input,&Thresholds::default()).into_iter().find(|f|f.code=="native-state-capacity").unwrap();
        assert_eq!(finding.severity,Severity::Warn,"unused headroom is not a proven stalled workflow");
    }

    #[test]
    fn native_capacity_health_reports_unavailable_observations_and_queue_errors() {
        let mut input=healthy();input.resource_capacity_waits=Some(3);
        assert!(analyze(&input,&Thresholds::default()).iter().any(|f|f.code=="native-capacity-unobserved"));
        input.native_state_capacity=Some(serde_json::json!({"status":"observation-unavailable","live_verified":false}));
        assert!(analyze(&input,&Thresholds::default()).iter().any(|f|f.code=="native-capacity-unobserved"));
        input.resource_capacity_wait_error=true;
        assert!(analyze(&input,&Thresholds::default()).iter().any(|f|f.code=="capacity-state-unavailable" && f.severity==Severity::Alert));
    }

    #[test]
    fn native_capacity_health_never_turns_missing_queue_evidence_into_zero_waits() {
        let mut input=healthy();
        input.native_state_capacity=Some(native_capacity_sample(16*1024u64.pow(3)));
        let found=analyze(&input,&Thresholds::default());
        let finding=found.iter().find(|f|f.code=="capacity-state-unavailable")
            .expect("storage headroom hid the absent protected queue observation");
        assert_eq!(finding.severity,Severity::Warn);
        input.native_state_capacity=Some(serde_json::json!({"status":"policy-invalid","live_verified":false}));
        let found=analyze(&input,&Thresholds::default());
        let finding=found.iter().find(|f|f.code=="native-capacity-unobserved").unwrap();
        assert!(finding.detail.contains("Workflow wait count unavailable"),"{}",finding.detail);
        assert!(!finding.detail.contains("0 observed"),"{}",finding.detail);
    }

    #[test]
    fn policy_hold_is_distinct_from_stale_and_disappears_for_closed_pr() {
        let input = HealthInputs {
            policy_held_drafts: vec![(42, "receipt-required".into())],
            open_prs: Some(vec![42]),
            draft_ages_days: vec![(42, 20)],
            ..healthy()
        };
        let findings = analyze(&input, &Thresholds::default());
        assert!(findings.iter().any(|f| f.code == "policy-held" && f.detail.contains("receipt-required")));
        assert!(!findings.iter().any(|f| f.code == "draft-stale"));
        let closed = HealthInputs { open_prs: Some(vec![]), ..input };
        assert!(!analyze(&closed, &Thresholds::default()).iter().any(|f| f.code == "policy-held"));
    }

    #[test]
    fn allowance_report_separates_confirmed_pending_and_remaining() {
        let mut i = healthy();
        i.merge_allowance = Some(crate::autoship_workflow::MergeAllowance {
            confirmed: 2, pending: 1, remaining: 3, available: 2, cap: 5,
            oldest_pending_at_ms: Some(t0().timestamp_millis()),
            last_merged_at_ms: Some(t0().timestamp_millis()),
        });
        let report = render_text(&analyze(&i, &Thresholds::default()), &i);
        for expected in ["confirmed auto-merges today (UTC): 2 of 5", "remaining allowance: 3",
            "pending capacity holds: 1", "available to dispatch: 2"] {
            assert!(report.contains(expected), "{report}");
        }
        i.merge_allowance.as_mut().unwrap().oldest_pending_at_ms = Some((t0() - chrono::Duration::minutes(15)).timestamp_millis());
        assert!(codes(&analyze(&i, &Thresholds::default())).contains(&"merge-reconciliation-required"));
        i.merge_allowance.as_mut().unwrap().last_merged_at_ms = None;
        i.last_merge = Some(t0()); // A recent unrelated main commit cannot prove autoship.
        assert!(codes(&analyze(&i, &Thresholds::default())).contains(&"autonomous-progress-unproven"));
        i.merge_allowance = None;
        i.merge_allowance_error = Some("ledger unreadable".into());
        assert!(codes(&analyze(&i, &Thresholds::default())).contains(&"merge-accounting-unavailable"));
    }

    /// #1705 — a dispatched merge without a receipt is ambiguous from its
    /// dispatch, not its reservation, and escalates with evidence plus the
    /// supported resolution command. Read through the production metrics path.
    #[test]
    fn ambiguous_dispatch_escalates_from_dispatch_with_evidence_and_resolution_command() {
        use crate::autoship_workflow::{Binding,OperationKind,WorkflowStore};
        let root=tempfile::tempdir().unwrap();let path=root.path().canonicalize().unwrap().join("worker.db");
        let mut store=WorkflowStore::open(&path).unwrap();
        let t=t0().timestamp_millis();let min=60_000;
        let binding=Binding{head:"a".repeat(40),contract:"contract".into(),evidence_hash:"evidence".into()};
        store.register("owner/repo#9","agent-fix/issue-9",binding.clone(),t).unwrap();
        let lease=store.claim("owner/repo#9","worker",t,3*86_400_000).unwrap().unwrap();
        store.attach_pr(&lease,9,t).unwrap();
        let op=store.begin_operation(&lease,OperationKind::MergePr,&binding,t).unwrap();
        store.reserve_merge(&lease,&op,"owner/repo",9,"PR_9",t,5).unwrap();
        store.dispatch_merge(&lease,&op,t+19*min,5).unwrap();
        let store_path=path.clone();
        let config=crate::autoship_deployment::WorkerWorkflowConfiguration{path,daily_cap:5,native_policy:None};
        let observe=|now:i64| {
            let metrics=workflow_metrics(&config,now).unwrap();
            let mut i=healthy();
            i.merge_store_path=Some(config.path.clone());
            i.now_or_epoch=DateTime::from_timestamp_millis(now);
            i.merge_allowance=metrics.allowance;i.merge_unresolved_holds=metrics.unresolved_holds;
            i
        };
        let early=observe(t+20*min);
        assert!(!codes(&analyze(&early,&Thresholds::default())).contains(&"merge-reconciliation-required"),
            "reserved 20 minutes ago but dispatched 1 minute ago is not yet an escalation");
        let late=observe(t+35*min);
        let findings=analyze(&late,&Thresholds::default());
        let finding=findings.iter().find(|f|f.code=="merge-reconciliation-required").expect("16-minute ambiguity escalates");
        assert!(finding.detail.contains(&op.id)&&finding.detail.contains("owner/repo#9"),"{}",finding.detail);
        assert!(finding.fix.contains(&crate::autoship_workflow::merge_escalation::merge_resolution_command(&op.id,Some(&store_path))),"{}",finding.fix);
        assert!(finding.fix.contains("AUGMENTAGENT_AUTOPR_WORKFLOW_DB="),"{}",finding.fix);
        let report=render_text(&findings,&late);
        for expected in ["confirmed auto-merges today (UTC): 0 of 5","pending capacity holds: 1","allowance day "] {
            assert!(report.contains(expected),"missing {expected:?}: {report}");
        }
    }

    /// #1214 C6 — the report groups labelled issues by reason, and the
    /// block's counts sum to the number of labelled issues.
    /// #2468 — health names the pinned controller and how far main is
    /// ahead of it, and warns only while a moved pin is not yet installed.
    #[test]
    fn health_shows_the_pinned_controller_and_main_lead() {
        let sha = "a".repeat(40);
        let mut i = healthy();
        i.autoship_pin = Some(AutoshipPin { pinned: sha.clone(), installed: Some(sha.clone()), main_ahead: Some(17) });
        let findings = analyze(&i, &Thresholds::default());
        assert!(!findings.iter().any(|f| f.code == "autoship-pin-pending"), "{findings:?}");
        let text = render_text(&findings, &i);
        assert!(text.contains("autoship controller: pinned to aaaaaaaaaaaa; main is 17 commit(s) ahead"), "{text}");
        assert!(!text.contains("pending"), "{text}");

        i.autoship_pin = Some(AutoshipPin { pinned: sha.clone(), installed: Some("b".repeat(40)), main_ahead: Some(3) });
        let findings = analyze(&i, &Thresholds::default());
        let pending = findings.iter().find(|f| f.code == "autoship-pin-pending").expect("pending pin is reported");
        assert_eq!(pending.severity, Severity::Warn);
        assert!(render_text(&findings, &i).contains("pin move pending (installed: bbbbbbbbbbbb)"));

        i.autoship_pin = Some(AutoshipPin { pinned: "main".into(), installed: Some("main".into()), main_ahead: None });
        let findings = analyze(&i, &Thresholds::default());
        assert!(!findings.iter().any(|f| f.code == "autoship-pin-pending"));
        assert!(render_text(&findings, &i).contains("autoship controller: unpinned"));
    }

    #[test]
    fn autoship_pin_state_reads_pin_stamp_and_main_lead() {
        let t = tempfile::tempdir().unwrap();
        let (config, state) = (t.path().join("config"), t.path().join("state"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let repo = t.path().join("repo");
        assert_eq!(autoship_pin_state(&repo, &config, &state), None, "no pin recorded: nothing to show");
        let sha = "c".repeat(40);
        std::fs::write(config.join("autoship-pin"), format!("{sha}\n")).unwrap();
        std::fs::write(state.join("autoship-pinned-built"), format!("{sha}\n")).unwrap();
        let pin = autoship_pin_state(&repo, &config, &state).unwrap();
        assert_eq!((pin.pinned.as_str(), pin.installed.as_deref(), pin.main_ahead), (sha.as_str(), Some(sha.as_str()), None));
    }

    #[test]
    fn text_output_groups_gave_up_issues_by_reason() {
        let mut i = HealthInputs::default();
        i.gave_up_by_reason = Some(vec![
            ("scoper:not-fixable".into(), 52),
            ("stuck:gate-red".into(), 2),
            ("unrecorded".into(), 54),
        ]);
        let text = render_text(&[], &i);
        assert!(text.contains("gave-up by reason (108)"), "{text}");
        let block = &text[text.find("gave-up by reason").unwrap()..];
        let total: u32 = block
            .lines()
            .skip(1)
            .filter_map(|l| l.split_whitespace().next()?.parse::<u32>().ok())
            .sum();
        assert_eq!(total, 108, "{block}");
        i.gave_up_by_reason = None;
        assert!(!render_text(&[], &i).contains("gave-up by reason"));
    }

    /// #2467 — health shows the remaining global budget, and flags it spent.
    #[test]
    fn health_shows_the_remaining_global_model_budget() {
        let mut i = healthy();
        i.global_model_budget = Some(crate::autoship_workflow::GlobalModelBudget { used: 1_200, cap: 1_500, reopens_at_ms: None });
        assert!(render_text(&[], &i).contains("global model calls (rolling 24h): 1200 of 1500 used; remaining: 300"));
        assert!(!codes(&analyze(&i, &Thresholds::default())).contains(&"global-model-budget-exhausted"));
        i.global_model_budget = Some(crate::autoship_workflow::GlobalModelBudget { used: 1_500, cap: 1_500, reopens_at_ms: Some(0) });
        assert!(render_text(&[], &i).contains("remaining: 0; reopens 1970-01-01 00:00 UTC"));
        assert!(codes(&analyze(&i, &Thresholds::default())).contains(&"global-model-budget-exhausted"));
    }

    #[test]
    fn df_avail_parses_gnu_and_bsd_posix_layouts() {
        // GNU `df -P -k`
        let gnu = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n\
                   /dev/nvme0n1p2   479079112 301111228 153560140      67% /\n";
        assert_eq!(parse_df_avail_kb(gnu), Some(153_560_140.0));
        // macOS `df -P -k`
        let bsd = "Filesystem   1024-blocks      Used Available Capacity  Mounted on\n\
                   /dev/disk3s5   971350180 612345678 311234567    67%    /System/Volumes/Data\n";
        assert_eq!(parse_df_avail_kb(bsd), Some(311_234_567.0));
        assert_eq!(parse_df_avail_kb(""), None);
    }
    use chrono::Duration;

    #[test]
    fn refusal_grouping_accepts_legacy_and_attempt_telemetry() {
        let log = "2026-09-14T12:00:00Z INFO auto-PR: PR #42: resume refused — checks pending runs_today=1\n2026-09-14T12:30:00Z INFO auto-PR: PR #42: resume refused — checks pending attempts_today=2 merge_cap=5";
        assert_eq!(scan_repeated_refusals(log, t0()), vec![(42, "resume refused — checks pending".into(), 2)]);
    }

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-09-14T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    /// A healthy box: recent poll, recent tick, recent merge, plenty of disk.
    fn healthy() -> HealthInputs {
        HealthInputs {
            now_or_epoch: Some(t0()),
            daemon_active: true,
            last_provider_hold: None,
            last_config_fault: None,
            last_reasoner_poll: Some(t0() - Duration::minutes(4)),
            last_loop_line: Some(t0() - Duration::minutes(12)),
            last_merge: Some(t0() - Duration::hours(20)),
            deployed_is_current: Some(true),
            deploy_lag_mins: Some(0),
            running_binary: None,
            unit_dropins: vec![],
            free_gb_root: Some(70.0),
            free_gb_gate: Some(53.0),
            free_gb_elsewhere: vec![("the debug target".into(), 51.0)],
            disk_drops: Vec::new(),
            snapshot_budget: None,
            red_main_since: None,
            repeated_refusals: vec![],
            open_prs: None,
            draft_ages_days: vec![(990, 0)],
            unreviewable_drafts: vec![],
            policy_held_drafts: vec![],
            merge_allowance: None,
            merge_allowance_error: None,
            merge_unresolved_holds: None,
            merge_store_path: None,
            native_state_capacity: None,
            resource_capacity_waits: None,
            resource_capacity_wait_error: false,
            global_model_budget: None,
            gave_up_by_reason: None,
            workflow_progress: Some(WorkflowProgress::default_complete()),
            workflow_progress_error: None,
            autoship_pin: None,
            gateway_health: None,
        }
    }

    fn codes(f: &[Finding]) -> Vec<&'static str> {
        f.iter().map(|x| x.code).collect()
    }

    #[test]
    fn a_healthy_loop_reports_nothing() {
        let f = analyze(&healthy(), &Thresholds::default());
        assert!(f.is_empty(), "{f:?}");
        assert_eq!(report(&f), None, "a clean run must not ping Discord");
    }

    #[test]
    fn durable_capacity_wait_alerts_even_with_recent_progress_and_provider_hold() {
        let mut i=healthy();i.resource_capacity_waits=Some(2);
        i.last_provider_hold=Some(t0());i.last_loop_line=Some(t0());i.last_merge=Some(t0());
        let findings=analyze(&i,&Thresholds::default());
        let capacity=findings.iter().find(|f|f.code=="native-capacity-unobserved").unwrap();
        assert_eq!(capacity.severity,Severity::Alert);
        assert!(capacity.detail.contains("2 workflow"));
        i.resource_capacity_waits=Some(0);
        assert!(!codes(&analyze(&i,&Thresholds::default())).contains(&"native-capacity-unobserved"));
    }

    #[test]
    fn unreadable_capacity_state_is_unknown_and_alerts() {
        let mut i=healthy();i.resource_capacity_wait_error=true;
        let findings=analyze(&i,&Thresholds::default());
        assert!(findings.iter().any(|f|f.code=="capacity-state-unavailable" && f.severity==Severity::Alert));
        assert!(!codes(&findings).contains(&"native-capacity-unobserved"));
    }

    /// #1658 — a routed gateway with its own breaker open: the #1652 shape,
    /// where every routed call fails and the loop only looks slow.
    #[test]
    fn catches_a_gateway_whose_circuit_breaker_is_open() {
        let body = serde_json::json!({
            "circuitBreakers": {"claude-primary": {"state": "open"},
                                "codex-primary": {"state": "closed"}},
            "statusCounts": {"healthy": 1, "error": 0, "exhausted": 0}});
        let i = HealthInputs {
            gateway_health: Some(GatewayHealth {
                mode: "auto".into(),
                probe: classify_monitoring(&body),
            }),
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["gateway-unhealthy"]);
        assert_eq!(f[0].severity, Severity::Alert);
        assert!(f[0].detail.contains("claude-primary"), "{:?}", f[0]);
        assert!(!f[0].detail.contains("codex-primary"), "a closed breaker is not a fault: {:?}", f[0]);
        assert!(f[0].fix.contains("direct"), "{:?}", f[0]);
    }

    /// #1658 — every other way a gateway in the request path is not serving.
    /// None of them may name the account behind a connection.
    #[test]
    fn a_refused_probe_a_non_200_and_an_unavailable_connection_are_all_unhealthy() {
        let monitoring = |body: serde_json::Value| classify_monitoring(&body);
        let cases = [
            (GatewayProbe::Status(201), "HTTP 201"),
            (GatewayProbe::Status(503), "HTTP 503"),
            (GatewayProbe::Unreachable("the gateway refused the monitoring connection".into()), "refused"),
            // A payload we cannot read is never green.
            (monitoring(serde_json::json!({"ok": true})), "did not report connection status"),
            (monitoring(serde_json::json!({
                "connections": [{"provider": "claude", "name": "owner@example.invalid", "available": false}],
                "statusCounts": {"healthy": 1, "error": 0, "exhausted": 0}})), "unavailable: claude"),
            (monitoring(serde_json::json!({
                "statusCounts": {"healthy": 1, "error": 1, "exhausted": 1}})), "1 failing and 1 exhausted"),
        ];
        for (probe, expected) in cases {
            let i = HealthInputs {
                gateway_health: Some(GatewayHealth { mode: "claude".into(), probe: probe.clone() }),
                ..healthy()
            };
            let f = analyze(&i, &Thresholds::default());
            assert_eq!(codes(&f), vec!["gateway-unhealthy"], "{probe:?}");
            assert!(f[0].detail.contains(expected), "{:?}", f[0]);
            assert!(!f[0].detail.contains('@'), "an account address must never reach a finding: {:?}", f[0]);
        }
    }

    /// #1658 — monitoring has a specific success response: an unexpected 2xx
    /// must remain visible rather than being treated as a healthy probe.
    #[tokio::test]
    async fn a_non_200_monitoring_response_is_unhealthy() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).unwrap();
            stream.write_all(b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: 54\r\nConnection: close\r\n\r\n{\"statusCounts\":{\"healthy\":1,\"error\":0,\"exhausted\":0}}")
                .unwrap();
        });
        let raw = serde_json::json!({"version": 1, "gateway": "omniroute", "mode": "auto",
            "base_url": format!("http://127.0.0.1:{port}/v1"), "api_key": "probe-token",
            "models": {"claude": {"quality": "cc/quality", "fast": "cc/fast"},
                       "codex": {"quality": "cx/quality", "fast": "cx/fast"}}});
        let config = augmentagent_channel_core::model_router::parse(&raw.to_string()).unwrap();
        assert_eq!(probe_gateway_health(&config).await.unwrap().probe, GatewayProbe::Status(201));
    }

    /// #1658 — recovery clears the alert, and a direct-mode box is never
    /// probed in the first place, so it has nothing to clear.
    #[tokio::test]
    async fn a_recovered_gateway_is_silent_and_direct_routing_is_never_probed() {
        let body = serde_json::json!({
            "circuitBreakers": {"claude-primary": {"state": "closed"}},
            "connections": [{"name": "claude-primary", "available": true}],
            "statusCounts": {"healthy": 2, "error": 0, "exhausted": 0}});
        let i = HealthInputs {
            gateway_health: Some(GatewayHealth { mode: "auto".into(), probe: classify_monitoring(&body) }),
            ..healthy()
        };
        assert!(analyze(&i, &Thresholds::default()).is_empty(), "a healthy gateway must clear the alert");

        let config = |mode: &str, port: u16| {
            let raw = serde_json::json!({"version": 1, "gateway": "omniroute", "mode": mode,
                "base_url": format!("http://127.0.0.1:{port}/v1"), "api_key": "probe-token",
                "models": {"claude": {"quality": "cc/quality", "fast": "cc/fast"},
                           "codex": {"quality": "cx/quality", "fast": "cx/fast"}}});
            augmentagent_channel_core::model_router::parse(&raw.to_string()).unwrap()
        };
        // A port nothing is listening on: the probe must report that, not hang.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(probe_gateway_health(&config("direct", closed)).await.is_none(),
            "direct routing has no gateway in the request path to judge");
        let health = probe_gateway_health(&config("auto", closed)).await
            .expect("non-direct routing is always probed");
        let f = analyze(&HealthInputs { gateway_health: Some(health), ..healthy() }, &Thresholds::default());
        assert_eq!(codes(&f), vec!["gateway-unhealthy"]);
        assert!(!f[0].detail.contains("probe-token"), "{:?}", f[0]);
    }

    /// 2026-09-04: the CLI-gate permit leak. The process stayed active and
    /// non-LLM pollers kept logging, so only the reasoner-backed poll going
    /// quiet reveals it.
    #[test]
    fn catches_the_wedged_reasoner() {
        let i = HealthInputs {
            last_reasoner_poll: Some(t0() - Duration::hours(15)),
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["reasoner-wedged"]);
        assert_eq!(f[0].severity, Severity::Alert);
        assert!(f[0].detail.contains("Email triage is stopped"), "{:?}", f[0]);
        assert!(f[0].fix.contains("restart"), "{:?}", f[0]);
        // Just under the threshold stays quiet.
        let ok = HealthInputs {
            last_reasoner_poll: Some(t0() - Duration::minutes(44)),
            ..healthy()
        };
        assert!(analyze(&ok, &Thresholds::default()).is_empty());
    }

    /// 2026-09-05→08: root filled, the gate failed on it, and the failure was
    /// cached as a red `main`.
    #[test]
    fn catches_a_full_disk_before_the_gate_runs() {
        let i = HealthInputs {
            free_gb_root: Some(0.4),
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["disk-low"]);
        assert!(f[0].detail.contains("0.4 GB"), "{:?}", f[0]);
        // The gate's own filesystem is checked separately.
        let g = HealthInputs {
            free_gb_gate: Some(2.0),
            ..healthy()
        };
        assert_eq!(codes(&analyze(&g, &Thresholds::default())), vec!["disk-low"]);
    }

    /// 2026-10-06 (#1409): `target/debug` had been symlinked onto a third
    /// volume, which filled to 73% with nothing watching it.
    #[test]
    fn catches_a_low_filesystem_that_is_neither_root_nor_the_gate() {
        let i = HealthInputs {
            free_gb_elsewhere: vec![("the debug target".into(), 3.0), ("the temp dir".into(), 80.0)],
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["disk-low"]);
        assert!(f[0].detail.starts_with("the debug target has 3.0 GB free"), "{:?}", f[0]);
    }

    /// #1409: 41 GB written to the gate cache in a day is visible two hours
    /// in, long before the floor.
    #[test]
    fn warns_when_a_filesystem_is_shrinking_fast() {
        let drop = |lost: f64| crate::disk::FsDrop {
            label: "the gate target".into(),
            lost_gb: lost,
            hours: 2.0,
            free_gb: 50.0,
        };
        let i = HealthInputs { disk_drops: vec![drop(28.0)], ..healthy() };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["disk-shrinking"]);
        assert_eq!(f[0].severity, Severity::Warn);
        assert!(f[0].detail.contains("lost 28 GB in 2.0 h"), "{:?}", f[0]);
        let quiet = HealthInputs { disk_drops: vec![drop(6.0)], ..healthy() };
        assert!(analyze(&quiet, &Thresholds::default()).is_empty(), "ordinary growth is silent");
    }

    /// 2026-09-07: a red verdict held behind a gave-up issue, forever.
    #[test]
    fn catches_a_red_main_that_never_clears() {
        let i = HealthInputs {
            red_main_since: Some(t0() - Duration::hours(30)),
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["red-main-stuck"]);
        assert!(f[0].fix.contains("autopr-baseline.json"), "{:?}", f[0]);
        // A verdict minutes old is just the loop working.
        let fresh = HealthInputs {
            red_main_since: Some(t0() - Duration::minutes(20)),
            ..healthy()
        };
        assert!(analyze(&fresh, &Thresholds::default()).is_empty());
    }

    /// 2026-09-13/14: PR #987 refused twice for the same reason, a slot each.
    #[test]
    fn catches_a_refusal_that_repeats() {
        let i = HealthInputs {
            repeated_refusals: vec![
                (987, "resume refused — blast radius on `Cargo.lock`".into(), 2),
                (990, "resume skipped — merge conflict with main".into(), 1),
            ],
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["refusal-loop"], "only the repeat fires");
        assert!(f[0].detail.contains("#987") && f[0].detail.contains("2 times"));
        assert_eq!(f[0].severity, Severity::Warn);

        // Once the PR is closed the loop cannot recur, so the finding is
        // history — reporting it would train the reader to ignore the alert.
        let closed = HealthInputs {
            open_prs: Some(vec![990]),
            ..i.clone()
        };
        assert!(analyze(&closed, &Thresholds::default()).is_empty());
        // Still open ⇒ still reported.
        let open = HealthInputs {
            open_prs: Some(vec![987, 990]),
            ..i.clone()
        };
        assert_eq!(codes(&analyze(&open, &Thresholds::default())), vec!["refusal-loop"]);
        // `gh` unavailable ⇒ unknown must not silence it.
        let unknown = HealthInputs { open_prs: None, ..i };
        assert_eq!(codes(&analyze(&unknown, &Thresholds::default())), vec!["refusal-loop"]);
    }

    /// 2026-09-14: a session committed on the deploy checkout's `main`, the
    /// PR was squash-merged, local and origin diverged, and the updater bailed
    /// into a log nobody reads. Merges kept landing; none reached the box.
    #[test]
    fn catches_an_updater_that_stopped_deploying() {
        let i = HealthInputs {
            deployed_is_current: Some(false),
            deploy_lag_mins: Some(6 * 60),
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["updater-stalled"]);
        assert_eq!(f[0].severity, Severity::Alert);
        assert!(f[0].detail.contains("older than origin/main"), "{:?}", f[0]);
        assert!(f[0].fix.contains("update.log"), "{:?}", f[0]);
        // A deploy that is merely mid-rebuild is not a stall.
        let building = HealthInputs {
            deployed_is_current: Some(false),
            deploy_lag_mins: Some(9),
            ..healthy()
        };
        assert!(analyze(&building, &Thresholds::default()).is_empty());
        // Unknown (no stamp, no git) stays quiet.
        let unknown = HealthInputs {
            deployed_is_current: None,
            deploy_lag_mins: None,
            ..healthy()
        };
        assert!(analyze(&unknown, &Thresholds::default()).is_empty());
    }

    /// 2026-10-20 → 10-24 (#1571): a phone-rollout drop-in replaced ExecStart
    /// with a wrapper exec'ing a frozen copy of the daemon. The updater
    /// rebuilt and verifiably bounced the unit on every merge for four days
    /// and the unit came back on the copy each time.
    #[test]
    fn catches_a_unit_pinned_to_a_binary_the_updater_did_not_build() {
        let frozen = PathBuf::from("/state/phone-rollout-673e7311/augmentagent");
        let built = PathBuf::from("/repo/target/release/augmentagent");
        let i = HealthInputs {
            running_binary: Some((frozen.clone(), built.clone())),
            unit_dropins: vec!["/u/augmentagent.service.d/phone-rollout.conf".into()],
            // The stamp was withheld for four days: exactly the stall shape.
            deployed_is_current: Some(false),
            deploy_lag_mins: Some(4 * 24 * 60),
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["deploy-pinned"], "the pin explains the stall; no pile-on");
        assert_eq!(f[0].severity, Severity::Alert);
        assert!(f[0].detail.contains(&frozen.display().to_string()), "{:?}", f[0]);
        assert!(f[0].detail.contains(&built.display().to_string()), "{:?}", f[0]);
        assert!(f[0].fix.contains("phone-rollout.conf"), "names the drop-in: {:?}", f[0]);
        assert!(f[0].fix.contains("daemon-reload"), "{:?}", f[0]);

        // Pinned by something other than a drop-in (an edited unit, a
        // launcher that execs elsewhere): still an alert, fix says where to look.
        let bare = HealthInputs {
            running_binary: Some((frozen.clone(), built.clone())),
            ..healthy()
        };
        let f = analyze(&bare, &Thresholds::default());
        assert_eq!(codes(&f), vec!["deploy-pinned"]);
        assert!(f[0].fix.contains("ExecStart"), "{:?}", f[0]);

        // The same binary on both sides is the healthy case, and a stall
        // without a pin is still reported as the updater's.
        let same = HealthInputs {
            running_binary: Some((built.clone(), built.clone())),
            ..healthy()
        };
        assert!(analyze(&same, &Thresholds::default()).is_empty());
        let stalled = HealthInputs {
            running_binary: Some((built.clone(), built)),
            deployed_is_current: Some(false),
            deploy_lag_mins: Some(6 * 60),
            ..healthy()
        };
        assert_eq!(codes(&analyze(&stalled, &Thresholds::default())), vec!["updater-stalled"]);
    }

    #[test]
    fn only_dropins_that_override_execstart_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("10-discord.conf");
        let pin = dir.path().join("phone-rollout.conf");
        std::fs::write(&env, "[Service]\nEnvironment=AUGMENTAGENT_DISCORD_CREDS=/x\n").unwrap();
        std::fs::write(&pin, "[Service]\nExecStart=\nExecStart=/frozen/run-phone.sh\n").unwrap();
        let listed = format!("{} {} {}", env.display(), pin.display(), dir.path().join("gone.conf").display());
        assert_eq!(exec_override_dropins(&listed), vec![pin.display().to_string()]);
        assert!(exec_override_dropins("").is_empty());
    }

    #[test]
    fn a_binary_replaced_on_disk_is_a_pending_restart_not_a_pin() {
        assert_eq!(
            strip_deleted(PathBuf::from("/repo/target/release/augmentagent (deleted)")),
            PathBuf::from("/repo/target/release/augmentagent")
        );
        assert_eq!(
            strip_deleted(PathBuf::from("/repo/target/release/augmentagent")),
            PathBuf::from("/repo/target/release/augmentagent")
        );
    }

    #[test]
    fn catches_no_progress_and_stale_drafts() {
        let i = HealthInputs {
            last_merge: Some(t0() - Duration::days(4)),
            draft_ages_days: vec![(987, 9), (990, 1)],
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["no-progress", "draft-stale"]);
        assert!(f[1].detail.contains("#987 (9d)"), "{:?}", f[1]);
        assert!(!f[1].detail.contains("#990"), "a fresh draft is not stale");
    }

    #[test]
    fn a_dead_daemon_is_the_only_thing_reported() {
        let i = HealthInputs {
            daemon_active: false,
            last_reasoner_poll: Some(t0() - Duration::hours(20)),
            free_gb_root: Some(0.1),
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(codes(&f), vec!["daemon-down"], "no pile-on once it is down");
        assert_eq!(f[0].fix, crate::platform::daemon_start_hint());
    }

    #[test]
    fn missing_evidence_never_fires_a_rule() {
        // A box with no log, no git, no df readings: stay quiet rather than
        // alert on absence.
        let i = HealthInputs {
            now_or_epoch: Some(t0()),
            daemon_active: true,
            ..Default::default()
        };
        assert!(analyze(&i, &Thresholds::default()).is_empty());
        // No clock at all ⇒ nothing to measure against.
        assert!(analyze(&HealthInputs::default(), &Thresholds::default()).is_empty());
    }

    #[test]
    fn alerts_sort_above_warnings_in_the_message() {
        let i = HealthInputs {
            last_merge: Some(t0() - Duration::days(9)),
            free_gb_root: Some(1.0),
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        assert_eq!(f[0].severity, Severity::Alert, "alert first");
        let msg = report(&f).expect("findings produce a message");
        assert!(msg.starts_with("🚨"), "{msg}");
        assert!(msg.find("disk-low").unwrap() < msg.find("no-progress").unwrap());
        // Warnings alone get the quieter header.
        let warn_only = analyze(
            &HealthInputs {
                last_merge: Some(t0() - Duration::days(9)),
                ..healthy()
            },
            &Thresholds::default(),
        );
        assert!(report(&warn_only).unwrap().starts_with("⚠️"));
    }

    #[test]
    fn scanning_survives_the_daemons_ansi_colour_codes() {
        // Verbatim shape from stderr.log: escapes sit between the message and
        // the structured fields, so an unstripped scan carries them into the
        // Discord alert and splits identical reasons into separate groups.
        let esc = "\u{1b}[3m";
        let reset = "\u{1b}[0m";
        let log = format!(
            "2026-09-13T00:38:01.1Z  {esc}INFO{reset} augmentagent::self_improve: auto-PR: PR #987: resume refused — blast radius on `Cargo.lock` {esc}runs_today{reset}=1\n\
             2026-09-14T00:27:02.2Z  {esc}INFO{reset} augmentagent::self_improve: auto-PR: PR #987: resume refused — blast radius on `Cargo.lock` {esc}runs_today{reset}=1\n"
        );
        let r = scan_repeated_refusals(&log, t0() - Duration::days(3));
        assert_eq!(r.len(), 1, "the escapes must not split the group: {r:?}");
        assert_eq!(r[0].2, 2);
        assert!(!r[0].1.contains('\u{1b}'), "no escapes in the alert: {:?}", r[0].1);
        assert!(r[0].1.ends_with("`Cargo.lock`"), "{:?}", r[0].1);
        assert!(strip_ansi(&format!("{esc}x{reset}y")) == "xy");
        // A timestamp behind a colour escape still parses.
        assert!(line_timestamp(&format!("{esc}2026-09-14T00:27:02.2Z{reset} INFO x")).is_some());
    }

    /// A refusal that was dealt with must stop being reported once it ages
    /// out of the window, even though the log tail still contains it.
    #[test]
    fn refusal_scan_is_time_bounded() {
        let log = "\
2026-09-01T00:38:01.1Z  INFO augmentagent::self_improve: auto-PR: PR #987: resume refused — blast radius on `Cargo.lock` runs_today=1
2026-09-02T00:27:02.2Z  INFO augmentagent::self_improve: auto-PR: PR #987: resume refused — blast radius on `Cargo.lock` runs_today=1
2026-09-13T00:38:01.1Z  INFO augmentagent::self_improve: auto-PR: PR #991: resume skipped — merge conflict with main runs_today=1
";
        // A three-day window at 2026-09-14 sees only the recent one, which on
        // its own is not yet a loop.
        let recent = scan_repeated_refusals(log, t0() - Duration::days(3));
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].0, 991);
        assert_eq!(recent[0].2, 1, "one refusal is not a repeat");
        assert!(
            analyze(
                &HealthInputs { repeated_refusals: recent, ..healthy() },
                &Thresholds::default()
            )
            .is_empty(),
            "a single refusal must not alert"
        );
        // A wide window still sees the historical pair.
        let all = scan_repeated_refusals(log, t0() - Duration::days(30));
        assert_eq!(all.len(), 2);
        assert_eq!(all.iter().find(|r| r.0 == 987).unwrap().2, 2);
        // Lines without a timestamp are never counted.
        assert!(scan_repeated_refusals("PR #987: resume refused — x", t0() - Duration::days(30)).is_empty());
    }

    #[test]
    fn log_scanning_reads_timestamps_and_groups_refusals() {
        let log = "\
2026-09-13T00:38:01.1Z  INFO augmentagent::self_improve: auto-PR: PR #987: resume refused — blast radius on `Cargo.lock` runs_today=1 daily_cap=3
2026-09-13T04:10:00.0Z  INFO augmentagent_channel_core::trigger: poll complete channel=\"gmail\" handled=12
2026-09-14T00:27:02.2Z  INFO augmentagent::self_improve: auto-PR: PR #987: resume refused — blast radius on `Cargo.lock` runs_today=1 daily_cap=3
2026-09-14T01:03:00.0Z  INFO augmentagent::self_improve: auto-PR: PR #988: resumed and MERGED runs_today=2 daily_cap=3
";
        let poll = last_timestamp_with(log, r#"poll complete channel="gmail""#).expect("poll ts");
        assert_eq!(poll.format("%Y-%m-%dT%H:%M").to_string(), "2026-09-13T04:10");
        let loop_line = last_timestamp_with(log, "augmentagent::self_improve").expect("loop ts");
        assert_eq!(loop_line.format("%Y-%m-%dT%H:%M").to_string(), "2026-09-14T01:03");
        assert!(last_timestamp_with(log, "nothing matches this").is_none());

        let refusals = scan_repeated_refusals(log, t0() - Duration::days(3));
        assert_eq!(refusals.len(), 1, "the merge is not a refusal: {refusals:?}");
        let (pr, reason, times) = &refusals[0];
        assert_eq!(*pr, 987);
        assert_eq!(*times, 2, "the run counters must not split the group");
        assert!(reason.contains("Cargo.lock"));
    }

    /// #1030 C5 — a quota pause and a wedged loop look identical from
    /// outside: no PRs, no merges, ticks producing nothing. The watchdog has
    /// to tell them apart, because one says wait and the other says go and fix
    /// something.
    #[test]
    fn a_provider_hold_is_reported_as_a_pause_not_an_outage() {
        let found = analyze(
            &HealthInputs {
                last_provider_hold: Some(t0() - Duration::minutes(10)),
                ..healthy()
            },
            &Thresholds::default(),
        );
        let hold = found
            .iter()
            .find(|f| f.code == "provider-hold")
            .expect("a recent hold must be reported");
        assert!(
            matches!(hold.severity, Severity::Warn),
            "a quota pause is not an alert: nothing is broken"
        );
        assert!(
            hold.detail.contains("quota") && hold.detail.contains("Nothing is broken"),
            "say plainly that this is a pause: {}",
            hold.detail
        );

        // C5 proper: the hold must SUPPRESS what it explains, not merely sit
        // beside it. A pause reported next to an outage is still an outage to
        // whoever is reading at 2am.
        let wedged_looking = HealthInputs {
            last_provider_hold: Some(t0() - Duration::minutes(10)),
            last_loop_line: Some(t0() - Duration::hours(6)),
            last_merge: Some(t0() - Duration::days(9)),
            ..healthy()
        };
        let quiet = analyze(&wedged_looking, &Thresholds::default());
        assert!(
            !quiet.iter().any(|f| f.code == "loop-silent"),
            "loop-silent must not fire while a fresh hold explains the quiet: {:?}",
            quiet.iter().map(|f| f.code).collect::<Vec<_>>()
        );
        assert!(quiet.iter().any(|f| f.code == "provider-hold"));
        // #1708 supersedes the old C5 masking of no-progress: a hold explains
        // a quiet tick, not nine days without an autonomous merge.
        let stalled = quiet.iter().find(|f| f.code == "no-progress")
            .expect("a fresh hold must not hide days without autonomous progress");
        assert_eq!(stalled.severity, Severity::Alert);

        // Without the hold, the same evidence IS an outage.
        let no_hold = analyze(
            &HealthInputs { last_provider_hold: None, ..wedged_looking },
            &Thresholds::default(),
        );
        assert!(
            no_hold.iter().any(|f| f.code == "loop-silent"),
            "the suppression must depend on the hold, not hide the rule"
        );

        // Stale holds stop explaining anything.
        let stale = analyze(
            &HealthInputs {
                last_provider_hold: Some(t0() - Duration::minutes(PROVIDER_HOLD_FRESH_MINS + 30)),
                ..healthy()
            },
            &Thresholds::default(),
        );
        assert!(
            !stale.iter().any(|f| f.code == "provider-hold"),
            "an old pause must not keep excusing a quiet loop"
        );
    }

    #[test]
    fn review_hold_billing_is_independent_of_provider_capacity() {
        let i = HealthInputs {
            unreviewable_drafts: vec![(1941, "no-reviewer-capacity".into(), "review did not complete".into(), 1)],
            ..healthy()
        };
        let findings = analyze(&i, &Thresholds::default());
        let held = findings.iter().find(|f| f.code == "review-held").unwrap();
        assert!(!held.detail.contains("unbilled"), "a review hold does not establish whether model work was billed: {}", held.detail);
    }

    #[test]
    fn review_evidence_holds_do_not_prescribe_provider_capacity_repairs() {
        for code in ["review-evidence-budget", "review-recovery-required"] {
            let i = HealthInputs {
                unreviewable_drafts: vec![(1941, code.into(), "review evidence needs recovery".into(), 1)],
                ..healthy()
            };
            let findings = analyze(&i, &Thresholds::default());
            let held = findings.iter().find(|f| f.code == "review-held").unwrap();
            assert!(held.fix.contains("evidence"), "{}", held.fix);
            assert!(!held.fix.contains("capacity"), "{}", held.fix);
            assert!(!held.fix.contains("reasoner-selftest"), "{}", held.fix);
            assert!(!held.detail.contains("unbilled"), "the review hold has no billing evidence: {}", held.detail);
        }
    }

    /// #1037 C6 — a draft the loop cannot get independently reviewed looks,
    /// from outside, like a wedged loop: a PR that never moves and ticks that
    /// end with nothing. It is neither wedged nor spending, and the watchdog
    /// has to say which of the three reasons is holding it, because each one
    /// is fixed by a different person doing a different thing.
    #[test]
    fn a_draft_held_for_review_is_reported_as_held_not_as_a_wedged_loop() {
        let i = HealthInputs {
            unreviewable_drafts: vec![
                (1000, "provenance-unknown".into(),
                 "provenance unknown: there is no complete record of which providers built this draft".into(), 1),
                (1001, "reviewer-latched".into(),
                 "reviewer latched until 2026-09-14 13:30 UTC (claude)".into(), 2),
                (1002, "no-reviewer-capacity".into(),
                 "no reviewer capacity: no independent reviewer (codex) is configured and able to serve".into(), 1),
            ],
            // All three are also old drafts: the specific finding explains
            // them, so the generic one must not report them a second time.
            draft_ages_days: vec![(1000, 9), (1001, 9), (1002, 9), (987, 9)],
            ..healthy()
        };
        let f = analyze(&i, &Thresholds::default());
        let held = f
            .iter()
            .find(|x| x.code == "review-held")
            .expect("drafts held for review must be reported under their own code");
        assert_eq!(held.severity, Severity::Warn, "held is not an outage");
        for (pr, reason) in [
            ("#1000", "provenance unknown"),
            ("#1001", "reviewer latched until 2026-09-14 13:30 UTC"),
            ("#1002", "no reviewer capacity"),
        ] {
            assert!(held.detail.contains(pr) && held.detail.contains(reason), "{}", held.detail);
        }
        assert!(held.detail.contains("waiting 2 days"), "the wait is visible: {}", held.detail);
        assert!(
            held.detail.contains("awaiting independent review") && !held.detail.contains("unbilled"),
            "a review hold cannot establish whether model work was spent: {}",
            held.detail
        );
        for fix in ["human", "reasoner-selftest"] {
            assert!(held.fix.contains(fix), "each reason gets its own fix ({fix}): {}", held.fix);
        }
        assert!(!f.iter().any(|x| x.code == "loop-silent" || x.code == "reasoner-wedged"));
        let stale = f.iter().find(|x| x.code == "draft-stale").expect("#987 is still stale");
        assert!(!stale.detail.contains("#1000") && stale.detail.contains("#987"), "{}", stale.detail);

        // A draft that has since closed or merged is history, not a hold.
        let closed = HealthInputs { open_prs: Some(vec![987]), ..i.clone() };
        assert!(!analyze(&closed, &Thresholds::default()).iter().any(|x| x.code == "review-held"));
        let mut prolonged = i.clone();
        prolonged.unreviewable_drafts[1].3 = 3;
        let alerts = analyze(&prolonged, &Thresholds::default());
        let alert = alerts.iter().find(|x| x.code == "review-held").unwrap();
        assert_eq!(alert.severity, Severity::Alert);
        assert!(alert.detail.contains("remain queued for recovery"));
        assert!(!alert.detail.contains("gives up"));
        // And with nothing held, nothing is said.
        assert!(analyze(&healthy(), &Thresholds::default()).is_empty());
    }

    /// #1171 — the incident. The loop rewrites `autopr-baseline.json` (fresh
    /// mtime) on every new `origin/main` commit and every full re-check, so a
    /// `main` red across a series of commits used to reset the 6-hour clock on
    /// every rewrite and `red-main-stuck` could never fire. The fix keys on a
    /// durable `red_since` written by the loop, so a fresh mtime no longer
    /// hides a stale red main.
    #[test]
    fn red_since_prefers_the_durable_stamp_over_a_fresh_mtime() {
        let red = BaselineRed {
            sha: "abc".into(),
            red_since: Some(t0() - Duration::hours(10)),
            mtime: t0(), // just rewritten this tick
        };
        let since = resolve_red_since(Some(red), Some("abc")).expect("a red main is known");
        assert_eq!(
            since,
            t0() - Duration::hours(10),
            "the durable stamp must win over a just-reset mtime"
        );
        // Fed to the pure rule, the false green is gone: a main red for 10h fires.
        let f = analyze(
            &HealthInputs { red_main_since: Some(since), ..healthy() },
            &Thresholds::default(),
        );
        assert_eq!(codes(&f), vec!["red-main-stuck"]);
    }

    /// #1171 — a verdict cached for a commit that is no longer `origin/main`
    /// is stale: `main` may now be green, or a fresh red the loop has not yet
    /// re-checked. Either way it is not evidence about `main` right now, so it
    /// must not raise an alert (the loop re-checks on its next tick).
    #[test]
    fn a_superseded_red_verdict_is_not_reported_as_red_main() {
        let red = BaselineRed {
            sha: "old".into(),
            red_since: Some(t0() - Duration::hours(10)),
            mtime: t0(),
        };
        assert!(
            resolve_red_since(Some(red), Some("new")).is_none(),
            "a verdict about a superseded commit is unknown, not red"
        );
    }

    /// #1171 — a cache written before `red_since` existed still works: mtime is
    /// the best available "since", but only while the verdict is about the main
    /// we have now. Offline (main unknown) stays best-effort rather than blind.
    #[test]
    fn red_since_falls_back_to_mtime_for_a_pre_upgrade_cache() {
        let red = BaselineRed {
            sha: "abc".into(),
            red_since: None,
            mtime: t0() - Duration::hours(8),
        };
        assert_eq!(
            resolve_red_since(Some(red.clone()), Some("abc")),
            Some(t0() - Duration::hours(8)),
            "no durable stamp ⇒ mtime, when the sha matches current main"
        );
        assert_eq!(
            resolve_red_since(Some(red), None),
            Some(t0() - Duration::hours(8)),
            "offline: keep the best-effort answer rather than going blind"
        );
        assert!(resolve_red_since(None, Some("abc")).is_none(), "no cache ⇒ nothing");
    }

    /// #1171 — reading the on-disk cache: a red record (by failing tests OR by
    /// a build error) is returned with its durable stamp; a green cache is not
    /// a red record; an unreadable/missing file is `None`.
    #[test]
    fn read_baseline_red_parses_red_since_and_ignores_a_green_cache() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("autopr-baseline.json");

        // Red with a durable stamp.
        std::fs::write(
            &p,
            r#"{"sha":"abc","failing":["x"],"full_checked":true,"gate_err":null,"red_since":"2026-09-14T02:00:00Z"}"#,
        )
        .unwrap();
        let r = read_baseline_red(dir.path()).expect("a red cache is read");
        assert_eq!(r.sha, "abc");
        assert_eq!(
            r.red_since,
            Some(
                DateTime::parse_from_rfc3339("2026-09-14T02:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );

        // Red by build error, no test names, no stamp (legacy): read, red_since None.
        std::fs::write(
            &p,
            r#"{"sha":"abc","failing":[],"full_checked":true,"gate_err":"cargo build failed"}"#,
        )
        .unwrap();
        let r = read_baseline_red(dir.path()).expect("a build-red cache is read");
        assert!(r.red_since.is_none(), "legacy cache has no durable stamp");

        // Green ⇒ not a red record.
        std::fs::write(
            &p,
            r#"{"sha":"abc","failing":[],"full_checked":true,"gate_err":null}"#,
        )
        .unwrap();
        assert!(read_baseline_red(dir.path()).is_none(), "green is not red");

        // Missing file ⇒ None.
        assert!(read_baseline_red(&dir.path().join("nope")).is_none());
    }
}

fn deployment_finding(report: &crate::autoship_deployment::Report) -> Option<Finding> {
    let inspection_failed=matches!(report.status.as_str(),"state-directory-unavailable"|
        "deployment-inspection-timeout"|"deployment-inspection-unavailable"|"deployment-report-invalid");
    if (!report.expected_active && !inspection_failed) || (report.matches && report.status == "configuration-matched") {
        return None;
    }
    let services = ["daemon", "worker"].into_iter().filter_map(|role| {
        report.services[role]["status"].as_str().map(|status| format!("{role}: {status}"))
    }).collect::<Vec<_>>().join("; ");
    Some(Finding {
        severity: Severity::Alert,
        code: "autoship-deployment-unverified",
        detail: format!("Autoship deployment configuration is unverified: {}; {}", report.status, services),
        fix: "Use the supported installer to select the shared native policy and the normal updater to deploy both services; verify autoship readiness afterward.".into(),
    })
}

#[cfg(test)]
#[path = "autopr_health_progress_tests.rs"]
mod progress_tests;

#[cfg(test)]
mod deployment_tests {
    #[test]
    fn deployment_mismatch_reports_worker_reason_and_ignores_disabled_autoship() {
        let mut report:crate::autoship_deployment::Report=serde_json::from_value(serde_json::json!({
            "status":"service-configuration-unverified","matches":false,"live_verified":false,
            "worker_running":false,"expected_active":true,
            "services":{"worker":{"status":"policy-not-selected"}}})).unwrap();
        let finding=super::deployment_finding(&report).expect("configured daemon must expose missing worker policy");
        assert_eq!(finding.code,"autoship-deployment-unverified");
        assert!(finding.detail.contains("worker: policy-not-selected"));
        report.expected_active=false;assert!(super::deployment_finding(&report).is_none());
        for status in ["state-directory-unavailable","deployment-inspection-timeout","deployment-inspection-unavailable","deployment-report-invalid"] {
            report.status=status.into();
            assert!(super::deployment_finding(&report).is_some(),"inspection failure {status} must be visible");
        }
        report.status="platform-unverified".into();assert!(super::deployment_finding(&report).is_none());
        report.expected_active=true;report.matches=true;report.status="configuration-matched".into();
        assert!(super::deployment_finding(&report).is_none());
    }

    #[test]
    fn a_snapshot_root_that_cannot_be_brought_under_budget_is_a_warning() {
        use super::*;
        let now = Utc::now();
        let mut input = HealthInputs { now_or_epoch: Some(now), daemon_active: true, ..Default::default() };
        let quiet = analyze(&input, &Thresholds::default());
        assert!(!quiet.iter().any(|f| f.code == "snapshot-budget"));
        input.snapshot_budget = Some(crate::deploy_snapshot::BudgetStatus {
            after_bytes: 9 * 1024 * 1024 * 1024,
            budget_bytes: 8 * 1024 * 1024 * 1024,
            blockers: vec![("pre-1609".into(), "pinned".into(), 1 << 30),
                ("probe".into(), "reference probe unavailable (pid 7)".into(), 1 << 30)],
        });
        let found: Vec<_> = analyze(&input, &Thresholds::default()).into_iter()
            .filter(|f| f.code == "snapshot-budget").collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].severity, Severity::Warn);
        assert!(found[0].detail.contains("pre-1609 (pinned"), "{}", found[0].detail);
        assert!(found[0].detail.contains("reference probe unavailable"), "{}", found[0].detail);
        assert!(!found[0].fix.contains("AUGMENTAGENT_DEPLOY_MAX_GB"));
        assert!(found[0].fix.contains("Do not raise the budget"));
    }
}
