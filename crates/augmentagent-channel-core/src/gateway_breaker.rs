//! Process-shared breaker for the optional model gateway (#2400).
//!
//! A provider cooldown rests one provider when the provider refuses. This
//! breaker rests the *gateway* when the gateway refuses: the same request may
//! well succeed on the provider's own login, so the answer to a broken
//! gateway is to route around it rather than to latch the provider.
//!
//! Only three routed outcomes say the gateway is at fault — a `401` (the
//! gateway's credential, not ours, and an expired OAuth token is not
//! transient), a `5xx`, and a refused connection. Everything else, including
//! every failure of a call that never went through the gateway, leaves the
//! breaker untouched; see [`RoutedOutcome`]. A 401 opens immediately, the
//! other two after [`DEFAULT_THRESHOLD`] consecutive failures.
//!
//! State lives in the #655 cooldown file under one reserved key, for the
//! reasons that file exists at all: the breaker must survive the restarts the
//! auto-updater causes, and the daemon and the CLI one-shots must share it.
//! All of this state machine's inputs — the outcome and the instant — are
//! arguments, so callers and tests drive it deterministically. The breaker
//! only reports what it would do; routing stays off unless an operator
//! configured it.

use std::path::PathBuf;
use std::sync::LazyLock;

use chrono::{DateTime, Duration, Utc};
use tracing::{info, warn};

use crate::cooldown::{BreakerState, CooldownEntry, CooldownLatch};

/// Reserved cooldown-file key. Provider entries are keyed by provider name,
/// so a prefixed key cannot collide with one.
const GATEWAY_KEY: &str = "gateway:model-router";

/// Consecutive qualifying failures that open the breaker.
const DEFAULT_THRESHOLD: u32 = 3;

/// Positive-integer override of [`DEFAULT_THRESHOLD`]. Anything else (empty,
/// unparseable, zero, negative) keeps the default: a zero threshold would
/// open the breaker on a failure that has not happened yet.
const THRESHOLD_ENV: &str = "AUGMENTAGENT_GATEWAY_BREAKER_THRESHOLD";

/// How long the first open sends traffic direct.
const INITIAL_COOLDOWN: Duration = Duration::minutes(10);

/// Ceiling for the doubling backoff. A gateway outage that outlasts an hour
/// still gets probed once an hour: the probe is one cheap request, and a
/// closed-forever breaker would hide a gateway that came back.
const MAX_COOLDOWN: Duration = Duration::minutes(60);

/// What a routed call did, as far as this breaker is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutedOutcome {
    /// The gateway answered.
    Success,
    /// The gateway rejected the credential (`401`). Not transient.
    Unauthorized,
    /// The gateway or its upstream answered `5xx`.
    ServerError,
    /// Nothing was listening on the gateway's socket.
    ConnectionRefused,
    /// Any other routed failure: a quota wall, a bad request, a content-level
    /// refusal. The gateway relayed it; it did not cause it.
    OtherFailure,
    /// The call never went through the gateway.
    Unrouted,
}

impl RoutedOutcome {
    /// Classify a failed call. `routed` is whether the call actually went
    /// through the gateway, because nothing an unrouted call reports can be
    /// the gateway's fault.
    pub fn classify_failure(routed: bool, detail: &str) -> Self {
        if !routed {
            return Self::Unrouted;
        }
        let lower = detail.to_ascii_lowercase();
        match status(&lower) {
            Some(401) => Self::Unauthorized,
            Some(500..=599) => Self::ServerError,
            Some(_) => Self::OtherFailure,
            None if REFUSED.iter().any(|needle| lower.contains(needle)) => Self::ConnectionRefused,
            None => Self::OtherFailure,
        }
    }

    /// Whether this outcome may increment the failure run and open the
    /// breaker.
    fn qualifies(self) -> bool {
        matches!(self, Self::Unauthorized | Self::ServerError | Self::ConnectionRefused)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Unauthorized => "401",
            Self::ServerError => "5xx",
            Self::ConnectionRefused => "connection refused",
            Self::OtherFailure => "other failure",
            Self::Unrouted => "unrouted",
        }
    }
}

const REFUSED: &[&str] = &["connection refused", "econnrefused"];

