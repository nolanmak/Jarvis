//! Discord live status for a turn's TabAgent browser (#3091, TabAgent
//! docs/specs/live-view.md LV9).
//!
//! When `JARVIS_DISCORD_LIVE=1` and an owner's Discord message turn has the
//! TabAgent tools, the daemon reads TabAgent's `GET /v1/live?run=discord:<message_id>`
//! for that turn on the loopback bridge, with the token `tabagent-tool` uses.
//! On the first browser activity it posts one message in the channel or
//! thread the turn came from: "🔴 Live · <step> · <origin and path>", the
//! latest masked frame as a JPEG, and a link to the turn's dashboard page.
//! It edits that message (text and picture) at most once every 4 s, waits out
//! a 429's `retry_after`, and when the turn ends edits it once more to
//! "Done · <n> steps" with the last frame and the replay link.
//!
//! - **Frame rate.** TabAgent's lowest `fps` is 1, so the stream is read at 1
//!   and only the newest frame is kept; one reaches Discord every 4 s or more
//!   (0.25 fps).
//! - **LOT1 (edit or repost).** Discord's Edit Message docs say files in an
//!   edit are appended and the `attachments` array lists every file to keep:
//!   "Any previously-added files that aren't included will be removed." Each
//!   edit sends only the new frame, so the message never holds more than one
//!   picture. The docs say nothing about whether removed files stay stored,
//!   for an edit or for a deleted message, so posting a new message and
//!   deleting the old one would not store less. It would add a notification
//!   per post and move the status down the channel. Jarvis edits in place.
//! - **Captions.** The origin and the path TabAgent already sanitised
//!   (LV5), cleaned again here: no query or fragment, id-like or long
//!   segments become `…`, at most 80 characters. A placeholder page (status
//!   `placeholder`, or a frame without a path) shows its origin only.
//! - **Failure.** Live status is best effort. It never delays or changes the
//!   answer, and it stops quietly when TabAgent refuses (live view off, old
//!   extension) or Discord refuses the first post.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use augmentagent_approval_discord::AuditCtx;
use base64::Engine;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::{sleep, sleep_until, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub const FLAG_ENV: &str = "JARVIS_DISCORD_LIVE";
/// At most one Discord call per message this often.
pub const EDIT_EVERY: Duration = Duration::from_secs(4);
/// TabAgent's lowest frame rate; frames in between are dropped here.
pub const STREAM_FPS: u32 = 1;
/// Final edits tried this many times (429s and failures).
const FINAL_ATTEMPTS: usize = 3;
/// Edits that fail in a row before the status gives up.
const MAX_EDIT_FAILURES: usize = 3;
/// One SSE event; frames are at most 1.5 MB of base64.
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
const RECONNECT_MIN: Duration = Duration::from_secs(2);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
const BUSY_WAIT: Duration = Duration::from_secs(30);
const CAPTION_MAX: usize = 80;
const SEGMENT_MAX: usize = 24;
const ATTACHMENT: &str = "browser.jpg";

/// `JARVIS_DISCORD_LIVE=1`; anything else is off.
pub fn enabled(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    lookup(FLAG_ENV).is_some_and(|value| value.trim() == "1")
}

/// One event of TabAgent's live stream, as this module uses it.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    /// A masked frame: base64 JPEG and where it was taken.
    Frame { data: String, origin: String, path: String },
    Step { tool: String, action: Option<String> },
    Status { state: String },
    /// TabAgent ended the stream (session ended or live view turned off).
    Ended,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PostError {
    /// HTTP 429: wait this long before the next call.
    RateLimited(Duration),
    Failed(String),
}

/// Where the live status goes. The Discord implementation is
/// [`SerenityPoster`]; tests use a stub.
#[async_trait]
pub trait LivePoster: Send + Sync {
    /// Post the status message; returns its id.
    async fn post(&self, content: &str, jpeg: Option<Vec<u8>>) -> Result<u64, PostError>;
    /// Replace the message's text and, with `jpeg`, its only attachment.
    async fn edit(&self, message: u64, content: &str, jpeg: Option<Vec<u8>>) -> Result<(), PostError>;
}

/// The dashboard pages a status links to.
#[derive(Debug, Clone, PartialEq)]
pub struct Links {
    pub live: String,
    pub replay: String,
}

impl Links {
    /// `<dashboard>/web/discord-turns/<message_id>`, from the dashboard's own
    /// base URL config (`AUGMENTAGENT_PUBLIC_URL` / `DASHBOARD_PORT`).
    pub fn for_message(base: &str, message: &str) -> Self {
        let page = format!("{}/web/discord-turns/{message}", base.trim_end_matches('/'));
        Self { live: format!("{page}?live=1"), replay: page }
    }
}

// --- captions ---

fn id_like(segment: &str) -> bool {
    let digits = segment.bytes().filter(u8::is_ascii_digit).count();
    let hexish = segment.len() >= 12 && segment.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    digits >= 6 || hexish
}

/// `example.com/a/…/b`: the host, then the path without query or fragment,
/// long or id-like segments as `…`, at most 80 characters, nothing that could
/// break out of inline code.
pub fn caption(origin: &str, path: &str, placeholder: bool) -> String {
    let host = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("");
    let host = if !host.is_empty()
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        host.to_string()
    } else {
        "a page".to_string()
    };
    if placeholder {
        return host;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > SEGMENT_MAX || id_like(s) {
                "…".to_string()
            } else {
                s.chars().filter(|c| !c.is_control() && *c != '`').collect()
            }
        })
        .collect();
    let mut out = host;
    if !segments.is_empty() {
        out.push('/');
        out.push_str(&segments.join("/"));
    }
    if out.chars().count() > CAPTION_MAX {
        out = out.chars().take(CAPTION_MAX - 1).collect::<String>() + "…";
    }
    out
}

