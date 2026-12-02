//! `/loop` — user-defined scheduled tasks (#104).
//!
//! Channel-agnostic registry (Discord is the first surface). A user types a
//! command in the query channel / DM:
//!
//! ```text
//! /loop <interval> <prompt|/slash>   create a loop
//! /loop list                         list this user's loops + last status
//! /loop stop <id>                    stop a loop
//! ```
//!
//! `<interval>` accepts `30m`, `2h`, `1d`, or a bare number of minutes. A
//! minimum-interval floor and a per-user max-active cap are enforced here, in
//! the command layer, so the scheduler stays dumb.
//!
//! The [`LoopScheduler`] ticks every 30s, finds loops whose `last_run +
//! interval` is due, runs the stored prompt through an injected [`LoopRunner`]
//! (the CLI wires the same reasoner the wiki-ask path uses), and posts
//! the result back to the originating channel/DM via an injected [`LoopPoster`].
//! Repeated failures auto-pause the loop (handled in the store).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use std::str::FromStr;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use augmentagent_store::{Store, UserLoop};

/// Floor on loop cadence (seconds). Defaults to `0` — no floor. Set
/// `AUGMENTAGENT_LOOP_MIN_INTERVAL_SECS` to re-enable a minimum if a
/// misbehaving loop ever becomes a real problem.
pub fn min_interval_secs() -> i64 {
    std::env::var("AUGMENTAGENT_LOOP_MIN_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// Per-user cap on simultaneously-active loops. Defaults to `i64::MAX` —
/// effectively no cap. Set `AUGMENTAGENT_LOOP_MAX_ACTIVE_PER_USER` to limit.
pub fn max_active_per_user() -> i64 {
    std::env::var("AUGMENTAGENT_LOOP_MAX_ACTIVE_PER_USER")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(i64::MAX)
}

/// Consecutive-failure count at which a loop auto-pauses. Defaults to
/// `i64::MAX` — never auto-pause. Set `AUGMENTAGENT_LOOP_PAUSE_AFTER_FAILURES`
/// to re-enable.
pub fn pause_after_failures() -> i64 {
    std::env::var("AUGMENTAGENT_LOOP_PAUSE_AFTER_FAILURES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(i64::MAX)
}

/// #1135 — spacing between reminder nags within one open cycle. Fixed at once
/// a day per the acceptance criterion; deliberately NOT operator-configurable,
/// so no env misconfig can make a reminder re-fire more often than daily.
/// Tests override the scheduler's snapshot of this value directly.
const NAG_INTERVAL_SECS: i64 = 86_400;

/// Runs a loop's stored prompt and returns the agent's text answer. The CLI
/// implements this against the same `FallbackReasoner` + `ask_opts` used for
/// wiki queries, so `/loop 1h what changed in my inbox` works exactly like
/// asking the bot directly.
#[async_trait]
pub trait LoopRunner: Send + Sync {
    /// `request_id` identifies this occurrence across scheduler restarts.
    async fn run_prompt(
        &self,
        request_id: &str,
        owner: &str,
        prompt: &str,
        model_profile: Option<&str>,
    ) -> anyhow::Result<String>;
}

#[path = "loop_coverage.rs"]
mod coverage;
#[path = "loop_delivery.rs"]
mod delivery;
pub use delivery::{
    own_send_addresses, parse_self_send_allowlist, self_send_allowed, self_send_allowlist, validate_prompt_file,
    LoopMailer, SELF_SEND_ENV,
};
#[cfg(test)]
#[path = "loop_delivery_tests.rs"]
mod delivery_tests;
#[path = "web_loops.rs"]
mod web;
pub use web::{
    handle_web_text, is_web_loop_text, parse_one_shot_reminder, parse_web_loop_ref, resolve_web_reminder,
    web_loop_ref, WebAwareLoopPoster, WebReminderOutcome, WEB_LOOP_CHANNEL,
};
#[cfg(test)]
#[path = "web_loops_tests.rs"]
mod web_tests;

fn loop_request_id(id: &str, created_at_ms: i64, last_run_ms: Option<i64>) -> String {
    // Until record_user_loop_run commits, retrying a crashed occurrence must
    // reuse its journal. The next recorded occurrence gets a different anchor.
    match last_run_ms {
        Some(previous) => format!("loop:{id}:after:{previous}"),
        None => format!("loop:{id}:created:{created_at_ms}"),
    }
}

/// Posts a loop's result back to the surface it was created from. Keyed by the
/// loop's `channel_ref` (a Discord channel/DM id, as a string).
#[async_trait]
pub trait LoopPoster: Send + Sync {
    async fn post_to(&self, channel_ref: &str, body: &str) -> anyhow::Result<()>;

    /// #1135 — post a reminder nag with Acknowledge / Dismiss controls. The
    /// default delegates to `post_to` (no buttons) so surfaces that don't
    /// implement interactive controls still deliver the text; the Discord CLI
    /// impl overrides this to attach the `reminder_buttons` row keyed by
    /// `loop_id` and `cycle_ms` (the open cycle the buttons resolve).
    async fn post_reminder(
        &self,
        channel_ref: &str,
        body: &str,
        _loop_id: &str,
        _cycle_ms: i64,
    ) -> anyhow::Result<()> {
        self.post_to(channel_ref, body).await
    }
}

/// Parses free-form `/loop <…>` create-text into a [`ParsedLoop`]. The CLI's
/// concrete impl asks the selected model (no tools) to extract `{interval, prompt,
/// duration?}` from arbitrary phrasing so we're not at the mercy of a
/// hand-written regex. Unit tests inject a deterministic stub that delegates
/// to the legacy [`parse_create_args`] regex parser — no `claude` spawn.
#[async_trait]
pub trait LoopCommandParser: Send + Sync {
    /// `raw` is the create-args after the `loop`/`/loop` prefix and
    /// subcommand keyword have been stripped — e.g. `every 5m hello world 🙂`.
    /// Returns a user-facing error string on failure (surfaced verbatim in the
    /// channel reply).
    async fn parse(&self, raw: &str, model_profile: Option<&str>) -> Result<ParsedLoop, String>;
}

/// If `text` starts with `/loop` or bare `loop` as a word, return everything
/// after the keyword (still untrimmed). Otherwise `None`.
///
/// "As a word" = followed by whitespace or end-of-input, so `loops are nice`
/// and `looper` do not match.
pub fn match_loop_prefix(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    for prefix in ["/loop", "loop"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                return Some(rest);
            }
        }
    }
    None
}

/// Parse a human interval into seconds. Accepts `45s`, `30m`, `2h`, `1d`, or a
/// bare integer interpreted as minutes. Returns `None` on garbage.
pub fn parse_interval(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (num, unit_secs): (&str, i64) = match raw.chars().last() {
        Some('s') => (&raw[..raw.len() - 1], 1),
        Some('m') => (&raw[..raw.len() - 1], 60),
        Some('h') => (&raw[..raw.len() - 1], 3600),
        Some('d') => (&raw[..raw.len() - 1], 86400),
        Some(c) if c.is_ascii_digit() => (raw, 60),
        _ => return None,
    };
    let n: i64 = num.trim().parse().ok()?;
    if n <= 0 {
        return None;
    }
    n.checked_mul(unit_secs)
}

/// Result of [`parse_create_args`]: the interval the loop ticks on, the
/// prompt to run each tick, and an optional total runtime before auto-stop.
///
/// `cron_expr` + `tz` (#231) are the alternate cron-style cadence form.
/// When `cron_expr` is `Some`, `interval_secs` is `0` and `tz` is
/// required. The natural-language parser may set both when the user
/// asked for "every Monday 9am Eastern" or similar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLoop {
    pub interval_secs: i64,
    pub prompt: String,
    /// Total runtime in seconds before the scheduler stops the loop. `None`
    /// means run forever (until manually stopped).
    pub duration_secs: Option<i64>,
    /// #231 — 5-field cron expression for day-of-week / hour-of-day style
    /// asks. Set by the LLM parser or explicit `cron:"…" tz:…` syntax.
    pub cron_expr: Option<String>,
    /// #231 — IANA timezone anchor for `cron_expr`. Required iff
    /// `cron_expr` is `Some`.
    pub tz: Option<String>,
    /// #1135 — opt into nag mode: re-fire once a day until Acknowledged /
    /// Dismissed. Default `false`; only the explicit create paths set it.
    pub nag_until_ack: bool,
}

/// Read `<N><unit>` (or `<N> <unit-word>`) at the start of `s`, returning the
/// resolved seconds and how many bytes were consumed. Recognises:
///
/// * `s`, `sec[s]`, `second[s]`
/// * `m`, `min[s]`, `minute[s]`
/// * `h`, `hr[s]`, `hour[s]`
/// * `d`, `day[s]`
///
/// Case-insensitive on the unit word. The numeric portion must be a positive
/// integer.
/// Also reads the delay of a one-time web reminder (#2817).
fn parse_time_at(s: &str) -> Option<(i64, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let n: i64 = s[..i].parse().ok()?;
    if n <= 0 {
        return None;
    }
    // Optional whitespace between number and unit ("5 mins" or "5m").
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let unit_start = i;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if unit_start == i {
        return None;
    }
    let unit_secs: i64 = match s[unit_start..i].to_ascii_lowercase().as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86400,
        _ => return None,
    };
    Some((n.checked_mul(unit_secs)?, i))
}

/// Whitespace-bordered, case-insensitive keyword match at `pos` in `bytes`.
#[allow(dead_code)]
fn match_kw(bytes: &[u8], pos: usize, kw: &[u8]) -> bool {
    if pos + kw.len() > bytes.len() {
        return false;
    }
    if !bytes[pos..pos + kw.len()].eq_ignore_ascii_case(kw) {
        return false;
    }
    let before_ok = pos == 0 || bytes[pos - 1].is_ascii_whitespace();
    let after_ok =
        pos + kw.len() == bytes.len() || bytes[pos + kw.len()].is_ascii_whitespace();
    before_ok && after_ok
}

