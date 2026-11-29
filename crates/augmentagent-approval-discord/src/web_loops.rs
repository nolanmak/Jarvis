//! #2817 — loops and reminders in Jarvis Dashboard threads.
//!
//! A web loop's `channel_ref` is `web:<thread_id>`. Loop commands and
//! "remind me …" typed in a thread are answered here before the model, with
//! the same parser and checks as Discord. [`WebAwareLoopPoster`] posts a web
//! loop's results into its thread through the store (a finished turn, so the
//! page refreshes) and hands every other loop to the surface poster it wraps.
//! A nag reminder's post carries Acknowledge / Dismiss controls, which
//! [`resolve_web_reminder`] closes through the same store op as Discord.
use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_store::web_chat::WebLoopResolution;
use augmentagent_store::Store;

use super::{
    fmt_interval, handle_loop_command_on, match_loop_prefix, max_active_per_user,
    min_interval_secs, now_millis, parse_time_at, truncate, LoopCommandParser, LoopPoster,
};
use crate::custom_id::Verb;
use crate::interaction::DecisionContext;

/// `user_loops.channel` for loops created in a Jarvis Dashboard thread.
pub const WEB_LOOP_CHANNEL: &str = "web";
const WEB_LOOP_REF_PREFIX: &str = "web:";
/// Keeps a reminder's model run to restating it: loops run with the full
/// toolbelt, and "remind me" must not schedule another reminder.
const REMINDER_PROMPT: &str = "Reminder (restate it in one line, take no action):";

/// The loop `channel_ref` for web thread `thread_id`.
pub fn web_loop_ref(thread_id: &str) -> String {
    format!("{WEB_LOOP_REF_PREFIX}{thread_id}")
}

/// The thread id of a web loop `channel_ref`; `None` for any other surface.
pub fn parse_web_loop_ref(channel_ref: &str) -> Option<&str> {
    channel_ref
        .strip_prefix(WEB_LOOP_REF_PREFIX)
        .filter(|thread| !thread.is_empty())
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &text[prefix.len()..])
}

fn reminder_text(raw: &str) -> Option<String> {
    let mut what = raw.trim();
    for joiner in ["to ", "about ", "that "] {
        if let Some(rest) = strip_prefix_ci(what, joiner) {
            what = rest.trim_start();
            break;
        }
    }
    let what = what.trim_end_matches(['.', '!']).trim();
    (!what.is_empty()).then(|| what.to_string())
}

/// A one-time reminder: `remind me in <N> <unit> [to|about|that] <what>` or
/// `remind me to <what> in <N> <unit>`. Returns `(delay_secs, what)`.
pub fn parse_one_shot_reminder(text: &str) -> Option<(i64, String)> {
    let rest = strip_prefix_ci(text.trim(), "remind me ")?.trim_start();
    if let Some(after) = strip_prefix_ci(rest, "in ") {
        let (secs, used) = parse_time_at(after)?;
        return Some((secs, reminder_text(&after[used..])?));
    }
    let at = rest.to_ascii_lowercase().rfind(" in ")?;
    let tail = rest[at + 4..].trim_end().trim_end_matches(['.', '!']);
    let (secs, used) = parse_time_at(tail)?;
    if used != tail.len() {
        return None;
    }
    Some((secs, reminder_text(&rest[..at])?))
}