/// What the status says, built from the stream.
#[derive(Default, Debug)]
pub struct Status {
    frame: Option<String>,
    origin: String,
    path: String,
    placeholder: bool,
    step: Option<String>,
    steps: usize,
}

impl Status {
    /// Apply one event; true when the message would change.
    pub fn apply(&mut self, event: LiveEvent) -> bool {
        match event {
            LiveEvent::Frame { data, origin, path } => {
                self.placeholder = path.is_empty();
                self.frame = Some(data);
                self.origin = origin;
                self.path = path;
                true
            }
            LiveEvent::Step { tool, action } => {
                self.steps += 1;
                let tool: String = tool.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).take(40).collect();
                let action: Option<String> = action
                    .map(|a| a.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).take(40).collect())
                    .filter(|a: &String| !a.is_empty() && *a != tool);
                self.step = Some(match action {
                    Some(action) => format!("{tool} {action}"),
                    None => tool,
                });
                true
            }
            LiveEvent::Status { state } => {
                let placeholder = state == "placeholder";
                let changed = placeholder != self.placeholder;
                if placeholder {
                    self.placeholder = true;
                }
                changed
            }
            LiveEvent::Ended => false,
        }
    }

    pub fn steps(&self) -> usize {
        self.steps
    }

    fn where_(&self) -> String {
        caption(&self.origin, &self.path, self.placeholder)
    }

    /// "🔴 Live · act.click click · `example.com/book`" and the live link.
    pub fn live_text(&self, links: &Links) -> String {
        let step = self.step.as_deref().unwrap_or("starting");
        format!("🔴 Live · {step} · `{}`\n<{}>", self.where_(), links.live)
    }

    /// "Done · 3 steps" and the replay link.
    pub fn done_text(&self, links: &Links) -> String {
        let n = self.steps();
        format!(
            "Done · {n} step{} · `{}`\nReplay: <{}>",
            if n == 1 { "" } else { "s" },
            self.where_(),
            links.replay
        )
    }

    /// The newest frame as JPEG bytes.
    pub fn jpeg(&self) -> Option<Vec<u8>> {
        let data = self.frame.as_deref()?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(data).ok()?;
        bytes.starts_with(&[0xff, 0xd8]).then_some(bytes)
    }
}

/// Post on the first activity, edit at most every [`EDIT_EVERY`], and edit to
/// "Done" once `done` fires. Returns the message id, if one was posted.
pub async fn drive(
    mut events: mpsc::Receiver<LiveEvent>,
    done: CancellationToken,
    poster: Arc<dyn LivePoster>,
    links: Links,
) -> Option<u64> {
    let mut status = Status::default();
    let mut message: Option<u64> = None;
    let mut next_call = Instant::now();
    let mut dirty = false;
    let mut open = true;
    let mut failures = 0usize;
    loop {
        tokio::select! {
            biased;
            () = done.cancelled() => break,
            event = events.recv(), if open => match event {
                Some(LiveEvent::Ended) | None => open = false,
                Some(event) => dirty |= status.apply(event),
            },
            () = sleep_until(next_call), if dirty => {
                let text = status.live_text(&links);
                let result = match message {
                    None => poster.post(&text, status.jpeg()).await.map(Some),
                    Some(id) => poster.edit(id, &text, status.jpeg()).await.map(|()| None),
                };
                match result {
                    Ok(posted) => {
                        if let Some(id) = posted {
                            message = Some(id);
                        }
                        failures = 0;
                        dirty = false;
                        next_call = Instant::now() + EDIT_EVERY;
                    }
                    Err(PostError::RateLimited(wait)) => next_call = Instant::now() + wait.max(EDIT_EVERY),
                    Err(PostError::Failed(why)) => {
                        failures += 1;
                        warn!(error = %why, "Discord live status: post or edit failed");
                        // A refused first post (no permission, gone channel)
                        // or repeated failed edits: stop sending.
                        if message.is_none() || failures >= MAX_EDIT_FAILURES {
                            return message;
                        }
                        next_call = Instant::now() + EDIT_EVERY;
                    }
                }
            }
        }
    }
    let id = message?;
    let text = status.done_text(&links);
    for _ in 0..FINAL_ATTEMPTS {
        sleep_until(next_call).await;
        match poster.edit(id, &text, status.jpeg()).await {
            Ok(()) => return Some(id),
            Err(PostError::RateLimited(wait)) => next_call = Instant::now() + wait,
            Err(PostError::Failed(why)) => {
                warn!(error = %why, "Discord live status: final edit failed");
                next_call = Instant::now() + EDIT_EVERY;
            }
        }
    }
    Some(id)
}