#[allow(dead_code)]
fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Parse the create-loop arguments via a hand-written regex. Now used only by
/// tests (the production path uses an injected [`LoopCommandParser`] backed
/// by Claude); kept here as a deterministic test fixture covering two shapes:
///
/// 1. **Terse:** `<interval> <prompt…>` — e.g. `5m /digest`.
/// 2. **Natural:** `<prompt…> every <N> <unit> [for [the next] <N> <unit>]`
///    — e.g. `say hi every 5 mins for the next 15 mins`.
///
/// The trailing-`for` clause sets an auto-stop deadline (returned as
/// `duration_secs`). Interval-floor / max-active enforcement happens in
/// [`handle_loop_command`], not here.
#[allow(dead_code)]
pub fn parse_create_args(rest: &str) -> Result<ParsedLoop, String> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Err("usage: `/loop <interval> <prompt>`".to_string());
    }

    // 1) Terse leading-token form.
    let mut leading = rest.splitn(2, char::is_whitespace);
    let first = leading.next().unwrap_or("");
    if let Some(secs) = parse_interval(first) {
        let prompt = leading.next().unwrap_or("").trim();
        if prompt.is_empty() {
            return Err("usage: `/loop <interval> <prompt>`".to_string());
        }
        return Ok(ParsedLoop {
            interval_secs: secs,
            prompt: prompt.to_string(),
            duration_secs: None,
            cron_expr: None,
            tz: None,
            nag_until_ack: false,
        });
    }

    // 2) Natural form. Find every word-bounded "every" and try each from
    // right to left, so phrasings like "summarise every email every 1h"
    // pick the trailing clause as the cadence.
    let bytes = rest.as_bytes();
    let mut every_positions: Vec<usize> = Vec::new();
    let mut i = 0;
    while i + 5 <= bytes.len() {
        if match_kw(bytes, i, b"every") {
            every_positions.push(i);
            i += 5;
        } else {
            i += 1;
        }
    }

    for &start in every_positions.iter().rev() {
        let after_every = skip_ws(bytes, start + 5);
        // Must have whitespace after "every" before the number.
        if after_every == start + 5 && after_every != bytes.len() {
            continue;
        }
        let Some((interval_secs, consumed)) = parse_time_at(&rest[after_every..]) else {
            continue;
        };
        let mut tail = skip_ws(bytes, after_every + consumed);

        // Optional " for [the next] <N> <unit>" duration clause.
        let mut duration_secs: Option<i64> = None;
        if match_kw(bytes, tail, b"for") {
            let mut k = skip_ws(bytes, tail + 3);
            // Optional "the next" — both words must be present together.
            if match_kw(bytes, k, b"the") {
                let after_the = skip_ws(bytes, k + 3);
                if match_kw(bytes, after_the, b"next") {
                    k = skip_ws(bytes, after_the + 4);
                }
            }
            let Some((dur_secs, dur_consumed)) = parse_time_at(&rest[k..]) else {
                continue;
            };
            duration_secs = Some(dur_secs);
            tail = skip_ws(bytes, k + dur_consumed);
        }

        // The "every" clause (plus optional "for" tail) must extend to the
        // end of input — otherwise we'd be silently dropping user text.
        if tail != bytes.len() {
            continue;
        }
        let prompt = rest[..start].trim_end();
        if prompt.is_empty() {
            return Err("missing prompt before `every`".to_string());
        }
        return Ok(ParsedLoop {
            interval_secs,
            prompt: prompt.to_string(),
            duration_secs,
            cron_expr: None,
            tz: None,
            nag_until_ack: false,
        });
    }

    Err(
        "couldn't parse interval. use e.g. `30m`, `2h`, `1d`, \
         or `<prompt> every 5 mins`."
            .to_string(),
    )
}

/// Validate an already-parsed loop spec against the minimum-interval floor
/// and the duration-vs-interval invariant. Used by [`handle_loop_command`]
/// after the LLM parser returns, and by [`validate_create_args`] for tests.
///
/// `min_interval_secs <= 0` disables the floor (default behavior — see
/// [`min_interval_secs`]).
pub fn validate_parsed(
    parsed: &ParsedLoop,
    min_interval_secs: i64,
) -> Result<(), String> {
    if parsed.interval_secs <= 0 {
        return Err("interval must be positive".to_string());
    }
    if min_interval_secs > 0 && parsed.interval_secs < min_interval_secs {
        return Err(format!(
            "interval too short — minimum is {}.",
            fmt_interval(min_interval_secs)
        ));
    }
    if let Some(dur) = parsed.duration_secs {
        if dur < parsed.interval_secs {
            return Err(format!(
                "duration {} is shorter than interval {} — loop would never fire.",
                fmt_interval(dur),
                fmt_interval(parsed.interval_secs),
            ));
        }
    }
    Ok(())
}

/// Parse + validate create-loop arguments via the legacy regex parser. Kept
/// for unit tests so the test corpus doesn't need a `claude` spawn. Prod code
/// uses an injected [`LoopCommandParser`] + [`validate_parsed`] instead.
#[allow(dead_code)]
pub fn validate_create_args(
    rest: &str,
    min_interval_secs: i64,
) -> Result<ParsedLoop, String> {
    let parsed = parse_create_args(rest)?;
    validate_parsed(&parsed, min_interval_secs)?;
    Ok(parsed)
}

