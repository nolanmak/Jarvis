//! Process-shared provider cooldown latch (#655/#659).
//!
//! When a provider refuses on quota (or times out / errors provider-side),
//! the [`FallbackReasoner`](crate::fallback::FallbackReasoner) latches it
//! until a reset instant. The latch is a small JSON file — NOT in-memory
//! state — for two load-bearing reasons:
//!
//! 1. **It must survive daemon restarts.** The auto-updater bounces the
//!    service on every deploy; an in-memory latch would make each restart
//!    rediscover the outage the expensive way (one ~24k-token spawn per
//!    unread email per poll tick, the #448 failure shape).
//! 2. **It must be visible to CLI one-shots.** The digest timer, tone
//!    refresh, and wiki-migrate run as separate processes from the daemon;
//!    they share the file, so one process's refusal backs everyone off.
//!
//! Reads are per-check (the file is tiny; a poll tick does at most a few
//! reads), writes are atomic (`tmp` + rename) so concurrent processes never
//! observe a torn file.

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

/// One latched provider: don't spawn it again until `until`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CooldownEntry {
    pub until: DateTime<Utc>,
    /// Human-readable cause, e.g. the quota refusal text. Diagnostic only.
    pub reason: String,
    /// #1040 — consecutive unrecognised failures on write-capable calls, see
    /// [`CooldownLatch::strike`]. Not a latch by itself; an entry holding only
    /// strikes has an `until` in the past. Older binaries ignore the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strikes: Option<Strikes>,
    /// #2802 — a long latch (a quota wall days out) may still end early: a
    /// usage reset, a credit top-up. From this instant one caller may probe
    /// the provider ([`CooldownLatch::claim_probe`]); a success clears the
    /// latch, a failure leaves it and the next probe is one interval later.
    /// Older binaries ignore the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_after: Option<DateTime<Utc>>,
    /// #2400 — breaker bookkeeping for the reserved key the
    /// [`gateway_breaker`](crate::gateway_breaker) writes. Provider entries
    /// never carry one, and older binaries ignore the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breaker: Option<BreakerState>,
}

tokio::task_local! {
    /// #2802 — a due probe already claimed by an outer caller and not yet
    /// spent. A surface turn claims the probe to decide WHICH provider runs
    /// (see `surface_turn`), then dispatches through the fallback chain,
    /// which checks the same latch: without the handover the chain would
    /// find the claim gone and skip the very provider the turn is running
    /// on. The claim is spent by the first matching
    /// [`CooldownLatch::claim_probe`] inside the scope, so one claim is
    /// still exactly one probe.
    static PROBE_CLAIM: std::cell::Cell<Option<&'static str>>;
}

/// #2802 — run `call` holding a claimed probe for `provider` (nothing when
/// `None`). Only the task that scopes it sees the claim, exactly like the
/// native-session scope the same turn carries.
pub async fn with_probe_claim<F: std::future::Future>(
    provider: Option<&'static str>,
    call: F,
) -> F::Output {
    PROBE_CLAIM.scope(std::cell::Cell::new(provider), call).await
}

/// Take an outer caller's unspent claim for `provider`, if it holds one.
fn take_probe_claim(provider: &str) -> bool {
    PROBE_CLAIM
        .try_with(|held| {
            let mine = held.get().is_some_and(|claimed| claimed == provider);
            if mine {
                held.set(None);
            }
            mine
        })
        .unwrap_or(false)
}

/// #2802 — how often a long latch is re-probed. Env-tunable.
pub fn probe_interval() -> chrono::Duration {
    let secs = std::env::var("AUGMENTAGENT_COOLDOWN_PROBE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(1800);
    chrono::Duration::seconds(secs)
}

/// A run of consecutive unrecognised failures for one provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Strikes {
    pub count: u32,
    pub last: DateTime<Utc>,
}

/// #2400 — the persisted part of a breaker's state machine. Both fields
/// default, so a legacy or partially-written entry reads as a closed breaker
/// with no failure run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BreakerState {
    /// Consecutive qualifying failures since the last success.
    #[serde(default)]
    pub failures: u32,
    /// Length of the cooldown that [`CooldownEntry::until`] ends, in seconds.
    /// Zero while the breaker is closed; a positive value means open, and
    /// doubles on every failed probe.
    #[serde(default)]
    pub cooldown_secs: i64,
}

/// File-backed latch. Cheap to construct; holds no open handles.
#[derive(Debug, Clone)]
pub struct CooldownLatch {
    path: PathBuf,
}