/// The HTTP status a routed failure names, read only from the formats the
/// gateway and the provider CLIs actually print it in: codex's `unexpected
/// status 503 …` / `exceeded retry limit, last status: 529`, an HTTP status
/// line, Claude's `API Error: 401`, and the bracketed `[401]` the gateway
/// wraps an upstream status in. A three-digit number anywhere else decides
/// nothing — a content-level refusal can quote a pasted log (#1040).
fn status(lower: &str) -> Option<u16> {
    static STATUS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:unexpected status |exceeded retry limit, last status: ",
            r"|http/\d(?:\.\d)? |api error: |status code: |status: |\[)",
            r"(\d{3})\b",
        ))
        .expect("gateway status pattern")
    });
    STATUS.captures(lower)?[1].parse().ok()
}

/// Where this breaker says the next call should go. Permission, not
/// instruction: a caller with routing disabled goes direct regardless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteDecision {
    /// The breaker is closed.
    Gateway,
    /// The breaker is open and its cooldown is still running.
    Direct { until: DateTime<Utc> },
    /// The cooldown elapsed: spend one cheap request on the gateway and
    /// report the result through [`GatewayBreaker::record`].
    Probe,
}

/// A breaker state change. Returned (and logged) only when the state really
/// changed, so repeated failures or successes stay quiet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Opened,
    Closed,
}

fn threshold_from(raw: Option<&str>) -> u32 {
    raw.and_then(|raw| raw.trim().parse::<u32>().ok())
        .filter(|threshold| *threshold > 0)
        .unwrap_or(DEFAULT_THRESHOLD)
}

/// The next cooldown after one that ended in a failed probe. Doubles, capped.
fn next_cooldown(previous_secs: i64) -> Duration {
    if previous_secs <= 0 {
        return INITIAL_COOLDOWN;
    }
    Duration::seconds(previous_secs * 2).min(MAX_COOLDOWN)
}

/// File-backed breaker. Cheap to construct; holds no state of its own.
#[derive(Debug, Clone)]
pub struct GatewayBreaker {
    latch: CooldownLatch,
    threshold: u32,
}

impl GatewayBreaker {
    /// The system breaker, sharing the [`CooldownLatch::system`] file.
    pub fn system() -> Self {
        Self::with_latch(CooldownLatch::system())
    }

    /// Test constructor pinned to an explicit cooldown-file path.
    pub fn at(path: PathBuf) -> Self {
        Self::with_latch(CooldownLatch::at(path))
    }

    fn with_latch(latch: CooldownLatch) -> Self {
        let threshold = threshold_from(std::env::var(THRESHOLD_ENV).ok().as_deref());
        Self { latch, threshold }
    }

    /// Override the configured threshold. A zero is not a threshold, so it
    /// falls back to [`DEFAULT_THRESHOLD`] like a malformed override does.
    pub fn with_threshold(self, threshold: u32) -> Self {
        let threshold = if threshold == 0 { DEFAULT_THRESHOLD } else { threshold };
        Self { threshold, ..self }
    }

    /// Where the call at `now` should go.
    pub fn decide(&self, now: DateTime<Utc>) -> RouteDecision {
        match self.open_entry() {
            Some(entry) if entry.until > now => RouteDecision::Direct { until: entry.until },
            Some(_) => RouteDecision::Probe,
            None => RouteDecision::Gateway,
        }
    }

    /// Record what a routed call (or a due probe) did, and report the state
    /// change it caused, if any.
    pub fn record(&self, outcome: RoutedOutcome, now: DateTime<Utc>) -> Option<Transition> {
        match outcome {
            RoutedOutcome::Success => self.record_success(),
            outcome if outcome.qualifies() => self.record_failure(outcome, now),
            _ => None,
        }
    }

    /// The persisted entry when the breaker is open, else `None`. An entry
    /// whose cooldown elapsed is still open — that is what makes a probe due
    /// — so this reads the raw entry rather than the latch's active view.
    fn open_entry(&self) -> Option<CooldownEntry> {
        let entry = self.latch.entry(GATEWAY_KEY)?;
        entry.breaker.is_some_and(|state| state.cooldown_secs > 0).then_some(entry)
    }