fn fmt_interval(secs: i64) -> String {
    if secs % 86400 == 0 {
        format!("{}d", secs / 86400)
    } else if secs % 3600 == 0 {
        format!("{}h", secs / 3600)
    } else if secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// Pure command handler. `owner` and `channel_ref` are the Discord user id and
/// channel/DM id (as strings) so the registry stays channel-agnostic. Returns
/// the reply text to post. No Discord types here — fully unit-testable with a
/// stub [`LoopCommandParser`].
///
/// `text` may include the leading `loop` or `/loop` keyword — both are
/// accepted via [`match_loop_prefix`]. If neither matches, the input is used
/// as-is (the dispatcher already gated on the keyword).
pub async fn handle_loop_command(
    store: Option<&Store>,
    parser: Option<&dyn LoopCommandParser>,
    owner: &str,
    channel_ref: &str,
    text: &str,
) -> String {
    handle_loop_command_with_model(store, parser, owner, channel_ref, text, None).await
}

/// Create commands capture the conversation's selected model. The pin stays
/// with the row when a later `/model` command changes the conversation.
pub async fn handle_loop_command_with_model(
    store: Option<&Store>,
    parser: Option<&dyn LoopCommandParser>,
    owner: &str,
    channel_ref: &str,
    text: &str,
    model_profile: Option<&str>,
) -> String {
    handle_loop_command_on(store, parser, "discord", owner, channel_ref, text, model_profile).await
}

/// [`handle_loop_command_with_model`] for a loop created on `channel`
/// (`discord`, or `web` for a Jarvis Dashboard thread, #2817).
pub async fn handle_loop_command_on(
    store: Option<&Store>,
    parser: Option<&dyn LoopCommandParser>,
    channel: &str,
    owner: &str,
    channel_ref: &str,
    text: &str,
    model_profile: Option<&str>,
) -> String {
    let Some(store) = store else {
        return "loop registry unavailable (store not wired)".to_string();
    };
    let rest = match_loop_prefix(text).unwrap_or(text).trim();
    let mut parts = rest.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").trim();

    match sub {
        "" | "help" => USAGE.to_string(),
        "list" => match store.list_user_loops(owner) {
            Ok(loops) if loops.is_empty() => {
                "you have no loops. create one: `loop 1h /digest`".to_string()
            }
            Ok(loops) => render_list(&loops),
            Err(e) => format!("⚠️ failed to list loops: {e}"),
        },
        "stop" => {
            let id = parts.next().unwrap_or("").trim();
            if id.is_empty() {
                return "usage: `loop stop <id>` (get ids from `loop list`)".to_string();
            }
            match store.stop_user_loop(owner, id) {
                Ok(true) => format!("🛑 stopped loop `{id}`"),
                Ok(false) => format!("no active loop `{id}` owned by you (already stopped?)"),
                Err(e) => format!("⚠️ failed to stop loop: {e}"),
            }
        }
        _ => {
            let Some(parser) = parser else {
                return "loop parser unavailable (reasoner not wired)".to_string();
            };
            let parsed = match parser.parse(rest, model_profile).await {
                Ok(p) => p,
                Err(e) => return e,
            };
            if let Err(e) = validate_parsed(&parsed, min_interval_secs()) {
                return e;
            }
            let cap = max_active_per_user();
            match store.count_active_user_loops(owner) {
                Ok(n) if n >= cap => {
                    return format!(
                        "you already have {cap} active loops (the max). \
                         stop one with `loop stop <id>` first."
                    );
                }
                Ok(_) => {}
                Err(e) => return format!("⚠️ failed to check loop count: {e}"),
            }
            // #108: budget the auto-stop deadline so all `duration/interval`
            // iterations actually fire. We add one full interval as grace so
            // the boundary iteration (the one due AT expiry) runs before the
            // expiry sweep claims the loop. Without this, scheduler tick
            // jitter (up to `tick_interval`, 30s) and runner latency (claude
            // spawn) routinely chop the last iteration — see #108 where a
            // `loop every 1m for 5m` only delivered iteration 1/5.
            let expires_at_ms = parsed.duration_secs.map(|d| {
                let grace = parsed.interval_secs;
                now_millis().saturating_add(
                    d.saturating_add(grace).saturating_mul(1000),
                )
            });
            match store.create_user_loop_with_model(
                owner,
                channel,
                channel_ref,
                parsed.interval_secs,
                &parsed.prompt,
                expires_at_ms,
                parsed.cron_expr.as_deref(),
                parsed.tz.as_deref(),
                model_profile,
                parsed.nag_until_ack,
            ) {
                Ok(id) => match parsed.duration_secs {
                    Some(dur) => format!(
                        "✅ loop `{id}` created — every {}, auto-stops after {} — I'll run: _{}_\nfirst run within {}.",
                        fmt_interval(parsed.interval_secs),
                        fmt_interval(dur),
                        truncate(&parsed.prompt, 200),
                        fmt_interval(parsed.interval_secs),
                    ),
                    None => format!(
                        "✅ loop `{id}` created — every {} I'll run: _{}_\nfirst run within {}.",
                        fmt_interval(parsed.interval_secs),
                        truncate(&parsed.prompt, 200),
                        fmt_interval(parsed.interval_secs),
                    ),
                },
                Err(e) => format!("⚠️ failed to create loop: {e}"),
            }
        }
    }
}

const USAGE: &str = "**loop** — scheduled tasks (leading `/` optional)\n\
    • `loop <interval> <prompt or /slash>` — e.g. `loop 30m /digest`\n\
    • `loop <prompt> every <N> <unit>` — e.g. `loop say hi every 5m`\n\
    • clauses may appear in any order; phrasing is parsed by Claude\n\
    • append `for <N> <unit>` to auto-stop — e.g. `… every 5m for the next 15m`\n\
    • `loop list` — your loops + last status\n\
    • `loop stop <id>` — stop a loop";

fn render_list(loops: &[UserLoop]) -> String {
    let mut out = String::from("**Your loops**\n");
    for l in loops {
        let last = match (l.last_run_ms, l.last_status.as_deref()) {
            (Some(_), Some(s)) => format!("last: {}", truncate(s, 80)),
            _ => "last: (not run yet)".to_string(),
        };
        let status_badge = match l.status.as_str() {
            "active" => "🟢",
            "paused" => "⏸️ (paused after repeated failures)",
            _ => "⚪",
        };
        let expiry = match l.expires_at_ms {
            Some(t) => {
                let now = now_millis();
                if t > now {
                    format!(" · stops in {}", fmt_interval((t - now) / 1000))
                } else {
                    " · expired".to_string()
                }
            }
            None => String::new(),
        };
        out.push_str(&format!(
            "• `{}` {} every {}{} · model {} — _{}_\n   {}\n",
            l.id,
            status_badge,
            fmt_interval(l.interval_secs),
            expiry,
            l.model_profile.as_deref().unwrap_or("default"),
            truncate(&l.prompt, 120),
            last,
        ));
    }
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}

/// Drives due loops. Ticks every `tick_interval`; for each `active` loop whose
/// `last_run_ms + interval` is in the past (or which has never run), runs the
/// prompt and posts the result back. Failures are recorded so the store can
/// auto-pause after repeated trouble.
pub struct LoopScheduler {
    store: Arc<Store>,
    runner: Arc<dyn LoopRunner>,
    poster: Arc<dyn LoopPoster>,
    tick_interval: Duration,
    /// #1135 — spacing between re-nags within one open cycle. Seeded from the
    /// fixed daily `NAG_INTERVAL_SECS`; tests override this field directly.
    nag_interval_secs: i64,
    /// #2246 — sends finding emails; `None` refuses email delivery.
    mailer: Option<Arc<dyn LoopMailer>>,
    /// #2246 — where `--prompt-file` paths resolve.
    wiki_root: Option<std::path::PathBuf>,
    /// #2246 — fixed allowlist for tests; `None` reads the environment.
    self_send: Option<Vec<String>>,
}

impl LoopScheduler {
    pub fn new(
        store: Arc<Store>,
        runner: Arc<dyn LoopRunner>,
        poster: Arc<dyn LoopPoster>,
    ) -> Self {
        Self {
            store,
            runner,
            poster,
            tick_interval: Duration::from_secs(30),
            nag_interval_secs: NAG_INTERVAL_SECS,
            mailer: None,
            wiki_root: None,
            self_send: None,
        }
    }

    /// #2246 — let loops email findings to allowlisted owner addresses.
    pub fn with_mailer(mut self, mailer: Arc<dyn LoopMailer>) -> Self {
        self.mailer = Some(mailer);
        self
    }

    /// #2246 — the wiki that `--prompt-file` paths are read from.
    pub fn with_wiki_root(mut self, wiki_root: std::path::PathBuf) -> Self {
        self.wiki_root = Some(wiki_root);
        self
    }

    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval(self.tick_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        info!("loop scheduler online (tick {:?})", self.tick_interval);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    info!("loop scheduler: shutdown");
                    return Ok(());
                }
                _ = ticker.tick() => {
                    if let Err(e) = self.tick().await {
                        error!("loop scheduler tick failed: {e:#}");
                    }
                }
            }
        }
    }

    async fn tick(&self) -> anyhow::Result<()> {
        let now = now_millis();
        // #108: run any due iterations BEFORE the expiry sweep. If we swept
        // first, a loop whose final iteration is due at the exact tick that
        // crosses `expires_at_ms` would be stopped without ever firing that
        // iteration. Since `expires_at_ms` is now budgeted with an interval
        // of grace at creation time, this ordering guarantees the boundary
        // iteration always runs.
        let loops = self.store.list_active_user_loops()?;
        // #2817 — loops whose run this tick was their last one: the result
        // just posted, so an expiry notice right after it says nothing new.
        let mut final_runs = std::collections::HashSet::new();
        for l in loops {
            // A completed final delivery can survive a crash before the expiry
            // sweep. Never turn that recovery into a new model occurrence.
            if l.expires_at_ms.is_some_and(|expires| expires<=now && l.last_run_ms.is_some_and(|last|last>=expires)) { continue; }
            // #1135 — a reminder loop with an OPEN nag cycle re-fires on the
            // nag cadence (once a day by default), anchored on its last fire,
            // ignoring the base cron/interval schedule until the owner
            // Acknowledges or Dismisses (which clears `nag_cycle_ms`).
            // `last_run_ms` is always Some once a cycle has been opened.
            let due_at = if l.nag_until_ack && l.nag_cycle_ms.is_some() {
                l.last_run_ms
                    .map(|t| t + self.nag_interval_secs * 1000)
                    .unwrap_or(0)
            }
            // #231 — cron-style loops (`cron_expr` + `tz`) compute next
            // firing via the cron crate anchored in the row's tz. Plain
            // interval loops keep the legacy arithmetic (back-compat for
            // every existing row, which has cron_expr = NULL).
            else if let (Some(cron_expr), Some(tz)) =
                (l.cron_expr.as_deref(), l.tz.as_deref())
            {
                match next_cron_firing_ms(cron_expr, tz, l.last_run_ms, l.created_at_ms) {
                    Some(next) => next,
                    None => {
                        warn!(
                            loop_id = %l.id,
                            cron_expr = cron_expr,
                            tz = tz,
                            "cron loop has no next firing or invalid expr/tz — skipping"
                        );
                        continue;
                    }
                }
            } else {
                l.last_run_ms
                    .map(|t| t + l.interval_secs * 1000)
                    .unwrap_or(0)
            };
            if due_at > now {
                continue;
            }
            self.run_one(&l, due_at).await;
            if l.expires_at_ms.is_some_and(|expires| expires <= now_millis()) {
                final_runs.insert(l.id.clone());
            }
        }
        // Sweep any loops whose `for <duration>` deadline has passed. The
        // store stops them in one statement and returns the surface info so
        // we can post a one-line notice back. Done AFTER processing due
        // iterations so the final iteration always lands.
        let sweep_now = now_millis();
        match self.store.stop_expired_user_loops(sweep_now) {
            Ok(expired) => {
                for (id, _channel, channel_ref) in expired {
                    if final_runs.contains(&id) {
                        continue;
                    }
                    let body = format!("🛑 loop `{id}` expired (duration reached)");
                    if let Err(e) = self.poster.post_to(&channel_ref, &body).await {
                        warn!(loop_id = %id, "expiry-notice post failed: {e:#}");
                    }
                }
            }
            Err(e) => warn!("stop_expired_user_loops failed: {e:#}"),
        }
        Ok(())
    }

    /// `due_at` is the schedule time this fire satisfied — used to stamp a
    /// freshly-opened nag cycle (#1135).
    async fn run_one(&self, l: &UserLoop, due_at: i64) {
        info!(loop_id = %l.id, "running loop");
        // #1135 — scheduled boundary this fire satisfied: the cycle marker, and
        // the base-cadence anchor restored on Ack/Dismiss. A never-run interval
        // loop has due_at == 0, so anchor on the fire time (not the epoch).
        let cycle_ms = if due_at > 0 { due_at } else { now_millis() };
        let pause_after = pause_after_failures();
        let request_id = loop_request_id(&l.id, l.created_at_ms, l.last_run_ms);
        let options = match self.store.loop_options(&l.id) {
            Ok(options) => options,
            Err(error) => { warn!(loop_id = %l.id, "loop options unavailable: {error:#}"); return; }
        };
        // #2246 — a missing instructions file fails this occurrence without a
        // model call. An occurrence that already has an answer only needs
        // delivering, so it carries on with the stored prompt.
        let base = match delivery::base_prompt(l, &options, self.wiki_root.as_deref()) {
            Ok(base) => base,
            Err(reason) => {
                if !matches!(self.store.loop_delivery_answer(&request_id), Ok(Some(_))) {
                    warn!(loop_id = %l.id, "loop prompt file unavailable: {reason}");
                    match self.store.prepare_loop_occurrence(&l.id, &request_id, &l.prompt) {
                        Ok(row) if row.state != "delivered" => {
                            let _ = self.store.fail_loop_occurrence(&request_id, &reason, false, pause_after);
                        }
                        Ok(_) => {}
                        Err(error) => warn!(loop_id = %l.id, "loop journal unavailable: {error:#}"),
                    }
                    return;
                }
                l.prompt.clone()
            }
        };
        let extra = delivery::prompt_extra(&self.store, l, &options, now_millis());
        let occurrence = match coverage::prompt(&self.store, l, &base, &extra).and_then(|prompt|
            self.store.prepare_loop_occurrence(&l.id, &request_id, &prompt).map_err(Into::into)) {
            Ok(row) => row,
            Err(error) => { warn!(loop_id = %l.id, "loop journal unavailable: {error:#}"); return; }
        };
        if occurrence.state == "delivered" { return; }
        match self.store.loop_delivery_retry_ready(&request_id,now_millis()) {
            Ok(true)=>{}, Ok(false)=>return,
            Err(error)=>{warn!(loop_id=%l.id,"delivery retry journal unavailable: {error}");return;}
        }
        let result = match self.store.loop_delivery_answer(&request_id) {
            Err(error)=>Err(error.into()),
            Ok(Some(answer)) => Ok(answer),
            Ok(None) => match self.store.loop_execution_prompt(&request_id) {
                Ok(prompt)=>self.runner.run_prompt(&request_id, &l.owner, &prompt, l.model_profile.as_deref()).await,
                Err(error)=>Err(error.into()),
            },
        };
        match result {
            Ok(raw_answer) => {
                if let Err(error) = self.store.save_loop_answer(&request_id, &raw_answer) {
                    warn!(loop_id = %l.id, "loop answer journal failed: {error:#}"); return;
                }
                let coverage::Decoded { mut answer, findings, empty_complete } = coverage::decode(&raw_answer);
                // #2246 — only findings not yet reported (or keyed ones due
                // again) are delivered and recorded.
                let fresh = delivery::fresh(&self.store, l, &options, &findings, now_millis());
                let duplicate = !l.nag_until_ack && !findings.is_empty() && fresh.is_empty();
                let quiet = !l.nag_until_ack && options.quiet_when_empty && empty_complete;
                if let Some(to) = options.email_to.as_deref().filter(|_| !fresh.is_empty()) {
                    let allowlist = self.self_send.clone().unwrap_or_else(|| delivery::own_send_addresses(&self.store, &std::env::var(SELF_SEND_ENV).unwrap_or_default()));
                    match delivery::email_findings(&self.store, self.mailer.as_ref(), &allowlist, l, &options, to, &request_id, &fresh).await {
                        Ok(subjects) => answer = delivery::receipt(to, &subjects),
                        Err(delivery::EmailError::Refused(reason)) => {
                            warn!(loop_id = %l.id, "{reason}");
                            let _ = self.store.fail_loop_occurrence(&request_id, &reason, false, pause_after);
                            return;
                        }
                        Err(delivery::EmailError::Send(reason)) => {
                            warn!(loop_id = %l.id, "{reason}");
                            let _ = self.store.fail_loop_occurrence(&request_id, &reason, true, pause_after);
                            return;
                        }
                    }
                }
                let findings = fresh;
                let header = format!("🔁 loop `{}` · _{}_", l.id, truncate(&l.prompt, 80));
                let body = loop_result_body(&header, &answer);
                // #1135 — nag loops post with Acknowledge / Dismiss controls;
                // everything else posts plain text. The buttons are keyed to
                // the cycle they resolve: the already-open marker, or (on the
                // first fire) the schedule time we're about to stamp below.
                let posted = if duplicate || quiet {
                    Ok(())
                } else if l.nag_until_ack {
                    let cycle_id = l.nag_cycle_ms.unwrap_or(cycle_ms);
                    self.poster
                        .post_reminder(&l.channel_ref, &body, &l.id, cycle_id)
                        .await
                } else {
                    self.poster.post_to(&l.channel_ref, &body).await
                };
                if let Err(e) = posted {
                    warn!(loop_id = %l.id, "loop post failed: {e:#}");
                    let _ = self.store.fail_loop_occurrence(&request_id, &format!("post failed: {e}"), true, pause_after);
                    return;
                }
                if let Err(error) = self.store.complete_loop_occurrence(&request_id, &findings) {
                    warn!(loop_id = %l.id, "loop completion journal failed: {error:#}"); return;
                }
                // #1135 — first fire of a scheduled cycle opens the nag so the
                // scheduler keeps re-nagging daily until Ack/Dismiss. Guarded
                // by `nag_cycle_ms IS NULL` in the store, so a re-nag within an
                // already-open cycle is a no-op.
                if l.nag_until_ack && l.nag_cycle_ms.is_none() {
                    if let Err(e) = self.store.open_nag_cycle(&l.id, cycle_ms) {
                        warn!(loop_id = %l.id, "open_nag_cycle failed: {e:#}");
                    }
                }
            }
            Err(e) => {
                warn!(loop_id = %l.id, "loop prompt failed: {e:#}");
                let _ = self.store.fail_loop_occurrence(&request_id, &format!("error: {e:#}"), false, pause_after);
            }
        }
    }
}