fn is_reminder(text: &str) -> bool {
    strip_prefix_ci(text.trim_start(), "remind me")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// True when [`handle_web_text`] answers `text` (it is a loop command or a
/// "remind me …" request), so callers can skip work for plain chat.
pub fn is_web_loop_text(text: &str) -> bool {
    match_loop_prefix(text).is_some() || is_reminder(text)
}

/// Answer `text` typed in web thread `thread_id` when it is a loop command
/// (`loop …`, `loop list`, `loop stop <id>`) or a "remind me …" request;
/// `None` sends it to the model. `owner` owns the loops it creates.
pub async fn handle_web_text(
    store: Option<&Store>,
    parser: Option<&dyn LoopCommandParser>,
    owner: &str,
    thread_id: &str,
    text: &str,
    model_profile: Option<&str>,
) -> Option<String> {
    let channel_ref = web_loop_ref(thread_id);
    if match_loop_prefix(text).is_some() {
        return Some(
            handle_loop_command_on(store, parser, WEB_LOOP_CHANNEL, owner, &channel_ref, text, model_profile)
                .await,
        );
    }
    if !is_reminder(text) {
        return None;
    }
    if let Some((secs, what)) = parse_one_shot_reminder(text) {
        return Some(one_shot(store, owner, &channel_ref, secs, &what, model_profile));
    }
    // Recurring or nagging reminders ("remind me every day at 9am ET to …
    // until I acknowledge") go through the loop parser, as on Discord.
    Some(
        handle_loop_command_on(store, parser, WEB_LOOP_CHANNEL, owner, &channel_ref, text.trim(), model_profile)
            .await,
    )
}

/// Create a loop that fires once, `secs` from now: its first run is held
/// for one interval and it expires at that same moment, so the scheduler
/// runs it once and then stops it.
fn one_shot(
    store: Option<&Store>,
    owner: &str,
    channel_ref: &str,
    secs: i64,
    what: &str,
    model_profile: Option<&str>,
) -> String {
    let Some(store) = store else {
        return "loop registry unavailable (store not wired)".to_string();
    };
    if secs < min_interval_secs() {
        return format!("reminders need at least {}", fmt_interval(min_interval_secs()));
    }
    match store.count_active_user_loops(owner) {
        Ok(n) if n >= max_active_per_user() => {
            return "you already have the maximum number of active loops. stop one with `loop stop <id>` first."
                .to_string();
        }
        Ok(_) => {}
        Err(e) => return format!("⚠️ failed to check loop count: {e}"),
    }
    let now = now_millis();
    let due = now.saturating_add(secs.saturating_mul(1000));
    let prompt = format!("{REMINDER_PROMPT} {what}");
    let created = store
        .create_user_loop_with_model(
            owner, WEB_LOOP_CHANNEL, channel_ref, secs, &prompt, Some(due), None, None, model_profile, false,
        )
        .and_then(|id| store.delay_first_user_loop_run(&id, now).map(|_| id));
    match created {
        Ok(id) => format!(
            "⏰ I'll remind you in {}: _{}_\n(loop `{id}`; `loop stop {id}` cancels it)",
            fmt_interval(secs),
            truncate(what, 200),
        ),
        Err(e) => format!("⚠️ failed to create reminder: {e}"),
    }
}

/// Posts web loops into their thread and every other loop through `other`.
pub struct WebAwareLoopPoster {
    store: Arc<Store>,
    other: Option<Arc<dyn LoopPoster>>,
}

impl WebAwareLoopPoster {
    pub fn new(store: Arc<Store>, other: Option<Arc<dyn LoopPoster>>) -> Self {
        Self { store, other }
    }

    fn other(&self, channel_ref: &str) -> anyhow::Result<&Arc<dyn LoopPoster>> {
        self.other
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no surface in this daemon posts loop {channel_ref}"))
    }

    fn post_web(&self, thread_id: &str, body: &str, control: Option<(&str, i64)>) -> anyhow::Result<()> {
        self.store.web_post_loop_message(thread_id, body, control)?;
        Ok(())
    }
}

#[async_trait]
impl LoopPoster for WebAwareLoopPoster {
    async fn post_to(&self, channel_ref: &str, body: &str) -> anyhow::Result<()> {
        match parse_web_loop_ref(channel_ref) {
            Some(thread_id) => self.post_web(thread_id, body, None),
            None => self.other(channel_ref)?.post_to(channel_ref, body).await,
        }
    }

    async fn post_reminder(
        &self,
        channel_ref: &str,
        body: &str,
        loop_id: &str,
        cycle_ms: i64,
    ) -> anyhow::Result<()> {
        match parse_web_loop_ref(channel_ref) {
            Some(thread_id) => self.post_web(thread_id, body, Some((loop_id, cycle_ms))),
            None => {
                self.other(channel_ref)?
                    .post_reminder(channel_ref, body, loop_id, cycle_ms)
                    .await
            }
        }
    }
}

/// What a web reminder control did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebReminderOutcome {
    Acknowledged,
    Dismissed,
    /// Already closed, or the cycle was closed elsewhere / the loop stopped.
    AlreadyHandled,
}

/// Acknowledge (`Verb::LoopAck`) or Dismiss (`Verb::LoopDismiss`) the
/// reminder posted as web turn `turn_id`. Like the Discord buttons, it closes
/// only the exact nag cycle the post was made for, recorded as a local
/// decision; a stale control is closed without touching the loop.
pub fn resolve_web_reminder(
    store: &Store,
    turn_id: &str,
    verb: Verb,
) -> anyhow::Result<WebReminderOutcome> {
    let dismissed = match verb {
        Verb::LoopAck => false,
        Verb::LoopDismiss => true,
        other => anyhow::bail!("{} is not a reminder control", other.as_str()),
    };
    let control = store.web_loop_control(turn_id)?;
    if control.resolution.is_some() {
        return Ok(WebReminderOutcome::AlreadyHandled);
    }
    let ctx = DecisionContext {
        surface: WEB_LOOP_CHANNEL.into(),
        actor: "owner".into(),
        conversation: web_loop_ref(&control.thread_id),
        interaction_id: turn_id.into(),
        revision: None,
    };
    let action_id = format!("{}@{}", control.loop_id, control.cycle_ms);
    let rows = crate::interaction::local_decision(
        store,
        &ctx,
        &action_id,
        verb.as_str(),
        "loop_reminder",
        "Reminder cycle control",
        || Ok(store.acknowledge_nag_cycle(&control.loop_id, control.cycle_ms)?),
    )?;
    let (resolution, outcome) = match (rows, dismissed) {
        (0, _) => (WebLoopResolution::Expired, WebReminderOutcome::AlreadyHandled),
        (_, true) => (WebLoopResolution::Dismissed, WebReminderOutcome::Dismissed),
        (_, false) => (WebLoopResolution::Acknowledged, WebReminderOutcome::Acknowledged),
    };
    if !store.web_close_loop_control(turn_id, resolution)? {
        return Ok(WebReminderOutcome::AlreadyHandled);
    }
    Ok(outcome)
}