    /// The gateway answered: the failure run is spent, and an open breaker
    /// closes. Reaching here means the caller either probed a due gateway or
    /// routed one this breaker never objected to.
    fn record_success(&self) -> Option<Transition> {
        let mut transition = None;
        self.latch.update_entry(GATEWAY_KEY, |existing| {
            let open = existing
                .as_ref()
                .and_then(|entry| entry.breaker)
                .is_some_and(|state| state.cooldown_secs > 0);
            if open {
                transition = Some(Transition::Closed);
            }
            None
        });
        if transition.is_some() {
            info!("model gateway breaker closed: a probe succeeded, resuming routed calls");
        }
        transition
    }

    fn record_failure(&self, outcome: RoutedOutcome, now: DateTime<Utc>) -> Option<Transition> {
        let threshold = self.threshold;
        // `(until, failures)` when this failure is the one that opened the
        // breaker, which is also the only case worth a log line.
        let mut opened = None;
        self.latch.update_entry(GATEWAY_KEY, |existing| {
            let prior = existing
                .as_ref()
                .and_then(|entry| entry.breaker)
                .unwrap_or_default();
            let was_open = prior.cooldown_secs > 0;
            if was_open && existing.as_ref().is_some_and(|entry| entry.until > now) {
                // The cooldown is still running: this call was not the probe
                // the breaker is waiting for, so it escalates nothing.
                return existing;
            }
            let failures = prior.failures.saturating_add(1);
            let open = was_open || outcome == RoutedOutcome::Unauthorized || failures >= threshold;
            let cooldown_secs = if open { next_cooldown(prior.cooldown_secs).num_seconds() } else { 0 };
            let until = now + Duration::seconds(cooldown_secs);
            if open && !was_open {
                opened = Some((until, failures));
            }
            Some(CooldownEntry {
                until,
                reason: if open {
                    format!("model gateway breaker open after {failures} routed {} failure(s)", outcome.label())
                } else {
                    format!("{failures} consecutive routed {} failure(s) at the model gateway", outcome.label())
                },
                strikes: None,
                // The breaker drives its own probes off an elapsed `until`.
                probe_after: None,
                breaker: Some(BreakerState { failures, cooldown_secs }),
            })
        });
        let (until, failures) = opened?;
        warn!(%until, failures, outcome = outcome.label(),
            "model gateway breaker open; routing direct until the next probe is due");
        Some(Transition::Opened)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// A breaker on a throwaway cooldown file, pinned to the shipped default
    /// threshold so an operator's environment cannot change what these cases
    /// assert.
    fn breaker_at(path: PathBuf) -> GatewayBreaker {
        GatewayBreaker::at(path).with_threshold(DEFAULT_THRESHOLD)
    }

    fn breaker(dir: &tempfile::TempDir) -> GatewayBreaker {
        breaker_at(dir.path().join("cooldowns.json"))
    }

    /// Fixed UTC wall clock: `t(7)` is 09:07 on one arbitrary day.
    fn t(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 29, 9, minute, 0).unwrap()
    }

    #[test]
    fn only_routed_401_5xx_and_refused_outcomes_touch_the_breaker() {
        use RoutedOutcome::*;
        for (detail, expected) in [
            ("[401] invalid bearer token", Unauthorized),
            ("API Error: 401 Unauthorized", Unauthorized),
            ("unexpected status 401: token expired", Unauthorized),
            ("[502] upstream failed", ServerError),
            ("unexpected status 503 Service Unavailable", ServerError),
            ("exceeded retry limit, last status: 529", ServerError),
            ("API Error: Connection refused (ECONNREFUSED)", ConnectionRefused),
            ("[429] rate limit exceeded", OtherFailure),
            ("[400] bad request", OtherFailure),
            ("the model refused: context window exceeded", OtherFailure),
            ("a pasted log mentioning 503 and 401 in prose", OtherFailure),
        ] {
            assert_eq!(RoutedOutcome::classify_failure(true, detail), expected, "{detail}");
            assert_eq!(RoutedOutcome::classify_failure(false, detail), Unrouted,
                "an unrouted call cannot be the gateway's fault: {detail}");
        }

        let dir = tempfile::tempdir().unwrap();
        for outcome in [OtherFailure, Unrouted] {
            let breaker = breaker_at(dir.path().join(format!("{outcome:?}.json")));
            for minute in 0..5 {
                assert_eq!(breaker.record(outcome, t(minute)), None, "{outcome:?}");
            }
            assert_eq!(breaker.decide(t(9)), RouteDecision::Gateway,
                "{outcome:?} must not open the breaker, however often it happens");
        }
    }