impl CooldownLatch {
    /// System latch path: `AUGMENTAGENT_COOLDOWN_FILE` override (tests), else
    /// `reasoner-cooldowns.json` in the shared [`state_dir`](crate::state_dir)
    /// (same state dir as the daemon logs), else a cwd-relative fallback so a
    /// HOME-less environment still functions.
    pub fn system() -> Self {
        if let Ok(p) = std::env::var("AUGMENTAGENT_COOLDOWN_FILE") {
            if !p.trim().is_empty() {
                return Self { path: PathBuf::from(p) };
            }
        }
        let path = crate::state_dir::state_dir()
            .map(|dir| dir.join("reasoner-cooldowns.json"))
            .unwrap_or_else(|| PathBuf::from("reasoner-cooldowns.json"));
        Self { path }
    }

    /// Test constructor pinned to an explicit path.
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// The latch file this instance reads and writes.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn read_all(&self) -> BTreeMap<String, CooldownEntry> {
        let Ok(bytes) = std::fs::read(&self.path) else {
            return BTreeMap::new();
        };
        match serde_json::from_slice(&bytes) {
            Ok(map) => map,
            Err(e) => {
                // A torn/garbled file must never wedge the chain shut or
                // open — treat as empty and let the next write repair it.
                warn!(path = %self.path.display(), "cooldown file unreadable ({e}); ignoring");
                BTreeMap::new()
            }
        }
    }

    fn write_all(&self, map: &BTreeMap<String, CooldownEntry>) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Unique tmp per writer (#655 review): a fixed tmp name let two
        // concurrent processes interleave write/rename and publish a torn
        // file. Read-modify-write lost updates remain possible and are
        // accepted — a lost latch costs one extra probe, a lost clear costs
        // one skipped probe until expiry; a torn file would have wiped ALL
        // latches at once.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = self.path.with_extension(format!(
            "json.{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let body = match serde_json::to_vec_pretty(map) {
            Ok(b) => b,
            Err(e) => {
                warn!("cooldown serialize failed: {e}");
                return;
            }
        };
        if let Err(e) = std::fs::write(&tmp, body).and_then(|()| std::fs::rename(&tmp, &self.path))
        {
            // Best-effort by design: a read-only disk degrades to in-run
            // behavior (each process re-learns the outage) rather than
            // taking the reasoner down.
            warn!(path = %self.path.display(), "cooldown write failed: {e}");
        }
    }

    /// Is `provider` latched right now? Returns the reset instant if so.
    pub fn latched_until(&self, provider: &str) -> Option<DateTime<Utc>> {
        let entry = self.read_all().remove(provider)?;
        if entry.until > Utc::now() {
            Some(entry.until)
        } else {
            None
        }
    }

    /// Like [`latched_until`](Self::latched_until), plus the recorded reason:
    /// `(reset as unix seconds, reason)`. The auto-PR quota brake (#1215)
    /// counts only quota latches, and only the reason tells them apart.
    pub fn latched_entry(&self, provider: &str) -> Option<(i64, String)> {
        let entry = self.read_all().remove(provider)?;
        (entry.until > Utc::now()).then(|| (entry.until.timestamp(), entry.reason))
    }

    /// Latch `provider` until `until`. Later of (existing, new) wins so a
    /// racing shorter latch can't shrink a parsed reset time.
    pub fn latch(&self, provider: &str, until: DateTime<Utc>, reason: &str) {
        let mut map = self.read_all();
        let keep_existing = map
            .get(provider)
            .is_some_and(|e| e.until >= until && e.until > Utc::now());
        if keep_existing {
            return;
        }
        debug!(provider, %until, "latching provider cooldown");
        // Single-line, short reason: this file is durable local state and
        // `reasoner-selftest` prints it — never persist a wall of raw model
        // output or provider stderr here (#655 review).
        let reason: String = reason
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(160)
            .collect();
        // A latch longer than one probe interval is re-probed (#2802).
        let now = Utc::now();
        let probe_after = (until - now > probe_interval()).then(|| now + probe_interval());
        // A latch starts a new run: earlier strikes are spent.
        map.insert(
            provider.to_string(),
            CooldownEntry { until, reason, strikes: None, probe_after, breaker: None },
        );
        self.write_all(&map);
    }

    /// #2802 — may this caller probe latched `provider` now? True at most
    /// once per probe interval: the claim moves the next probe one interval
    /// on before returning, so concurrent callers do not all spawn it. A
    /// short latch (no probe instant) is never probed early. A claim an
    /// outer caller already took for this provider
    /// ([`with_probe_claim`]) is handed over here rather than competing
    /// with it for the next interval's probe.
    pub fn claim_probe(&self, provider: &str) -> bool {
        if take_probe_claim(provider) {
            return true;
        }
        let now = Utc::now();
        let mut map = self.read_all();
        let Some(entry) = map.get_mut(provider) else { return false };
        if entry.until <= now || !entry.probe_after.is_some_and(|at| at <= now) {
            return false;
        }
        entry.probe_after = Some(now + probe_interval());
        self.write_all(&map);
        true
    }

    /// #1040 — count one more consecutive unrecognised failure for `provider`
    /// and return the run length. A strike is not a latch (`latched_until`
    /// ignores it). The run ends on a success (`clear`), on a latch, or when
    /// the previous strike is older than `window`, so strikes days apart
    /// never add up to a backoff.
    pub fn strike(&self, provider: &str, window: chrono::Duration) -> u32 {
        let now = Utc::now();
        let mut map = self.read_all();
        let entry = map.entry(provider.to_string()).or_insert_with(|| CooldownEntry {
            until: now,
            reason: "unrecognised failures (not latched)".into(),
            strikes: None,
            probe_after: None,
            breaker: None,
        });
        let count = match entry.strikes {
            Some(run) if now - run.last <= window => run.count.saturating_add(1),
            _ => 1,
        };
        entry.strikes = Some(Strikes { count, last: now });
        self.write_all(&map);
        count
    }

    /// Clear `provider`'s latch (called on a successful call so recovery is
    /// observed immediately rather than waiting out a stale latch). No-op —
    /// and crucially no file write — when the provider isn't latched.
    pub fn clear(&self, provider: &str) {
        let mut map = self.read_all();
        if map.remove(provider).is_some() {
            self.write_all(&map);
        }
    }

    /// #2400 — the raw entry for `key`, expired or not. `latched_until` hides
    /// an expired entry; a keyed state machine (the gateway breaker) needs it,
    /// because an elapsed cooldown is precisely what makes its next probe due.
    pub fn entry(&self, key: &str) -> Option<CooldownEntry> {
        self.read_all().remove(key)
    }

    /// #2400 — read-modify-write one key through the same atomic write every
    /// other mutation uses, leaving the other entries untouched. Returning
    /// `None` removes the entry; an unchanged entry writes nothing.
    pub fn update_entry(
        &self,
        key: &str,
        update: impl FnOnce(Option<CooldownEntry>) -> Option<CooldownEntry>,
    ) {
        let mut map = self.read_all();
        let before = map.get(key).cloned();
        let after = update(before.clone());
        if before == after {
            return;
        }
        match after {
            Some(entry) => map.insert(key.to_string(), entry),
            None => map.remove(key),
        };
        self.write_all(&map);
    }

    /// All currently-active latches (for status surfaces).
    pub fn active(&self) -> BTreeMap<String, CooldownEntry> {
        let now = Utc::now();
        self.read_all()
            .into_iter()
            .filter(|(_, e)| e.until > now)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latch_persists_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cd.json"));

        assert!(latch.latched_until("claude").is_none());

        let until = Utc::now() + chrono::Duration::minutes(10);
        latch.latch("claude", until, "You've hit your session limit");
        assert_eq!(latch.latched_until("claude"), Some(until));

        // A second handle on the same path (≈ another process) sees it.
        let other = CooldownLatch::at(dir.path().join("cd.json"));
        assert_eq!(other.latched_until("claude"), Some(until));

        // Expired entries read as unlatched.
        latch.latch("gemini", Utc::now() - chrono::Duration::seconds(1), "past");
        assert!(latch.latched_until("gemini").is_none());

        // clear() removes.
        latch.clear("claude");
        assert!(other.latched_until("claude").is_none());
    }

    #[test]
    fn longer_existing_latch_wins() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cd.json"));
        let far = Utc::now() + chrono::Duration::hours(2);
        let near = Utc::now() + chrono::Duration::minutes(5);
        latch.latch("claude", far, "parsed reset");
        latch.latch("claude", near, "default cooldown");
        assert_eq!(latch.latched_until("claude"), Some(far));
    }

    #[test]
    fn strikes_count_a_run_that_success_latch_or_age_ends() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cd.json"));
        let window = chrono::Duration::hours(1);
        assert_eq!(latch.strike("codex", window), 1);
        assert_eq!(latch.strike("codex", window), 2);
        assert!(latch.latched_until("codex").is_none(), "a strike is not a latch");
        assert!(latch.active().is_empty(), "strike-only entries are not shown as latches");
        latch.clear("codex");
        assert_eq!(latch.strike("codex", window), 1, "a success ends the run");
        latch.latch("codex", Utc::now() + chrono::Duration::minutes(1), "backoff");
        assert!(latch.latched_until("codex").is_some());
        assert_eq!(latch.strike("codex", window), 1, "a latch ends the run");
        assert_eq!(latch.strike("codex", chrono::Duration::zero() - chrono::Duration::seconds(1)), 1,
            "a run older than the window starts over");
        // Other processes on older binaries still read the file.
        let raw = std::fs::read_to_string(dir.path().join("cd.json")).unwrap();
        #[derive(Deserialize)]
        struct Legacy { #[allow(dead_code)] until: DateTime<Utc>, #[allow(dead_code)] reason: String }
        let legacy: BTreeMap<String, Legacy> = serde_json::from_str(&raw).unwrap();
        assert!(legacy.contains_key("codex"));
    }

    #[test]
    fn keyed_entry_helpers_read_expired_entries_and_leave_others_alone() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cd.json"));
        let until = Utc::now() + chrono::Duration::minutes(5);
        latch.latch("claude", until, "quota");
        assert!(latch.entry("gateway").is_none());

        let state = BreakerState { failures: 2, cooldown_secs: 600 };
        latch.update_entry("gateway", |existing| {
            assert!(existing.is_none());
            Some(CooldownEntry {
                until: Utc::now() - chrono::Duration::minutes(1),
                reason: "expired cooldown".into(),
                strikes: None,
                probe_after: None,
                breaker: Some(state),
            })
        });
        assert!(latch.latched_until("gateway").is_none(), "latched_until hides an expired entry");
        assert_eq!(latch.entry("gateway").and_then(|e| e.breaker), Some(state),
            "entry() returns it, breaker metadata and all");
        assert_eq!(latch.latched_until("claude"), Some(until), "other entries survive the write");

        latch.update_entry("gateway", |_| None);
        assert!(latch.entry("gateway").is_none());
        assert_eq!(latch.latched_until("claude"), Some(until));

        std::fs::remove_file(latch.path()).unwrap();
        latch.update_entry("gateway", |existing| existing);
        assert!(!latch.path().exists(), "an unchanged entry writes nothing");
    }

    #[test]
    fn garbled_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cd.json");
        std::fs::write(&path, b"{not json").unwrap();
        let latch = CooldownLatch::at(path);
        assert!(latch.latched_until("claude").is_none());
        // And the next write repairs it.
        let until = Utc::now() + chrono::Duration::minutes(1);
        latch.latch("claude", until, "x");
        assert_eq!(latch.latched_until("claude"), Some(until));
    }

    /// #2802 — a weekly wall latches for days, but Claude may come back
    /// early. One caller per interval may probe; the claim is exclusive.
    #[test]
    fn a_long_latch_is_probed_once_per_interval() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cooldowns.json"));
        latch.latch("claude", Utc::now() + chrono::Duration::hours(40), "weekly limit");
        assert!(!latch.claim_probe("claude"), "not before the first interval");
        // A short latch is never probed early.
        latch.latch("codex", Utc::now() + chrono::Duration::minutes(1), "outage");
        assert!(latch.read_all()["codex"].probe_after.is_none());
        // The interval passes.
        let mut map = latch.read_all();
        map.get_mut("claude").unwrap().probe_after = Some(Utc::now() - chrono::Duration::seconds(1));
        latch.write_all(&map);
        assert!(latch.claim_probe("claude"), "the probe is due");
        assert!(!latch.claim_probe("claude"), "and claimed once");
        assert!(latch.latched_until("claude").is_some(), "probing does not clear the latch");
    }

    /// #2802 — a caller that claimed the probe to decide which provider runs
    /// hands that claim to the inner caller which actually spawns it, so the
    /// provider is not skipped as latched. Exactly one probe per claim, and
    /// only for the named provider.
    #[tokio::test]
    async fn a_scoped_claim_is_handed_to_the_inner_caller_once() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cooldowns.json"));
        latch.latch("claude", Utc::now() + chrono::Duration::hours(40), "weekly limit");
        latch.latch("codex", Utc::now() + chrono::Duration::hours(40), "weekly limit");
        assert!(!latch.claim_probe("claude"), "the first interval has not passed");
        with_probe_claim(Some("claude"), async {
            assert!(latch.claim_probe("claude"), "the outer claim is handed over");
            assert!(!latch.claim_probe("claude"), "one claim is one probe");
            assert!(!latch.claim_probe("codex"), "and belongs to one provider");
        })
        .await;
        // Outside the scope nothing is borrowed from an outer caller.
        assert!(!latch.claim_probe("claude"));
    }
}
