//! Full conversation behind an approval card (#3106).
//!
//! The owner opens the conversation a draft answers before approving it.
//! Stored history (`emails`, plus replies Jarvis already sent) is always
//! available; a channel that can read its own history live registers a
//! [`ConversationSource`] so the view also shows messages that were never
//! ingested, the owner's own replies above all. A live failure never hides
//! the stored messages: the view comes back `partial` with a reason.
//!
//! Scope is exact: the action's own platform, account and thread. A source
//! is handed that scope and nothing else, and must never widen it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use augmentagent_store::conversation_context::{ActionConversation, ViewMessage};
use augmentagent_store::Store;
use serde::Serialize;
use sha2::{Digest, Sha256};

pub use augmentagent_store::conversation_context::ViewMessage as ConversationViewMessage;

/// Page size when the caller names none, and the most one page returns.
pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 200;
/// One live fetch's budget; past it the stored window answers alone.
pub const LIVE_TIMEOUT: Duration = Duration::from_secs(8);
/// Reopening a card within this window reuses the live fetch, so opening
/// the drawer twice never costs a rate-limited API a second call.
pub const CACHE_TTL: Duration = Duration::from_secs(60);
/// Two copies of one message (live and stored) can carry timestamps a little
/// apart (send time vs. ingest time); same body within this gap is one message.
const DEDUPE_WINDOW_MS: i64 = 120_000;

/// What a live source is asked for: one exact conversation, the page of
/// messages strictly older than `before_ms` (newest `limit` of them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRequest {
    pub platform: String,
    pub account_id: Option<String>,
    pub thread_id: String,
    pub trigger_message_id: String,
    pub before_ms: i64,
    pub limit: usize,
}

/// Why a live fetch gave nothing. Every variant leaves the stored window
/// in place; none is retried by the view.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    #[error("sign-in expired")]
    AuthExpired,
    #[error("rate limited")]
    RateLimited,
    #[error("not available: {0}")]
    Unavailable(String),
    #[error("{0}")]
    Other(String),
}

/// A channel's live history reader. `fetch` returns messages of exactly the
/// requested conversation, any order; the view sorts, dedupes and pages.
#[async_trait]
pub trait ConversationSource: Send + Sync {
    async fn fetch(&self, request: &SourceRequest) -> Result<Vec<ViewMessage>, SourceError>;

    /// A link that opens the conversation in the channel's own app, if any.
    fn open_link(&self, _request: &SourceRequest) -> Option<String> {
        None
    }
}

/// Live sources by platform (`emails.platform`). Registration happens once
/// at daemon start; a platform without one is served from storage.
#[derive(Default, Clone)]
pub struct ConversationSources {
    by_platform: HashMap<String, Arc<dyn ConversationSource>>,
}

impl ConversationSources {
    pub fn register(&mut self, platform: &str, source: Arc<dyn ConversationSource>) {
        self.by_platform.insert(platform.to_string(), source);
    }

    pub fn get(&self, platform: &str) -> Option<&Arc<dyn ConversationSource>> {
        self.by_platform.get(platform)
    }