// --- TabAgent's stream ---

/// Incremental SSE parser over bytes: complete `(event, data)` pairs.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: Vec<String>,
    size: usize,
}

impl SseParser {
    /// Feed bytes; `None` when one event grew past the size limit.
    pub fn feed(&mut self, chunk: &[u8]) -> Option<Vec<(String, String)>> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=nl).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            if line.is_empty() {
                if !self.data.is_empty() {
                    let event = if self.event.is_empty() { "message".to_string() } else { std::mem::take(&mut self.event) };
                    out.push((event, self.data.join("\n")));
                }
                self.event.clear();
                self.data.clear();
                self.size = 0;
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => self.event = value.to_string(),
                "data" => {
                    self.size += value.len();
                    self.data.push(value.to_string());
                }
                _ => {}
            }
        }
        (self.size + self.buf.len() <= MAX_EVENT_BYTES).then_some(out)
    }
}

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// An SSE event as a [`LiveEvent`]; `None` for anything else. An `end` with
/// reason `timeout` (no session for the run yet) is `None` too: the reader
/// opens the stream again.
pub fn parse_event(event: &str, data: &str) -> Option<LiveEvent> {
    let value: Value = serde_json::from_str(data).ok()?;
    match event {
        "frame" if text(&value, "format") == "jpeg" => Some(LiveEvent::Frame {
            data: text(&value, "data"),
            origin: text(&value, "origin"),
            path: text(&value, "path"),
        }),
        "step" => Some(LiveEvent::Step {
            tool: text(&value, "tool"),
            action: value.get("action").and_then(Value::as_str).map(str::to_string),
        }),
        "status" => Some(LiveEvent::Status { state: text(&value, "state") }),
        "end" if text(&value, "reason") != "timeout" => Some(LiveEvent::Ended),
        _ => None,
    }
}

enum StreamEnd {
    /// The stream finished or dropped; open it again.
    Again,
    /// TabAgent refused or ended the run for good.
    Stop,
}