    #[test]
    fn a_routed_401_opens_the_breaker_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let breaker = breaker(&dir);
        assert_eq!(breaker.decide(t(0)), RouteDecision::Gateway);
        assert_eq!(breaker.record(RoutedOutcome::Unauthorized, t(0)), Some(Transition::Opened));
        assert_eq!(breaker.decide(t(1)), RouteDecision::Direct { until: t(10) });
        assert_eq!(breaker.record(RoutedOutcome::Unauthorized, t(2)), None,
            "a failure inside the cooldown is not a second open transition");
        assert_eq!(breaker.decide(t(9)), RouteDecision::Direct { until: t(10) },
            "and it does not extend the cooldown either");
    }

    #[test]
    fn three_consecutive_qualifying_failures_open_the_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let breaker = breaker(&dir);
        assert_eq!(breaker.record(RoutedOutcome::ServerError, t(0)), None);
        assert_eq!(breaker.record(RoutedOutcome::OtherFailure, t(1)), None,
            "a nonqualifying failure neither counts nor resets");
        assert_eq!(breaker.record(RoutedOutcome::ConnectionRefused, t(2)), None);
        assert_eq!(breaker.decide(t(3)), RouteDecision::Gateway,
            "two qualifying failures are below the threshold");
        assert_eq!(breaker.record(RoutedOutcome::ServerError, t(3)), Some(Transition::Opened));
        assert_eq!(breaker.decide(t(4)), RouteDecision::Direct { until: t(13) });
    }

    #[test]
    fn a_routed_success_resets_the_failure_run() {
        let dir = tempfile::tempdir().unwrap();
        let breaker = breaker(&dir);
        breaker.record(RoutedOutcome::ServerError, t(0));
        breaker.record(RoutedOutcome::ServerError, t(1));
        assert_eq!(breaker.record(RoutedOutcome::Success, t(2)), None,
            "a success below the threshold closes nothing because nothing was open");
        breaker.record(RoutedOutcome::ServerError, t(3));
        breaker.record(RoutedOutcome::ServerError, t(4));
        assert_eq!(breaker.decide(t(5)), RouteDecision::Gateway, "the run restarted at the success");
        assert_eq!(breaker.record(RoutedOutcome::ServerError, t(5)), Some(Transition::Opened));
    }

    #[test]
    fn the_threshold_defaults_to_three_unless_overridden_by_a_positive_integer() {
        assert_eq!(DEFAULT_THRESHOLD, 3);
        for raw in [None, Some(""), Some("three"), Some("0"), Some("-2"), Some("3.5")] {
            assert_eq!(threshold_from(raw), DEFAULT_THRESHOLD, "{raw:?}");
        }
        assert_eq!(threshold_from(Some("1")), 1);
        assert_eq!(threshold_from(Some(" 5 ")), 5);

        let dir = tempfile::tempdir().unwrap();
        let one = GatewayBreaker::at(dir.path().join("one.json")).with_threshold(1);
        assert_eq!(one.record(RoutedOutcome::ServerError, t(0)), Some(Transition::Opened),
            "an override of one opens on the first qualifying failure");

        let zero = GatewayBreaker::at(dir.path().join("zero.json")).with_threshold(0);
        assert_eq!(zero.record(RoutedOutcome::ServerError, t(0)), None);
        assert_eq!(zero.record(RoutedOutcome::ServerError, t(1)), None);
        assert_eq!(zero.record(RoutedOutcome::ServerError, t(2)), Some(Transition::Opened),
            "a zero threshold would open on every failure, so it falls back to the default");
    }

    #[test]
    fn a_breaker_on_the_same_file_observes_the_open_cooldown_and_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cooldowns.json");
        breaker_at(path.clone()).record(RoutedOutcome::Unauthorized, t(0));

        // A second instance: another process, or this one after a restart.
        let other = breaker_at(path.clone());
        assert_eq!(other.decide(t(5)), RouteDecision::Direct { until: t(10) });
        assert_eq!(other.decide(t(10)), RouteDecision::Probe, "an elapsed cooldown makes a probe due");
        assert_eq!(other.record(RoutedOutcome::ServerError, t(10)), None,
            "a failed probe reopens what was already open, so it is not a transition");

        let third = breaker_at(path);
        assert_eq!(third.decide(t(11)), RouteDecision::Direct { until: t(30) },
            "the doubled cooldown is persisted state, not instance state");
    }

    #[test]
    fn a_failed_probe_doubles_the_cooldown_up_to_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let breaker = breaker(&dir);
        let mut now = t(0);
        breaker.record(RoutedOutcome::Unauthorized, now);
        for minutes in [10, 20, 40, 60, 60] {
            assert_eq!(breaker.decide(now), RouteDecision::Direct { until: now + Duration::minutes(minutes) });
            now += Duration::minutes(minutes);
            assert_eq!(breaker.decide(now), RouteDecision::Probe);
            assert_eq!(breaker.record(RoutedOutcome::ServerError, now), None);
        }
    }

    #[test]
    fn a_successful_probe_closes_the_breaker_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let breaker = breaker(&dir);
        breaker.record(RoutedOutcome::Unauthorized, t(0));
        assert_eq!(breaker.decide(t(10)), RouteDecision::Probe);
        assert_eq!(breaker.record(RoutedOutcome::Success, t(10)), Some(Transition::Closed));
        assert_eq!(breaker.decide(t(11)), RouteDecision::Gateway);
        assert_eq!(breaker.record(RoutedOutcome::Success, t(11)), None,
            "a closed breaker does not close again");
        assert_eq!(breaker.record(RoutedOutcome::Success, t(12)), None);

        assert_eq!(breaker.record(RoutedOutcome::Unauthorized, t(13)), Some(Transition::Opened));
        assert_eq!(breaker.decide(t(14)), RouteDecision::Direct { until: t(23) },
            "the next outage starts from the initial cooldown, not the spent backoff");
    }

    #[test]
    fn breaker_state_coexists_with_provider_cooldown_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cooldowns.json");
        let latch = CooldownLatch::at(path.clone());
        let until = Utc::now() + chrono::Duration::hours(1);
        latch.latch("claude", until, "quota refusal");
        latch.strike("codex", chrono::Duration::hours(1));

        let breaker = breaker_at(path.clone());
        assert_eq!(breaker.record(RoutedOutcome::Unauthorized, t(0)), Some(Transition::Opened));
        assert_eq!(latch.latched_until("claude"), Some(until), "a provider latch survives a breaker write");
        assert_eq!(latch.entry("codex").and_then(|e| e.strikes).map(|s| s.count), Some(1));
        assert_eq!(breaker.decide(t(1)), RouteDecision::Direct { until: t(10) });

        // Older binaries and the provider paths still parse every entry.
        #[derive(serde::Deserialize)]
        struct Legacy {
            until: DateTime<Utc>,
            reason: String,
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let legacy: std::collections::BTreeMap<String, Legacy> = serde_json::from_str(&raw).unwrap();
        assert_eq!(legacy.len(), 3);
        let gateway = legacy.get(GATEWAY_KEY).expect("the breaker writes one reserved key");
        assert_eq!(gateway.until, t(10));
        assert!(!gateway.reason.is_empty(), "an operator reading the file must see a cause");
    }

    #[test]
    fn legacy_and_garbled_entries_read_as_a_closed_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.json");
        std::fs::write(&legacy, serde_json::to_vec(&serde_json::json!({
            GATEWAY_KEY: { "until": t(30), "reason": "written by an older binary" },
        })).unwrap()).unwrap();
        assert_eq!(breaker_at(legacy).decide(t(0)), RouteDecision::Gateway,
            "an entry without breaker metadata names no open breaker");

        let garbled = dir.path().join("garbled.json");
        std::fs::write(&garbled, b"{not json").unwrap();
        let breaker = breaker_at(garbled);
        assert_eq!(breaker.decide(t(0)), RouteDecision::Gateway);
        assert_eq!(breaker.record(RoutedOutcome::Unauthorized, t(0)), Some(Transition::Opened),
            "and the next write repairs the file");
        assert_eq!(breaker.decide(t(1)), RouteDecision::Direct { until: t(10) });
    }
}