/// The posted text for one loop result. Loops draft through the wiki-ask
/// toolbelt but post through [`LoopPoster`], not `prepare_answer_delivery`,
/// so the #994 register audit runs here; it keys on a `register:` receipt,
/// so a receiptless status report or code output posts exactly as before.
fn loop_result_body(header: &str, answer: &str) -> String {
    let mut body = format!("{header}\n\n{answer}");
    for note in crate::register::audit_register_receipts(answer) {
        body.push_str("\n\u{26a0}\u{fe0f} ");
        body.push_str(&note);
    }
    body
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ----------------------------------------------------------------------
// #231 — cron-style scheduling helpers (shared by scheduler + CLI).
// ----------------------------------------------------------------------

/// Validate a 5-field cron expression by parsing it. Returns a
/// normalised form (always 6-field with seconds-prefix) that the cron
/// crate can consume directly.
///
/// **dow convention**: the user-facing form is **Unix cron** (0=Sun ..
/// 6=Sat, with 7 also accepted as Sun). The cron crate (and Quartz)
/// uses 1=Sun..7=Sat, which trips up everyone who has ever written a
/// crontab. We translate by mapping numeric dow fields to three-letter
/// names (SUN/MON/...) which both conventions agree on. Ranges, lists,
/// and steps in the dow field are passed through unchanged — users
/// using those should rely on names (`MON-FRI`, `MON,WED,FRI`) to avoid
/// the off-by-one entirely.
///
/// Returns the normalised (always 6-field) expression, or an error
/// string suitable for surfacing to the user.
pub fn normalize_and_validate_cron(expr: &str) -> Result<String, String> {
    let trimmed = expr.trim();
    let fields: Vec<&str> = trimmed.split_whitespace().collect();
    let mut six_field: Vec<String> = match fields.len() {
        5 => std::iter::once("0".to_string())
            .chain(fields.iter().map(|s| s.to_string()))
            .collect(),
        6 | 7 => fields.iter().map(|s| s.to_string()).collect(),
        n => {
            return Err(format!(
                "cron expression must have 5 fields (min hour dom month dow); got {n}"
            ))
        }
    };
    // Translate the dow field (index 5 in the 6-field form) from Unix
    // convention to a name, so `1` always means Monday regardless of
    // which crate is parsing.
    if let Some(dow) = six_field.get_mut(5) {
        *dow = translate_unix_dow(dow);
    }
    let normalized = six_field.join(" ");
    Schedule::from_str(&normalized).map_err(|e| format!("invalid cron expression: {e}"))?;
    Ok(normalized)
}

/// Map a single Unix dow numeric (0..7) to a name. Anything that
/// doesn't look like a bare numeric (e.g. `*`, `MON-FRI`, `1,3,5`) is
/// returned unchanged — let the cron crate handle (or reject) it.
fn translate_unix_dow(field: &str) -> String {
    let trimmed = field.trim();
    match trimmed.parse::<u8>() {
        Ok(n @ 0..=7) => match n {
            0 | 7 => "SUN".to_string(),
            1 => "MON".to_string(),
            2 => "TUE".to_string(),
            3 => "WED".to_string(),
            4 => "THU".to_string(),
            5 => "FRI".to_string(),
            6 => "SAT".to_string(),
            _ => unreachable!(),
        },
        _ => trimmed.to_string(),
    }
}

/// Validate an IANA timezone string. Returns the canonical form on
/// success (e.g. `America/New_York`), or an error suitable for the
/// user.
pub fn validate_tz(tz: &str) -> Result<String, String> {
    let parsed: Tz = tz
        .trim()
        .parse()
        .map_err(|_| format!("unknown IANA timezone: `{tz}`"))?;
    Ok(parsed.name().to_string())
}

/// Compute the next firing time for a cron loop, in epoch millis.
///
/// `cron_expr` is already-normalised (6-field) — same shape
/// [`normalize_and_validate_cron`] returns. `tz` is an IANA string.
///
/// Anchor: `last_run_ms` if set, else `created_at_ms` (a freshly
/// created loop should fire on its next cron tick, not retroactively).
/// Returns `None` if the cron expression or tz is malformed or if the
/// cron has no further occurrences in our window (unlikely for
/// recurring expressions).
pub fn next_cron_firing_ms(
    cron_expr: &str,
    tz: &str,
    last_run_ms: Option<i64>,
    created_at_ms: i64,
) -> Option<i64> {
    let normalized = normalize_and_validate_cron(cron_expr).ok()?;
    let schedule = Schedule::from_str(&normalized).ok()?;
    let zone: Tz = tz.parse().ok()?;
    let anchor_ms = last_run_ms.unwrap_or(created_at_ms);
    let anchor_utc: DateTime<Utc> = Utc.timestamp_millis_opt(anchor_ms).single()?;
    let anchor_in_tz = anchor_utc.with_timezone(&zone);
    let next = schedule.after(&anchor_in_tz).next()?;
    Some(next.with_timezone(&Utc).timestamp_millis())
}

#[cfg(test)]
mod cron_helpers_tests {
    use super::*;

    #[test]
    fn normalize_accepts_5_field_and_translates_unix_dow() {
        // Unix dow `1` = Monday → translated to `MON` for cron crate.
        let n = normalize_and_validate_cron("0 9 * * 1").unwrap();
        assert_eq!(n, "0 0 9 * * MON");
    }

    #[test]
    fn normalize_accepts_6_field_seconds() {
        // 6-field still gets dow translated.
        let n = normalize_and_validate_cron("0 0 9 * * 1").unwrap();
        assert_eq!(n, "0 0 9 * * MON");
    }

    #[test]
    fn normalize_translates_all_unix_dow_singletons() {
        for (unix, name) in [
            (0, "SUN"), (1, "MON"), (2, "TUE"), (3, "WED"),
            (4, "THU"), (5, "FRI"), (6, "SAT"), (7, "SUN"),
        ] {
            let n = normalize_and_validate_cron(&format!("0 9 * * {unix}")).unwrap();
            assert!(n.ends_with(name), "dow {unix} → {n}, expected ending {name}");
        }
    }

    #[test]
    fn normalize_passes_through_star_and_names() {
        assert_eq!(normalize_and_validate_cron("0 9 * * *").unwrap(), "0 0 9 * * *");
        assert_eq!(normalize_and_validate_cron("0 9 * * MON").unwrap(), "0 0 9 * * MON");
        // Lists / ranges pass through untranslated — users using these
        // should use names per the docs.
        assert_eq!(
            normalize_and_validate_cron("0 9 * * MON-FRI").unwrap(),
            "0 0 9 * * MON-FRI"
        );
    }

    #[test]
    fn normalize_rejects_garbage() {
        assert!(normalize_and_validate_cron("not a cron").is_err());
        assert!(normalize_and_validate_cron("9 * * 1").is_err()); // 4 fields
    }

    #[test]
    fn validate_tz_accepts_iana() {
        assert_eq!(validate_tz("America/New_York").unwrap(), "America/New_York");
        assert_eq!(validate_tz("UTC").unwrap(), "UTC");
        assert_eq!(validate_tz(" UTC ").unwrap(), "UTC");
    }

    #[test]
    fn validate_tz_rejects_garbage() {
        assert!(validate_tz("Mars/Olympus_Mons").is_err());
        assert!(validate_tz("EST5EDT_zzzz").is_err());
    }

    #[test]
    fn next_firing_is_in_future_relative_to_anchor() {
        // Anchor: 2026-01-05 (Monday) 15:30 UTC = 10:30 EST. Cron: every
        // Monday 9:00 EST (= 14:00 UTC). Already past 9:00 EST today, so
        // next firing must be 2026-01-12 14:00 UTC (next Monday).
        let anchor =
            Utc.with_ymd_and_hms(2026, 1, 5, 15, 30, 0).unwrap().timestamp_millis();
        let next = next_cron_firing_ms("0 9 * * 1", "America/New_York", None, anchor).unwrap();
        let next_utc = Utc.timestamp_millis_opt(next).single().unwrap();
        assert_eq!(next_utc.format("%Y-%m-%d %H:%M").to_string(), "2026-01-12 14:00");
    }

    #[test]
    fn next_firing_fires_same_day_when_anchor_is_before_cron_hour() {
        // Anchor: 2026-01-05 (Monday) 04:30 EST = 09:30 UTC. Cron: every
        // Monday 9:00 EST. Anchor is BEFORE today's firing, so next
        // firing is today at 14:00 UTC.
        let anchor =
            Utc.with_ymd_and_hms(2026, 1, 5, 9, 30, 0).unwrap().timestamp_millis();
        let next = next_cron_firing_ms("0 9 * * 1", "America/New_York", None, anchor).unwrap();
        let next_utc = Utc.timestamp_millis_opt(next).single().unwrap();
        assert_eq!(next_utc.format("%Y-%m-%d %H:%M").to_string(), "2026-01-05 14:00");
    }

    #[test]
    fn next_firing_handles_dst_spring_forward() {
        // 2026-03-08 02:00 EST → 03:00 EDT (DST starts). A cron "every day
        // 02:30 America/New_York" should skip the missing 02:30 on the
        // 8th and land on the 9th instead.
        let anchor =
            Utc.with_ymd_and_hms(2026, 3, 8, 6, 0, 0).unwrap().timestamp_millis(); // 01:00 EST
        let next = next_cron_firing_ms("30 2 * * *", "America/New_York", None, anchor).unwrap();
        let next_utc = Utc.timestamp_millis_opt(next).single().unwrap();
        // 02:30 EST on the 8th doesn't exist (we sprang forward at 02:00);
        // cron crate's after() should return the next valid 02:30 = the 9th.
        // 02:30 EDT on the 9th = 06:30 UTC.
        assert_eq!(next_utc.format("%Y-%m-%d %H:%M").to_string(), "2026-03-09 06:30");
    }

    #[test]
    fn next_firing_uses_last_run_when_present() {
        // last_run_ms supplied → anchor should be last_run, not created_at.
        let created = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap().timestamp_millis();
        let last_run = Utc.with_ymd_and_hms(2026, 1, 5, 14, 0, 0).unwrap().timestamp_millis();
        let next = next_cron_firing_ms("0 9 * * 1", "America/New_York", Some(last_run), created).unwrap();
        let next_utc = Utc.timestamp_millis_opt(next).single().unwrap();
        // Anchor is Monday 14:00 UTC = 09:00 EST. Cron "0 9 * * 1" fires
        // at 09:00 in tz = 14:00 UTC. .after() is strict (>), so next
        // firing is the FOLLOWING Monday, 2026-01-12 14:00 UTC.
        assert_eq!(next_utc.format("%Y-%m-%d %H:%M").to_string(), "2026-01-12 14:00");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #994 — a loop-drafted message is audited like an interactive one;
    /// a receiptless result (status text, a code fence) is posted as-is.
    #[test]
    fn loop_results_carry_the_register_audit() {
        let answer = "register: standard (she capitalizes), mirroring\n```\nhey casey, thanks for checking in on the proposal.\n```";
        let body = loop_result_body("🔁 loop `x`", answer);
        assert!(body.starts_with("🔁 loop `x`\n\nregister:") && body.contains("\u{26a0}\u{fe0f} register mismatch"), "{body}");
        let plain = "all quiet.\n```\n$ df -h /mnt/build\n```";
        assert_eq!(loop_result_body("h", plain), format!("h\n\n{plain}"));
        // #1107: an owner-dictated template under a `(you asked)` receipt.
        let asked = "register: standard (you asked)\n```\nGroup X is back.\n\n\
                     Fri, Oct 3 - Coworking Day.\nhosted by Group X\n```";
        assert_eq!(loop_result_body("h", asked), format!("h\n\n{asked}"));
    }

    #[tokio::test]
    async fn occurrence_identity_survives_restart_and_advances_after_recorded_run() {
        struct Runner {
            ids: std::sync::Mutex<Vec<String>>,
            models: std::sync::Mutex<Vec<Option<String>>>,
            complete: std::sync::atomic::AtomicBool,
            started: tokio::sync::Notify,
        }
        #[async_trait]
        impl LoopRunner for Runner {
            async fn run_prompt(&self, request_id: &str, _owner: &str, _prompt: &str, model_profile: Option<&str>) -> anyhow::Result<String> {
                self.ids.lock().unwrap().push(request_id.into());
                self.models.lock().unwrap().push(model_profile.map(str::to_string));
                self.started.notify_one();
                if !self.complete.load(std::sync::atomic::Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                Ok("synthetic result".into())
            }
        }
        struct Poster;
        #[async_trait]
        impl LoopPoster for Poster {
            async fn post_to(&self, _channel: &str, _body: &str) -> anyhow::Result<()> { Ok(()) }
        }
        let (store, file) = tmp_store();
        store.create_user_loop_with_model("synthetic-owner", "discord", "synthetic-channel", 60,
            "synthetic task", None, None, None, Some("glm"), false).unwrap();
        let runner = Arc::new(Runner { ids: std::sync::Mutex::new(Vec::new()),
            models: std::sync::Mutex::new(Vec::new()),
            complete: std::sync::atomic::AtomicBool::new(false), started: tokio::sync::Notify::new() });
        {
            let row = store.list_active_user_loops().unwrap().remove(0);
            let scheduler = LoopScheduler::new(Arc::new(store), runner.clone(), Arc::new(Poster));
            let running = scheduler.run_one(&row, 0);
            tokio::pin!(running);
            tokio::select! {
                _ = &mut running => panic!("fixture must stop during execution"),
                _ = runner.started.notified() => {}
            }
            // Drop the in-flight task and store, as during process shutdown.
        }
        let reopened = Arc::new(Store::open(file.path()).unwrap());
        let row = reopened.list_active_user_loops().unwrap().remove(0);
        assert!(row.last_run_ms.is_none());
        runner.complete.store(true, std::sync::atomic::Ordering::SeqCst);
        let scheduler = LoopScheduler::new(reopened.clone(), runner.clone(), Arc::new(Poster));
        scheduler.run_one(&row, 0).await;
        let next = reopened.list_active_user_loops().unwrap().remove(0);
        assert!(next.last_run_ms.is_some());
        scheduler.run_one(&next, 0).await;
        let ids = runner.ids.lock().unwrap();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], ids[1], "restarted occurrence must reuse its request identity");
        assert_ne!(ids[1], ids[2], "next occurrence must not reuse prior receipts");
        assert_eq!(*runner.models.lock().unwrap(), vec![Some("glm".into()); 3]);
    }

    struct CoverageRunner {
        replies: std::sync::Mutex<std::collections::VecDeque<String>>,
        prompts: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait]
    impl LoopRunner for CoverageRunner {
        async fn run_prompt(&self, _id: &str, _owner: &str, prompt: &str, _model: Option<&str>) -> anyhow::Result<String> {
            self.prompts.lock().unwrap().push(prompt.into());
            let next = self.replies.lock().unwrap().pop_front().expect("unexpected model replay");
            if next == "ERROR" { anyhow::bail!("synthetic provider failure"); }
            Ok(next)
        }
    }
    struct CoveragePoster {
        posts: std::sync::Mutex<Vec<String>>,
        fail_once: std::sync::atomic::AtomicBool,
    }
    #[async_trait]
    impl LoopPoster for CoveragePoster {
        async fn post_to(&self, _channel: &str, body: &str) -> anyhow::Result<()> {
            if self.fail_once.swap(false, std::sync::atomic::Ordering::SeqCst) { anyhow::bail!("synthetic lost delivery"); }
            self.posts.lock().unwrap().push(body.into()); Ok(())
        }
    }
    fn coverage_report(status: &str, finding: &str, evidence: &str) -> String {
        serde_json::json!({"status":status,"answer":finding,"findings":[{"finding":finding,"evidence":[evidence]}]}).to_string()
    }

    #[tokio::test]
    async fn scheduled_runner_receives_original_prompt_while_history_is_masked() {
        let (store,_file)=tmp_store();
        let prompt="Inspect literal fixture {\"password\":\"synthetic-secret-shaped-value\"}";
        store.create_user_loop_with_model("owner","discord","channel",60,prompt,None,None,None,None,false).unwrap();
        let store=Arc::new(store);
        let runner=Arc::new(CoverageRunner { replies:std::sync::Mutex::new(std::collections::VecDeque::from(["done".into()])),prompts:std::sync::Mutex::new(vec![]) });
        let poster=Arc::new(CoveragePoster {posts:std::sync::Mutex::new(vec![]),fail_once:std::sync::atomic::AtomicBool::new(false)});
        let row=store.list_active_user_loops().unwrap().remove(0);
        LoopScheduler::new(store.clone(),runner.clone(),poster).run_one(&row,0).await;
        assert!(runner.prompts.lock().unwrap()[0].starts_with(prompt));
        assert!(!store.loop_occurrences_since(0,10).unwrap()[0].prompt.contains("synthetic-secret-shaped-value"));
    }

    #[tokio::test]
    async fn scheduled_coverage_suppresses_exact_duplicates_but_not_new_evidence() {
        let (store, _file) = tmp_store();
        store.create_user_loop_with_model("owner", "discord", "channel", 60, "Report synthetic changes", None, None, None, None, false).unwrap();
        let store = Arc::new(store);
        let first = coverage_report("complete", "Fixture changed", "fixture:v1");
        let runner = Arc::new(CoverageRunner { replies: std::sync::Mutex::new(std::collections::VecDeque::from([
            first.clone(), first, coverage_report("complete", "Fixture changed", "fixture:v2")
        ])), prompts: std::sync::Mutex::new(vec![]) });
        let poster = Arc::new(CoveragePoster { posts: std::sync::Mutex::new(vec![]), fail_once: std::sync::atomic::AtomicBool::new(false) });
        let scheduler = LoopScheduler::new(store.clone(), runner.clone(), poster.clone());
        for _ in 0..3 { scheduler.run_one(&store.list_active_user_loops().unwrap()[0], 0).await; }
        assert_eq!(poster.posts.lock().unwrap().len(), 2);
        let prompts = runner.prompts.lock().unwrap();
        assert!(prompts[1].contains("fixture:v1"));
        assert!(prompts[1].contains("Fixture changed"));
        assert_eq!(store.loop_occurrences_since(0, 10).unwrap().len(), 3, "duplicate still has an audit record");
        let id = &store.list_active_user_loops().unwrap()[0].id;
        assert_eq!(store.loop_coverage(id, 10).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn failed_or_incomplete_loop_work_never_becomes_coverage() {
        let (store, _file) = tmp_store();
        store.create_user_loop_with_model("owner", "discord", "channel", 60, "Report changes", None, None, None, None, false).unwrap();
        let store = Arc::new(store);
        let runner = Arc::new(CoverageRunner { replies: std::sync::Mutex::new(std::collections::VecDeque::from([
            "ERROR".into(), coverage_report("incomplete", "Still investigating", "fixture:v1"),
            coverage_report("complete", "Unsupported claim", "")
        ])), prompts: std::sync::Mutex::new(vec![]) });
        let poster = Arc::new(CoveragePoster { posts: std::sync::Mutex::new(vec![]), fail_once: std::sync::atomic::AtomicBool::new(false) });
        let scheduler = LoopScheduler::new(store.clone(), runner.clone(), poster);
        for _ in 0..3 { scheduler.run_one(&store.list_active_user_loops().unwrap()[0], 0).await; }
        let id = &store.list_active_user_loops().unwrap()[0].id;
        assert!(store.loop_coverage(id, 10).unwrap().is_empty());
        let audit = store.loop_occurrences_since(0, 10).unwrap();
        assert!(audit.iter().any(|r| r.state == "failed" && r.error.as_deref().unwrap().contains("synthetic provider")));
        assert!(runner.prompts.lock().unwrap()[1].contains("synthetic provider failure"));
    }

    #[tokio::test]
    async fn loop_post_retry_reuses_persisted_answer_across_store_reopen() {
        let (store, file) = tmp_store();
        store.create_user_loop_with_model("owner", "discord", "channel", 60, "Report changes", None, None, None, None, false).unwrap();
        let runner = Arc::new(CoverageRunner { replies: std::sync::Mutex::new(std::collections::VecDeque::from([
            coverage_report("complete", "Completed observation", "fixture:v1")
        ])), prompts: std::sync::Mutex::new(vec![]) });
        let poster = Arc::new(CoveragePoster { posts: std::sync::Mutex::new(vec![]), fail_once: std::sync::atomic::AtomicBool::new(true) });
        {
            let row = store.list_active_user_loops().unwrap().remove(0);
            let scheduler = LoopScheduler::new(Arc::new(store), runner.clone(), poster.clone());
            scheduler.run_one(&row, 0).await;
        }
        let store = Arc::new(Store::open(file.path()).unwrap());
        let row = store.list_active_user_loops().unwrap().remove(0);
        assert!(row.last_run_ms.is_none(), "failed delivery retains occurrence identity");
        assert!(store.loop_coverage(&row.id, 10).unwrap().is_empty());
        LoopScheduler::new(store.clone(), runner.clone(), poster.clone()).run_one(&row, 0).await;
        assert!(poster.posts.lock().unwrap().is_empty(),"immediate restart must retain delivery backoff");
        store.with_conn(|conn| {conn.execute("UPDATE loop_occurrence_failures SET observed_at_ms=observed_at_ms-60001",[])?;Ok(())}).unwrap();
        LoopScheduler::new(store.clone(), runner.clone(), poster.clone()).run_one(&row,0).await;
        assert_eq!(runner.prompts.lock().unwrap().len(), 1, "no model repeat after persisted answer");
        assert_eq!(poster.posts.lock().unwrap().len(), 1);
        assert_eq!(store.loop_coverage(&row.id, 10).unwrap().len(), 1);
        let request_id = loop_request_id(&row.id, row.created_at_ms, row.last_run_ms);
        let failures = store.loop_occurrence_failures(&request_id).unwrap();
        assert_eq!(failures.len(), 1, "later success must not erase the failed delivery audit");
        assert_eq!(failures[0].0, "delivery");
        assert!(failures[0].1.contains("synthetic lost delivery"));
    }

    #[tokio::test]
    async fn delivery_retry_preserves_exact_secret_shaped_literal_after_restart() {
        struct RecordingPoster { attempts:std::sync::Mutex<Vec<String>> }
        #[async_trait]
        impl LoopPoster for RecordingPoster {
            async fn post_to(&self,_:&str,body:&str)->anyhow::Result<()> {
                let mut attempts=self.attempts.lock().unwrap();attempts.push(body.into());
                if attempts.len()==1 {anyhow::bail!("synthetic delivery failure");} Ok(())
            }
        }
        let (store,file)=tmp_store();
        store.create_user_loop_with_model("owner","discord","channel",60,"Report fixture",None,None,None,None,false).unwrap();
        let raw=r#"Literal fixture: {"password":"synthetic-delivery-literal"}"#;
        let runner=Arc::new(CoverageRunner { replies:std::sync::Mutex::new(std::collections::VecDeque::from([raw.into()])),prompts:std::sync::Mutex::new(vec![]) });
        let poster=Arc::new(RecordingPoster {attempts:std::sync::Mutex::new(vec![])});
        {let row=store.list_active_user_loops().unwrap().remove(0);LoopScheduler::new(Arc::new(store),runner.clone(),poster.clone()).run_one(&row,0).await;}
        let store=Arc::new(Store::open(file.path()).unwrap());
        store.with_conn(|conn|{conn.execute("UPDATE loop_occurrence_failures SET observed_at_ms=observed_at_ms-60001",[])?;Ok(())}).unwrap();
        let row=store.list_active_user_loops().unwrap().remove(0);
        LoopScheduler::new(store.clone(),runner.clone(),poster.clone()).run_one(&row,0).await;
        let attempts=poster.attempts.lock().unwrap();
        assert_eq!(attempts.len(),2);
        assert_eq!(attempts[0],attempts[1]);
        assert!(attempts[1].contains(raw));
        assert_eq!(runner.prompts.lock().unwrap().len(),1);
        assert!(!store.loop_occurrences_since(0,10).unwrap()[0].answer.as_deref().unwrap().contains("synthetic-delivery-literal"));
    }

    #[tokio::test]
    async fn expiry_preserves_pending_delivery_backoff_across_restart_without_new_model_work() {
        let (store,file)=tmp_store();
        store.create_user_loop("owner","discord","channel",60,"Final scheduled report",Some(now_millis()-1000),None,None).unwrap();
        let runner=Arc::new(CoverageRunner {replies:std::sync::Mutex::new(std::collections::VecDeque::from(["final answer".into()])),prompts:std::sync::Mutex::new(vec![])});
        let poster=Arc::new(CoveragePoster {posts:std::sync::Mutex::new(vec![]),fail_once:std::sync::atomic::AtomicBool::new(true)});
        {
            let store=Arc::new(store);
            let scheduler=LoopScheduler::new(store.clone(),runner.clone(),poster.clone());
            scheduler.tick().await.unwrap();
            assert_eq!(store.list_active_user_loops().unwrap().len(),1,"expiry must retain already-executed pending delivery");
            scheduler.tick().await.unwrap();
            assert!(poster.posts.lock().unwrap().is_empty(),"backoff must suppress delivery and expiry notice");
        }
        let store=Arc::new(Store::open(file.path()).unwrap());
        store.with_conn(|conn|{conn.execute("UPDATE loop_occurrence_failures SET observed_at_ms=observed_at_ms-60001",[])?;Ok(())}).unwrap();
        let scheduler=LoopScheduler::new(store.clone(),runner.clone(),poster.clone());
        scheduler.tick().await.unwrap();
        assert!(store.list_active_user_loops().unwrap().is_empty());
        assert_eq!(runner.prompts.lock().unwrap().len(),1);
        assert!(poster.posts.lock().unwrap().iter().any(|body|body.contains("final answer")));
        // Model a restart after final completion but before the expiry sweep,
        // with enough elapsed time that the normal interval is due again.
        store.with_conn(|conn|{conn.execute("UPDATE user_loops SET status='active',last_run_ms=100,expires_at_ms=99",[])?;Ok(())}).unwrap();
        scheduler.tick().await.unwrap();
        assert_eq!(runner.prompts.lock().unwrap().len(),1);
        assert!(store.list_active_user_loops().unwrap().is_empty());
    }

    #[test]
    fn coverage_context_is_bounded_while_full_audit_retains_all_bytes() {
        let (store, _file) = tmp_store();
        store.create_user_loop_with_model("owner", "discord", "channel", 60, "Report changes", None, None, None, None, false).unwrap();
        let row = store.list_active_user_loops().unwrap().remove(0);
        let answer = coverage_report("complete", &"evidence αβγ ".repeat(8000), "fixture:v1");
        store.prepare_loop_occurrence(&row.id, "synthetic-occurrence", "prompt").unwrap();
        store.save_loop_answer("synthetic-occurrence", &answer).unwrap();
        let findings = coverage::decode(&answer).findings;
        store.complete_loop_occurrence("synthetic-occurrence", &findings).unwrap();
        let prompt = coverage::prompt(&store, &row, &row.prompt, "").unwrap();
        assert!(prompt.len() < 16 * 1024);
        assert_eq!(store.loop_occurrences_since(0, 1).unwrap()[0].answer.as_deref(), Some(answer.as_str()));
        assert_eq!(store.loop_coverage(&row.id, 1).unwrap()[0].finding.len(), findings[0].finding.len());
    }

    #[test]
    fn interval_parsing() {
        assert_eq!(parse_interval("45s"), Some(45));
        assert_eq!(parse_interval("30m"), Some(1800));
        assert_eq!(parse_interval("2h"), Some(7200));
        assert_eq!(parse_interval("1d"), Some(86400));
        assert_eq!(parse_interval("15"), Some(900));
        assert_eq!(parse_interval("0m"), None);
        assert_eq!(parse_interval("-5m"), None);
        assert_eq!(parse_interval("abc"), None);
        assert_eq!(parse_interval(""), None);
    }

    #[test]
    fn interval_formatting_roundtrips() {
        assert_eq!(fmt_interval(86400), "1d");
        assert_eq!(fmt_interval(7200), "2h");
        assert_eq!(fmt_interval(1800), "30m");
        assert_eq!(fmt_interval(45), "45s");
    }

    #[tokio::test]
    async fn command_help_and_unwired() {
        // Store missing → unavailable message; parser doesn't matter for this path.
        let reply = handle_loop_command(None, None, "u", "c", "/loop list").await;
        assert!(reply.contains("unavailable"), "got: {reply}");
    }

    /// Test parser that delegates to the legacy regex parser — keeps the
    /// async surface of [`handle_loop_command`] testable without spawning
    /// `claude`.
    struct RegexParser;

    #[async_trait]
    impl LoopCommandParser for RegexParser {
        async fn parse(&self, raw: &str, _model_profile: Option<&str>) -> Result<ParsedLoop, String> {
            parse_create_args(raw)
        }
    }

    fn tmp_store() -> (Store, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().expect("tempfile");
        let store = Store::open(file.path()).expect("open store");
        (store, file)
    }

    #[tokio::test]
    async fn create_path_accepts_bare_loop_prefix() {
        let (store, _file) = tmp_store();
        let parser = RegexParser;
        let reply = handle_loop_command(
            Some(&store),
            Some(&parser as &dyn LoopCommandParser),
            "user-1",
            "chan-1",
            "loop ping every 5m for 15m",
        )
        .await;
        assert!(reply.contains("loop `"), "expected loop-created reply: {reply}");
        assert!(reply.contains("every 5m"), "should report cadence: {reply}");
        assert!(store.list_user_loops("user-1").unwrap()[0].model_profile.is_none());
    }

    #[tokio::test]
    async fn create_path_accepts_slash_loop_prefix() {
        let (store, _file) = tmp_store();
        let parser = RegexParser;
        let reply = handle_loop_command(
            Some(&store),
            Some(&parser as &dyn LoopCommandParser),
            "user-1",
            "chan-1",
            "/loop ping every 10m",
        )
        .await;
        assert!(reply.contains("loop `"), "expected loop-created reply: {reply}");
    }

    #[tokio::test]
    async fn discord_loop_captures_selected_model_for_future_runs() {
        let (store, _file) = tmp_store();
        struct Parser(std::sync::Mutex<Vec<Option<String>>>);
        #[async_trait]
        impl LoopCommandParser for Parser {
            async fn parse(&self, raw: &str, model_profile: Option<&str>) -> Result<ParsedLoop, String> {
                self.0.lock().unwrap().push(model_profile.map(str::to_string));
                parse_create_args(raw)
            }
        }
        let parser = Parser(std::sync::Mutex::new(Vec::new()));
        let reply = handle_loop_command_with_model(
            Some(&store), Some(&parser), "user-1", "chan-1",
            "/loop ping every 10m", Some("qwen"),
        ).await;
        assert!(reply.contains("created"), "{reply}");
        assert_eq!(store.list_user_loops("user-1").unwrap()[0].model_profile.as_deref(), Some("qwen"));
        assert_eq!(*parser.0.lock().unwrap(), vec![Some("qwen".into())]);
        let claude = handle_loop_command_with_model(
            Some(&store), Some(&parser), "user-1", "chan-1",
            "/loop ping every 10m", Some("claude"),
        ).await;
        assert!(claude.contains("created"), "{claude}");
        assert!(store.list_user_loops("user-1").unwrap().iter()
            .any(|row| row.model_profile.as_deref() == Some("claude")));
        assert!(handle_loop_command_with_model(
            Some(&store), Some(&parser), "user-1", "chan-1",
            "/loop ping every 10m", Some("gemini"),
        ).await.contains("unsupported"));
        assert_eq!(store.list_user_loops("user-1").unwrap().len(), 2);
    }

    #[tokio::test]
    async fn create_path_surfaces_parser_error_verbatim() {
        struct AlwaysErr;
        #[async_trait]
        impl LoopCommandParser for AlwaysErr {
            async fn parse(&self, _raw: &str, _model_profile: Option<&str>) -> Result<ParsedLoop, String> {
                Err("nope, couldn't tell what you meant".to_string())
            }
        }
        let (store, _file) = tmp_store();
        let parser = AlwaysErr;
        let reply = handle_loop_command(
            Some(&store),
            Some(&parser as &dyn LoopCommandParser),
            "user-1",
            "chan-1",
            "loop frobnicate",
        )
        .await;
        assert_eq!(reply, "nope, couldn't tell what you meant");
    }

    #[tokio::test]
    async fn create_path_missing_parser_reports_unavailable() {
        let (store, _file) = tmp_store();
        let reply = handle_loop_command(
            Some(&store),
            None,
            "user-1",
            "chan-1",
            "loop frobnicate every 5m",
        )
        .await;
        assert!(reply.contains("parser unavailable"), "got: {reply}");
    }

    #[tokio::test]
    async fn validate_parsed_rejects_zero_interval() {
        let p = ParsedLoop {
            interval_secs: 0,
            prompt: "x".into(),
            duration_secs: None,
            cron_expr: None,
            tz: None,
            nag_until_ack: false,
        };
        let err = validate_parsed(&p, 0).unwrap_err();
        assert!(err.contains("positive"), "got: {err}");
    }

    // --- match_loop_prefix --------------------------------------------------

    #[test]
    fn match_loop_prefix_accepts_both_forms() {
        assert_eq!(match_loop_prefix("/loop list"), Some(" list"));
        assert_eq!(match_loop_prefix("loop list"), Some(" list"));
        assert_eq!(match_loop_prefix("  /loop  hello"), Some("  hello"));
        assert_eq!(match_loop_prefix("/loop"), Some(""));
        assert_eq!(match_loop_prefix("loop"), Some(""));
    }

    #[test]
    fn match_loop_prefix_rejects_word_continuations() {
        // `loops are nice` and `looper` are NOT loop commands.
        assert_eq!(match_loop_prefix("loops are great"), None);
        assert_eq!(match_loop_prefix("looper"), None);
        assert_eq!(match_loop_prefix("/loops"), None);
        assert_eq!(match_loop_prefix("hello loop"), None);
        assert_eq!(match_loop_prefix(""), None);
    }

    #[test]
    fn truncate_respects_char_boundary() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello", 3), "hel…");
    }

    // --- parse_create_args (natural-language /loop input) ---

    #[test]
    fn parse_create_args_leading_token() {
        let p = parse_create_args("5m do thing").unwrap();
        assert_eq!(p.interval_secs, 300);
        assert_eq!(p.prompt, "do thing");
        assert_eq!(p.duration_secs, None);
    }

    #[test]
    fn parse_create_args_leading_token_requires_prompt() {
        assert!(parse_create_args("5m").is_err());
        assert!(parse_create_args("5m    ").is_err());
    }

    #[test]
    fn parse_create_args_trailing_every_short_unit() {
        let p = parse_create_args("say hi every 5m").unwrap();
        assert_eq!(p.interval_secs, 300);
        assert_eq!(p.prompt, "say hi");
        assert_eq!(p.duration_secs, None);
    }

    #[test]
    fn parse_create_args_trailing_every_word_unit() {
        for input in [
            "say hi every 5 mins",
            "say hi every 5 minutes",
            "say hi EVERY 5 MINUTES",
            "say hi every 5 min",
            "say hi every 5 minute",
        ] {
            let p = parse_create_args(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(p.interval_secs, 300, "{input}");
            assert_eq!(p.prompt, "say hi", "{input}");
            assert_eq!(p.duration_secs, None, "{input}");
        }
    }

    #[test]
    fn parse_create_args_every_hours_and_days() {
        let p = parse_create_args("digest my inbox every 2 hours").unwrap();
        assert_eq!(p.interval_secs, 7200);
        assert_eq!(p.prompt, "digest my inbox");

        let p = parse_create_args("weekly recap every 1 day").unwrap();
        assert_eq!(p.interval_secs, 86400);
        assert_eq!(p.prompt, "weekly recap");
    }

    #[test]
    fn parse_create_args_users_actual_failing_input() {
        // Verbatim from the Discord error report.
        let p =
            parse_create_args("and say hello world every 5 mins for the next 15 mins").unwrap();
        assert_eq!(p.interval_secs, 300);
        assert_eq!(p.duration_secs, Some(900));
        assert_eq!(p.prompt, "and say hello world");
    }

    #[test]
    fn parse_create_args_for_without_the_next() {
        let p = parse_create_args("ping every 10m for 1h").unwrap();
        assert_eq!(p.interval_secs, 600);
        assert_eq!(p.duration_secs, Some(3600));
        assert_eq!(p.prompt, "ping");
    }

    #[test]
    fn parse_create_args_check_every_pr_rejected() {
        // "every" not followed by a time → no match, should fall through.
        assert!(parse_create_args("check every PR").is_err());
    }

    #[test]
    fn parse_create_args_missing_prompt_before_every() {
        let err = parse_create_args("every 5m").unwrap_err();
        assert!(err.contains("missing prompt"), "got: {err}");
    }

    #[test]
    fn parse_create_args_trailing_garbage_after_for_rejected() {
        // "for 15 mins …with trailing junk" doesn't end cleanly → no match.
        assert!(
            parse_create_args("ping every 5m for 15 mins extra stuff at the end")
                .is_err()
        );
    }

    #[test]
    fn parse_create_args_rightmost_every_wins() {
        // The trailing "every 1h" is the cadence; the earlier "every email"
        // is just prompt text.
        let p = parse_create_args("triage every email every 1h").unwrap();
        assert_eq!(p.interval_secs, 3600);
        assert_eq!(p.prompt, "triage every email");
    }

    #[test]
    fn parse_create_args_below_min_interval_still_parses() {
        // Floor check happens in handle_loop_command, not the parser.
        let p = parse_create_args("ping every 30s").unwrap();
        assert_eq!(p.interval_secs, 30);
    }

    // --- validate_create_args (parser + floor + duration-vs-interval guard) ---

    /// Tests pin the floor at 5m explicitly so they don't depend on the
    /// (env-driven) prod default, which is `0` (no floor).
    const TEST_MIN_INTERVAL: i64 = 5 * 60;

    #[test]
    fn validate_accepts_users_actual_failing_input() {
        // The exact input that surfaced the bug in the original report.
        let p = validate_create_args(
            "and say hello world every 5 mins for the next 15 mins",
            TEST_MIN_INTERVAL,
        )
        .unwrap();
        assert_eq!(p.interval_secs, 300);
        assert_eq!(p.duration_secs, Some(900));
        assert_eq!(p.prompt, "and say hello world");
    }

    #[test]
    fn validate_rejects_duration_shorter_than_interval() {
        let err = validate_create_args("ping every 10m for 1m", TEST_MIN_INTERVAL).unwrap_err();
        assert!(err.contains("shorter than interval"), "err: {err}");
    }

    #[test]
    fn validate_rejects_below_min_interval() {
        let err = validate_create_args("ping every 30s", TEST_MIN_INTERVAL).unwrap_err();
        assert!(err.contains("too short"), "err: {err}");
    }

    #[test]
    fn validate_floor_disabled_when_zero() {
        // Floor of 0 = no floor (the prod default). Sub-minute intervals
        // parse + validate cleanly.
        let p = validate_create_args("ping every 30s", 0).unwrap();
        assert_eq!(p.interval_secs, 30);
    }

    #[test]
    fn validate_accepts_duration_equal_to_interval() {
        // Edge case: dur == interval fires exactly once before expiry sweep.
        let p = validate_create_args("ping every 5m for 5m", TEST_MIN_INTERVAL).unwrap();
        assert_eq!(p.interval_secs, 300);
        assert_eq!(p.duration_secs, Some(300));
    }

    // --- #108 regression: loop must persist long enough to fire all iterations ---

    /// Verify the create path budgets `expires_at_ms` to include an interval
    /// of grace so all `duration / interval` iterations actually fire before
    /// the expiry sweep claims the loop. Without the grace, scheduler tick
    /// jitter + runner latency routinely chopped the last iteration — the
    /// behavior #108 reported.
    #[tokio::test]
    async fn create_path_budgets_expiry_with_interval_grace() {
        let (store, _file) = tmp_store();
        let parser = RegexParser;
        let before = now_millis();
        let reply = handle_loop_command(
            Some(&store),
            Some(&parser as &dyn LoopCommandParser),
            "user-108",
            "chan-108",
            // 60s interval, 300s duration → expects 5 iterations.
            "ping every 1m for 5m",
        )
        .await;
        let after = now_millis();
        assert!(reply.contains("loop `"), "expected loop-created reply: {reply}");

        let loops = store.list_user_loops("user-108").expect("list loops");
        assert_eq!(loops.len(), 1);
        let l = &loops[0];
        assert_eq!(l.interval_secs, 60);
        let expires = l.expires_at_ms.expect("duration was set; expects deadline");
        // Deadline = creation + (duration + interval) seconds. Interval grace
        // is what guarantees the boundary iteration fires.
        let min_deadline = before + (300 + 60) * 1000;
        let max_deadline = after + (300 + 60) * 1000;
        assert!(
            expires >= min_deadline && expires <= max_deadline,
            "expires_at_ms={expires} not in [{min_deadline}, {max_deadline}] \
             (expected creation + (duration + interval grace))",
        );
    }

    /// Regression: before the #108 fix, `tick()` swept expired loops BEFORE
    /// running due iterations. That meant a loop whose boundary iteration
    /// was due at the same tick as its expiry got stopped without firing
    /// that iteration. The fix runs due loops first, then sweeps.
    ///
    /// We assert this by setting up a loop that is BOTH due AND has an
    /// expiry in the past, then calling each phase of the scheduler in the
    /// new order: the run-due phase must observe the loop as active.
    #[tokio::test]
    async fn tick_runs_due_loops_before_sweeping_expired() {
        let (store, _file) = tmp_store();
        let store = Arc::new(store);
        // Create a loop with an expiry in the very recent past. The fix's
        // reordering means the next tick will process this loop's pending
        // iteration before sweeping. Before the fix, the sweep ran first
        // and this loop would be stopped untouched.
        let past = now_millis() - 1_000;
        let _id = store
            .create_user_loop(
                "user-108",
                "discord",
                "chan-108",
                60,
                "say hello",
                Some(past),
                None,
                None,
            )
            .unwrap();

        // Phase 1 of the FIXED tick: list active loops and run any due ones.
        let active_before_sweep = store.list_active_user_loops().unwrap();
        assert_eq!(
            active_before_sweep.len(),
            1,
            "fixed tick must see the loop as still active when it lists due loops; \
             pre-fix code swept it first and lost the boundary iteration (#108)",
        );

        // Phase 2: now the expiry sweep runs and stops it.
        let expired = store.stop_expired_user_loops(now_millis()).unwrap();
        assert_eq!(expired.len(), 1, "expiry sweep stops the loop after due processing");
    }

    /// #1135 — a nag loop re-fires daily (via `post_reminder`, with buttons)
    /// while its cycle is open, then goes silent once Acknowledged/Dismissed
    /// until the next scheduled cadence.
    #[tokio::test]
    async fn nag_loop_refires_until_acknowledged_then_goes_silent() {
        struct Runner;
        #[async_trait]
        impl LoopRunner for Runner {
            async fn run_prompt(&self, _id: &str, _owner: &str, _prompt: &str, _model: Option<&str>) -> anyhow::Result<String> {
                Ok("take your meds".into())
            }
        }
        #[derive(Default)]
        struct CountingPoster {
            reminders: std::sync::atomic::AtomicUsize,
            plain: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl LoopPoster for CountingPoster {
            async fn post_to(&self, _c: &str, _b: &str) -> anyhow::Result<()> {
                self.plain.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            async fn post_reminder(&self, _c: &str, _b: &str, _loop_id: &str, _cycle_ms: i64) -> anyhow::Result<()> {
                self.reminders.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let (store, _file) = tmp_store();
        let store = Arc::new(store);
        let id = store
            .create_user_loop_with_model(
                "user-1135", "discord", "chan", 3600, "take meds", None, None, None, None, true,
            )
            .unwrap();
        let poster = Arc::new(CountingPoster::default());
        let mut scheduler =
            LoopScheduler::new(store.clone(), Arc::new(Runner), poster.clone());
        // Short nag cadence so the test can drive re-fires by backdating.
        scheduler.nag_interval_secs = 100;

        // First tick: the never-run loop is due, fires as a reminder (buttons)
        // and opens the nag cycle.
        scheduler.tick().await.unwrap();
        assert_eq!(poster.reminders.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(poster.plain.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(store.list_user_loops("user-1135").unwrap()[0].nag_cycle_ms.is_some());

        // Immediate re-tick: the nag isn't due again yet — no extra post.
        scheduler.tick().await.unwrap();
        assert_eq!(poster.reminders.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Backdate last_run past the nag cadence → the nag re-fires.
        let backdated = now_millis() - 200_000;
        store
            .with_conn(|c| {
                c.execute(
                    "UPDATE user_loops SET last_run_ms = ?2 WHERE id = ?1",
                    (id.as_str(), backdated),
                )?;
                Ok(())
            })
            .unwrap();
        scheduler.tick().await.unwrap();
        assert_eq!(poster.reminders.load(std::sync::atomic::Ordering::SeqCst), 2);
        // Still one open cycle — the re-fire didn't reopen it.
        assert!(store.list_user_loops("user-1135").unwrap()[0].nag_cycle_ms.is_some());

        // Acknowledge closes the open cycle; the loop returns to its base
        // cadence (last_run is recent, interval is 1h) so it goes silent.
        let open_cycle = store.list_user_loops("user-1135").unwrap()[0].nag_cycle_ms.unwrap();
        assert_eq!(store.acknowledge_nag_cycle(&id, open_cycle).unwrap(), 1);
        assert!(store.list_user_loops("user-1135").unwrap()[0].nag_cycle_ms.is_none());
        scheduler.tick().await.unwrap();
        assert_eq!(
            poster.reminders.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "acknowledged loop must not nag again until its next scheduled cycle",
        );
    }
}