/// Read TabAgent's live stream for `run` into `tx` until it ends for good or
/// `done` fires, reopening it after drops with backoff.
pub async fn read_stream(
    base: reqwest::Url,
    token: String,
    run: String,
    tx: mpsc::Sender<LiveEvent>,
    done: CancellationToken,
) {
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .build()
    {
        Ok(client) => client,
        Err(_) => return,
    };
    let url = format!(
        "{}/v1/live?run={run}&fps={STREAM_FPS}&format=jpeg",
        base.as_str().trim_end_matches('/')
    );
    let mut backoff = RECONNECT_MIN;
    loop {
        let attempt = async {
            let response = match client
                .get(&url)
                .bearer_auth(&token)
                .header("x-tabagent-client", "jarvis-discord-live")
                .header("accept", "text/event-stream")
                .send()
                .await
            {
                Ok(response) => response,
                Err(_) => return (StreamEnd::Again, false),
            };
            let status = response.status().as_u16();
            if status == 429 {
                sleep(BUSY_WAIT).await;
                return (StreamEnd::Again, false);
            }
            if status != 200 {
                info!(status, "Discord live status: TabAgent refused the live stream");
                return (StreamEnd::Stop, false);
            }
            let mut response = response;
            let mut parser = SseParser::default();
            let mut got_any = false;
            loop {
                let chunk = match response.chunk().await {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) | Err(_) => return (StreamEnd::Again, got_any),
                };
                let Some(batch) = parser.feed(&chunk) else {
                    return (StreamEnd::Again, got_any);
                };
                for (event, data) in batch {
                    got_any = true;
                    if event == "end" && parse_event(&event, &data).is_none() {
                        // TabAgent's 10 minute wait for the run ran out.
                        return (StreamEnd::Again, true);
                    }
                    if let Some(event) = parse_event(&event, &data) {
                        let ended = event == LiveEvent::Ended;
                        if tx.send(event).await.is_err() {
                            return (StreamEnd::Stop, true);
                        }
                        if ended {
                            return (StreamEnd::Stop, true);
                        }
                    }
                }
            }
        };
        let (end, progressed) = tokio::select! {
            () = done.cancelled() => return,
            result = attempt => result,
        };
        match end {
            StreamEnd::Stop => return,
            StreamEnd::Again => {
                if progressed {
                    backoff = RECONNECT_MIN;
                }
                tokio::select! {
                    () = done.cancelled() => return,
                    () = sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    }
}

// --- Discord ---

/// Posts and edits the status in one channel or thread with serenity. Embeds
/// and mentions are suppressed. Serenity's own rate limiter already waits out
/// most 429s; one that still surfaces becomes [`PostError::RateLimited`].
pub struct SerenityPoster {
    pub http: Arc<serenity::http::Http>,
    pub channel: serenity::model::id::ChannelId,
}

fn post_error(error: serenity::Error) -> PostError {
    if let serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) = &error {
        if response.status_code.as_u16() == 429 {
            return PostError::RateLimited(EDIT_EVERY);
        }
    }
    PostError::Failed(error.to_string())
}

#[async_trait]
impl LivePoster for SerenityPoster {
    async fn post(&self, content: &str, jpeg: Option<Vec<u8>>) -> Result<u64, PostError> {
        use serenity::builder::{CreateAllowedMentions, CreateAttachment, CreateMessage};
        let mut builder = CreateMessage::new()
            .content(content)
            .flags(serenity::model::channel::MessageFlags::SUPPRESS_EMBEDS)
            .allowed_mentions(CreateAllowedMentions::new());
        if let Some(jpeg) = jpeg {
            builder = builder.add_file(CreateAttachment::bytes(jpeg, ATTACHMENT));
        }
        self.channel
            .send_message(&self.http, builder)
            .await
            .map(|message| message.id.get())
            .map_err(post_error)
    }

    async fn edit(&self, message: u64, content: &str, jpeg: Option<Vec<u8>>) -> Result<(), PostError> {
        use serenity::builder::{CreateAttachment, EditAttachments, EditMessage};
        let mut builder = EditMessage::new().content(content);
        if let Some(jpeg) = jpeg {
            // Only the new frame is listed, so Discord drops the previous one (LOT1).
            builder = builder.attachments(EditAttachments::new().add(CreateAttachment::bytes(jpeg, ATTACHMENT)));
        }
        self.channel
            .edit_message(&self.http, serenity::model::id::MessageId::new(message), builder)
            .await
            .map(|_| ())
            .map_err(post_error)
    }
}

/// Ends the live status when the turn is over (dropped at the end of the
/// turn, however it ends).
pub struct LiveGuard {
    done: CancellationToken,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.done.cancel();
    }
}

/// Start the live status for a Discord message turn that has the TabAgent
/// tools, when the flag is on. `None` (and nothing sent) otherwise.
pub fn start(ctx: &AuditCtx, tabagent_attached: bool) -> Option<LiveGuard> {
    let lookup = |name: &str| std::env::var(name).ok();
    let base = augmentagent_channel_core::dm_alert::dashboard_base_url();
    let poster = SerenityPoster { http: ctx.http.clone()?, channel: ctx.channel_id? };
    start_with(ctx, tabagent_attached, &lookup, &base, Arc::new(poster))
}

pub(crate) fn start_with(
    ctx: &AuditCtx,
    tabagent_attached: bool,
    lookup: &dyn Fn(&str) -> Option<String>,
    dashboard: &str,
    poster: Arc<dyn LivePoster>,
) -> Option<LiveGuard> {
    if !enabled(lookup) || !tabagent_attached || !ctx.owner_authorized || ctx.channel_id.is_none() {
        return None;
    }
    let run = crate::tabagent_tool::run_id(ctx)?;
    let message = run.strip_prefix("discord:")?.to_string();
    let url = lookup(crate::tabagent_tool::URL_ENV).filter(|value| !value.trim().is_empty());
    let base = crate::tabagent_tool::validate_bridge_url(url.as_deref().unwrap_or(crate::tabagent_tool::DEFAULT_URL)).ok()?;
    let token = crate::tabagent_tool::read_token(&crate::tabagent_tool::token_path(lookup)?).ok()?;
    let done = CancellationToken::new();
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(read_stream(base, token, run, tx, done.clone()));
    tokio::spawn(drive(rx, done.clone(), poster, Links::for_message(dashboard, &message)));
    Some(LiveGuard { done })
}

#[cfg(test)]
#[path = "discord_live_tests.rs"]
mod tests;