    pub fn platforms(&self) -> Vec<String> {
        let mut names: Vec<_> = self.by_platform.keys().cloned().collect();
        names.sort();
        names
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewSource {
    Live,
    Stored,
    Mixed,
    None,
}

/// The `conversation.read` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConversationView {
    pub action_id: String,
    pub status: String,
    pub platform: Option<String>,
    pub counterpart: String,
    pub subject: String,
    pub compose: bool,
    pub messages: Vec<ViewMessage>,
    pub has_more: bool,
    /// Pass as `before` to load the previous page.
    pub next_before: Option<i64>,
    pub partial: bool,
    pub reason: Option<String>,
    pub source: ViewSource,
    pub open_link: Option<String>,
    pub draft_body: Option<String>,
    pub original_body: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    #[error("no such action")]
    NotFound,
    #[error("{0}")]
    Store(String),
}

type CacheKey = (String, i64, usize);
type CacheEntry = (
    Instant,
    Result<Vec<ViewMessage>, SourceError>,
    Option<String>,
);

/// The service behind `conversation.read`.
pub struct ConversationViewer {
    store: Arc<Store>,
    sources: ConversationSources,
    timeout: Duration,
    cache: Mutex<HashMap<CacheKey, CacheEntry>>,
}

impl ConversationViewer {
    pub fn new(store: Arc<Store>, sources: ConversationSources) -> Self {
        Self {
            store,
            sources,
            timeout: LIVE_TIMEOUT,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// One page of the conversation `action_id` answers, oldest first, the
    /// newest `limit` messages strictly before `before` (default: now and on).
    pub async fn read(
        &self,
        action_id: &str,
        before: Option<i64>,
        limit: Option<usize>,
    ) -> Result<ConversationView, ViewError> {
        let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let before_ms = before.unwrap_or(i64::MAX);
        let action = self
            .store
            .action_conversation(action_id)
            .map_err(|e| ViewError::Store(e.to_string()))?
            .ok_or(ViewError::NotFound)?;
        let mut view = ConversationView {
            action_id: action.action_id.clone(),
            status: action.status.clone(),
            platform: action.platform.clone(),
            counterpart: action.counterpart.clone(),
            subject: action.subject.clone(),
            compose: action.is_compose(),
            messages: Vec::new(),
            has_more: false,
            next_before: None,
            partial: false,
            reason: None,
            source: ViewSource::None,
            open_link: None,
            draft_body: action.draft_body.clone(),
            original_body: action.original_body.clone(),
        };
        let Some(scope) = action.scope() else {
            // No thread to read: the triggering message is all there is.
            view.messages = trigger_only(&action);
            if !view.messages.is_empty() {
                view.source = ViewSource::Stored;
            }
            return Ok(view);
        };
        // One extra row tells whether an older page exists.
        let stored = self
            .store
            .conversation_view_stored(&scope, before_ms, limit + 1)
            .map_err(|e| ViewError::Store(e.to_string()))?;
        let request = SourceRequest {
            platform: scope.platform.to_string(),
            account_id: scope.account_id.map(str::to_string),
            thread_id: scope.thread_id.to_string(),
            trigger_message_id: action.trigger_message_id.clone(),
            before_ms,
            limit: limit + 1,
        };
        let live = match self.sources.get(scope.platform) {
            Some(source) => Some(self.live(action_id, source.as_ref(), &request).await),
            None => None,
        };
        let had_stored = !stored.is_empty();
        let (live_rows, live_ok) = match live {
            Some((Ok(rows), link)) => {
                view.open_link = link;
                (rows, true)
            }
            Some((Err(error), link)) => {
                view.open_link = link;
                view.partial = true;
                view.reason = Some(format!(
                    "{} did not answer ({error}); showing what Jarvis has stored",
                    platform_label(scope.platform)
                ));
                (Vec::new(), false)
            }
            None => (Vec::new(), false),
        };
        let had_live = !live_rows.is_empty();
        let mut merged = merge(stored, live_rows, before_ms, &action.trigger_message_id);
        if merged.len() > limit {
            merged.drain(..merged.len() - limit);
            view.has_more = true;
        }
        if merged.is_empty() && before.is_none() {
            merged = trigger_only(&action);
        }
        for message in &mut merged {
            message.is_trigger = message.message_id == action.trigger_message_id;
        }
        view.next_before = view
            .has_more
            .then(|| merged.first().map(|m| m.timestamp_ms))
            .flatten();
        view.source = match (had_live || live_ok, had_stored) {
            (true, true) => ViewSource::Mixed,
            (true, false) => ViewSource::Live,
            (false, _) if !merged.is_empty() => ViewSource::Stored,
            _ => ViewSource::None,
        };
        view.messages = merged;
        Ok(view)
    }

    async fn live(
        &self,
        action_id: &str,
        source: &dyn ConversationSource,
        request: &SourceRequest,
    ) -> (Result<Vec<ViewMessage>, SourceError>, Option<String>) {
        let key = (action_id.to_string(), request.before_ms, request.limit);
        if let Some((at, result, link)) = self.cache.lock().expect("cache poisoned").get(&key) {
            if at.elapsed() < CACHE_TTL {
                return (result.clone(), link.clone());
            }
        }
        let link = source.open_link(request);
        let result = match tokio::time::timeout(self.timeout, source.fetch(request)).await {
            Ok(Ok(rows)) => Ok(rows
                .into_iter()
                .filter(|m| m.timestamp_ms < request.before_ms)
                .collect()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(SourceError::Unavailable("timed out".into())),
        };
        if let Err(error) = &result {
            tracing::warn!(platform = %request.platform, %error, "conversation view: live fetch failed");
        }
        let mut cache = self.cache.lock().expect("cache poisoned");
        cache.retain(|_, (at, _, _)| at.elapsed() < CACHE_TTL);
        cache.insert(key, (Instant::now(), result.clone(), link.clone()));
        (result, link)
    }
}

fn platform_label(platform: &str) -> String {
    match platform {
        "gmail" => "Gmail".into(),
        "imessage" => "iMessage".into(),
        "instagram" => "Instagram".into(),
        "whatsapp" => "WhatsApp".into(),
        "linkedin" => "LinkedIn".into(),
        "slack" => "Slack".into(),
        "discord" | "discord_dm" | "discord-dm" => "Discord".into(),
        other => {
            let mut chars = other.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        }
    }
}

fn trigger_only(action: &ActionConversation) -> Vec<ViewMessage> {
    if action.is_compose() {
        return Vec::new();
    }
    match action
        .original_body
        .as_deref()
        .filter(|b| !b.trim().is_empty())
    {
        Some(body) => vec![ViewMessage {
            message_id: action.trigger_message_id.clone(),
            sender: action.counterpart.clone(),
            body: body.to_string(),
            timestamp_ms: action.trigger_ts_ms.unwrap_or(0),
            from_me: false,
            is_trigger: true,
        }],
        None => Vec::new(),
    }
}

fn body_key(body: &str) -> [u8; 32] {
    let normalized: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    Sha256::digest(normalized.as_bytes()).into()
}

/// Live and stored rows as one oldest-first list: the same `message_id` is
/// one message (live wins: it knows the sender side), and so is the same
/// body from the same side within [`DEDUPE_WINDOW_MS`] (a sent reply the
/// store keeps as an action and the channel returns as a message). A dropped
/// copy carrying `keep_id` (the trigger) lends that id to the kept one.
pub fn merge(
    stored: Vec<ViewMessage>,
    live: Vec<ViewMessage>,
    before_ms: i64,
    keep_id: &str,
) -> Vec<ViewMessage> {
    let mut out: Vec<ViewMessage> = Vec::new();
    let mut ids = HashSet::new();
    for message in live.into_iter().chain(stored) {
        if message.timestamp_ms >= before_ms || !ids.insert(message.message_id.clone()) {
            continue;
        }
        let key = body_key(&message.body);
        let duplicate = out.iter_mut().find(|kept| {
            kept.from_me == message.from_me
                && (kept.timestamp_ms - message.timestamp_ms).abs() <= DEDUPE_WINDOW_MS
                && body_key(&kept.body) == key
        });
        match duplicate {
            Some(kept) if message.message_id == keep_id => kept.message_id = message.message_id,
            Some(_) => {}
            None => out.push(message),
        }
    }
    out.sort_by(|a, b| {
        a.timestamp_ms
            .cmp(&b.timestamp_ms)
            .then_with(|| a.message_id.cmp(&b.message_id))
    });
    out
}

/// #3108 — the Discord card's "Show conversation" reads through the same
/// viewer as the dashboard (shared cache, same scope rules).
#[async_trait]
impl augmentagent_approval_discord::ConversationReader for ConversationViewer {
    async fn recent(
        &self,
        action_id: &str,
        limit: usize,
    ) -> Result<Option<augmentagent_approval_discord::ConversationSnapshot>, String> {
        match self.read(action_id, None, Some(limit)).await {
            Ok(view) => Ok(Some(augmentagent_approval_discord::ConversationSnapshot {
                counterpart: view.counterpart,
                compose: view.compose,
                messages: view.messages,
                has_more: view.has_more,
                partial: view.partial,
                reason: view.reason,
            })),
            Err(ViewError::NotFound) => Ok(None),
            Err(ViewError::Store(e)) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::rusqlite::params;

    fn msg(id: &str, ts: i64, body: &str, from_me: bool) -> ViewMessage {
        ViewMessage {
            message_id: id.into(),
            sender: if from_me { "me".into() } else { "peer".into() },
            body: body.into(),
            timestamp_ms: ts,
            from_me,
            is_trigger: false,
        }
    }

    struct Fake {
        rows: Result<Vec<ViewMessage>, SourceError>,
        calls: Mutex<Vec<SourceRequest>>,
        delay: Duration,
    }

    #[async_trait]
    impl ConversationSource for Fake {
        async fn fetch(&self, request: &SourceRequest) -> Result<Vec<ViewMessage>, SourceError> {
            self.calls.lock().unwrap().push(request.clone());
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.rows.clone()
        }
        fn open_link(&self, request: &SourceRequest) -> Option<String> {
            Some(format!("https://example.test/{}", request.thread_id))
        }
    }

    fn fake(rows: Result<Vec<ViewMessage>, SourceError>) -> Arc<Fake> {
        Arc::new(Fake {
            rows,
            calls: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        })
    }

    /// Thread T on account A: three inbound + one owner row; another
    /// account and another thread hold rows that must never appear.
    fn seeded() -> (tempfile::TempDir, Arc<Store>, String) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path().join("data.db")).unwrap());
        store
            .with_conn(|c| {
                for (id, thread, account, from, body, ts) in [
                    ("m1", "T", "A", "peer@x", "hi there", "2026-01-01T00:01:00Z"),
                    ("m2", "T", "A", "me@a", "hello back", "2026-01-01T00:02:00Z"),
                    ("m3", "T", "A", "peer@x", "are you free?", "2026-01-01T00:03:00Z"),
                    ("other-thread", "U", "A", "peer@x", "secret U", "2026-01-01T00:02:30Z"),
                    ("other-account", "T", "B", "peer@x", "secret B", "2026-01-01T00:02:40Z"),
                ] {
                    c.execute(
                        "INSERT INTO emails(messageId,threadId,fromEmail,subject,body,receivedAt,firstSeenAt,platform,accountEntityId,kind)
                         VALUES (?1,?2,?3,'subj',?4,?5,1,'imessage',?6,'dm')",
                        params![id, thread, from, body, ts, account],
                    )?;
                }
                c.execute(
                    "INSERT INTO message_index(message_id,platform,conv_kind,conversation_id,sender_handle,from_me,ts_ms,has_attachment,extractor_version)
                     VALUES ('m2','imessage','dm','T','me@a',1,0,0,1)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let id = store
            .log_action(
                "m3",
                Some("T"),
                "peer@x",
                "subj",
                Some("are you free?"),
                Some("Yes, 3pm works."),
                augmentagent_store::ActionStatus::Pending,
            )
            .unwrap();
        (dir, store, id)
    }

    #[tokio::test]
    async fn stored_view_is_exact_scope_oldest_first_with_owner_side() {
        let (_dir, store, id) = seeded();
        let viewer = ConversationViewer::new(store, ConversationSources::default());
        let view = viewer.read(&id, None, None).await.unwrap();
        let ids: Vec<_> = view
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(ids, ["m1", "m2", "m3"]);
        assert!(view.messages[1].from_me);
        assert!(!view.messages[0].from_me);
        assert!(view.messages[2].is_trigger);
        assert!(view.messages.iter().all(|m| !m.body.starts_with("secret")));
        assert_eq!(view.source, ViewSource::Stored);
        assert!(!view.partial);
        assert_eq!(view.draft_body.as_deref(), Some("Yes, 3pm works."));
    }

    #[tokio::test]
    async fn sent_replies_on_the_thread_count_as_the_owners() {
        let (_dir, store, id) = seeded();
        let sent = store
            .log_action(
                "m1",
                Some("T"),
                "peer@x",
                "subj",
                Some("hi there"),
                Some("earlier reply"),
                augmentagent_store::ActionStatus::Sent,
            )
            .unwrap();
        let viewer = ConversationViewer::new(store, ConversationSources::default());
        let view = viewer.read(&id, None, None).await.unwrap();
        let reply = view
            .messages
            .iter()
            .find(|m| m.message_id == format!("action:{sent}"))
            .expect("sent reply shown");
        assert!(reply.from_me);
        assert_eq!(reply.body, "earlier reply");
    }

    #[tokio::test]
    async fn live_rows_merge_and_dedupe_with_stored() {
        let (_dir, store, id) = seeded();
        let ts = |m: i64| 1_767_225_600_000 + m * 60_000;
        let source = fake(Ok(vec![
            msg("m2", ts(2), "hello back", true),
            msg("live-dup", ts(3) + 30_000, "are   you free?", false),
            msg("live-new", ts(0), "first ever", false),
        ]));
        let mut sources = ConversationSources::default();
        sources.register("imessage", source.clone());
        let viewer = ConversationViewer::new(store, sources);
        let view = viewer.read(&id, None, None).await.unwrap();
        let ids: Vec<_> = view
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(ids, ["live-new", "m1", "m2", "m3"]);
        assert!(view.messages[3].is_trigger);
        assert_eq!(view.source, ViewSource::Mixed);
        assert_eq!(view.open_link.as_deref(), Some("https://example.test/T"));
        let call = source.calls.lock().unwrap()[0].clone();
        assert_eq!(call.thread_id, "T");
        assert_eq!(call.account_id.as_deref(), Some("A"));
        assert_eq!(call.trigger_message_id, "m3");
        // Cached: a second open does not call the source again.
        viewer.read(&id, None, None).await.unwrap();
        assert_eq!(source.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn live_failure_is_partial_and_keeps_stored() {
        let (_dir, store, id) = seeded();
        let mut sources = ConversationSources::default();
        sources.register("imessage", fake(Err(SourceError::RateLimited)));
        let viewer = ConversationViewer::new(store, sources);
        let view = viewer.read(&id, None, None).await.unwrap();
        assert_eq!(view.messages.len(), 3);
        assert!(view.partial);
        assert!(view.reason.unwrap().contains("rate limited"));
        assert_eq!(view.source, ViewSource::Stored);
    }

    #[tokio::test]
    async fn live_timeout_is_partial() {
        let (_dir, store, id) = seeded();
        let mut sources = ConversationSources::default();
        sources.register(
            "imessage",
            Arc::new(Fake {
                rows: Ok(vec![]),
                calls: Mutex::new(Vec::new()),
                delay: Duration::from_millis(200),
            }),
        );
        let viewer =
            ConversationViewer::new(store, sources).with_timeout(Duration::from_millis(20));
        let view = viewer.read(&id, None, None).await.unwrap();
        assert!(view.partial);
        assert!(view.reason.unwrap().contains("timed out"));
        assert_eq!(view.messages.len(), 3);
    }

    #[tokio::test]
    async fn pages_backwards_with_next_before() {
        let (_dir, store, id) = seeded();
        let viewer = ConversationViewer::new(store, ConversationSources::default());
        let page = viewer.read(&id, None, Some(2)).await.unwrap();
        assert_eq!(
            page.messages
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m2", "m3"]
        );
        assert!(page.has_more);
        let older = viewer.read(&id, page.next_before, Some(2)).await.unwrap();
        assert_eq!(
            older
                .messages
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m1"]
        );
        assert!(!older.has_more);
        assert_eq!(older.next_before, None);
    }

    #[tokio::test]
    async fn unknown_action_is_not_found() {
        let (_dir, store, _) = seeded();
        let viewer = ConversationViewer::new(store, ConversationSources::default());
        assert_eq!(
            viewer.read("nope", None, None).await,
            Err(ViewError::NotFound)
        );
    }

    #[tokio::test]
    async fn orphan_action_without_a_source_row_reads_its_original_body() {
        let (_dir, store, _) = seeded();
        let id = store
            .log_action(
                "missing",
                None,
                "peer",
                "s",
                Some("orphan body"),
                Some("d"),
                augmentagent_store::ActionStatus::Pending,
            )
            .unwrap();
        let viewer = ConversationViewer::new(store, ConversationSources::default());
        let view = viewer.read(&id, None, None).await.unwrap();
        assert_eq!(view.platform, None);
        assert_eq!(view.messages.len(), 1);
        assert!(view.messages[0].is_trigger);
        assert_eq!(view.messages[0].body, "orphan body");
    }

    #[tokio::test]
    async fn compose_card_has_no_history() {
        let (_dir, store, _) = seeded();
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO emails(messageId,threadId,fromEmail,subject,body,receivedAt,firstSeenAt,platform,accountEntityId,kind)
                     VALUES ('c1',NULL,'me','new','','',1,'imessage','A','compose')",
                    [],
                )
            })
            .unwrap();
        let id = store
            .log_action(
                "c1",
                None,
                "friend",
                "new",
                None,
                Some("hey!"),
                augmentagent_store::ActionStatus::Pending,
            )
            .unwrap();
        let viewer = ConversationViewer::new(store, ConversationSources::default());
        let view = viewer.read(&id, None, None).await.unwrap();
        assert!(view.compose);
        assert!(view.messages.is_empty());
        assert_eq!(view.source, ViewSource::None);
    }

    #[test]
    fn merge_keeps_both_sides_of_identical_text() {
        let merged = merge(
            vec![msg("a", 1_000, "ok", false)],
            vec![msg("b", 1_500, "ok", true)],
            i64::MAX,
            "",
        );
        assert_eq!(merged.len(), 2);
    }

    #[tokio::test]
    async fn discord_reader_returns_the_newest_page_and_none_for_unknown() {
        use augmentagent_approval_discord::ConversationReader;
        let (_dir, store, id) = seeded();
        let viewer = ConversationViewer::new(store, ConversationSources::default());
        let snap = viewer.recent(&id, 2).await.unwrap().expect("action exists");
        let bodies: Vec<_> = snap.messages.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["hello back", "are you free?"]);
        assert!(snap.has_more);
        assert!(viewer.recent("nope", 15).await.unwrap().is_none());
    }
}
