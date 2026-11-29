//! Gmail client over Composio HTTP (`/v3/actions/execute`).
//!
//! Thin wrapper: one function per Composio action we use. The channel adapter
//! depends on the `GmailApi` trait so Phase 1 tests can inject a fake.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::DateTime;
use serde::Deserialize;
use thiserror::Error;

use augmentagent_store::{Email, GmailRateRefusal};

use crate::outbound::parse_rfc2822_or_ms;

#[derive(Debug, Error)]
pub enum GmailError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("composio: {message}")]
    Composio { message: String },
    /// A Gmail REST / Google OAuth failure on the direct client (#1573).
    #[error("google: {message}")]
    Google { message: String },
    #[error("decode: {0}")]
    Decode(String),
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("composio Gmail rate limit; retry after {retry_after} (composio log_id {log_id})")]
    RateLimited {
        retry_after_ms: i64,
        retry_after: String,
        log_id: String,
    },
}

#[async_trait]
pub trait GmailApi: Send + Sync {
    /// Fetch unread emails for an entity. Returns up to `limit` messages.
    async fn fetch_unread(&self, entity_id: &str, limit: u32) -> Result<Vec<Email>, GmailError>;

    /// Fetch unread emails that arrived at or after `since_ms` (epoch ms,
    /// `None` = no lower bound). This is the poller's entry point: with a
    /// cursor it only pages through mail newer than the previous successful
    /// tick, so a mailbox carrying hundreds of old unread messages no longer
    /// costs the full `limit / PAGE_SIZE` fetch calls every cycle.
    ///
    /// Default impl ignores the cursor and delegates to [`fetch_unread`] so
    /// test fakes keep compiling; `ComposioClient` overrides it with an
    /// `is:unread after:<epoch secs>` query (see [`unread_query`]).
    async fn fetch_unread_since(
        &self,
        entity_id: &str,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Email>, GmailError> {
        let _ = since_ms;
        self.fetch_unread(entity_id, limit).await
    }

    /// Fetch emails matching a Gmail search query (e.g. `from:jeremy@acme.example.com`,
    /// `subject:deadline after:2026/04/01`). Returns up to `limit` messages.
    async fn fetch_with_query(
        &self,
        entity_id: &str,
        query: &str,
        limit: u32,
    ) -> Result<Vec<Email>, GmailError>;

    /// Fetch sent-mail history for tone-mirroring backfill (#73).
    ///
    /// Wraps `in:sent` with an optional `after:<since_iso>` (YYYY/MM/DD)
    /// clause and walks pages up to `max_total` messages. Implementations
    /// SHOULD insert a small inter-page sleep to stay under Composio's
    /// observed ~5 req/s rate limit; the default `ComposioClient` impl uses
    /// 200ms per page.
    ///
    /// Default impl delegates to `fetch_with_query` so test fakes that
    /// override only one method still work; `ComposioClient` overrides this
    /// to lift the page cap from 10 → 25 (500 / 20).
    async fn fetch_sent_history(
        &self,
        entity_id: &str,
        since_iso: Option<&str>,
        max_total: u32,
    ) -> Result<Vec<Email>, GmailError> {
        let mut q = String::from("in:sent");
        if let Some(d) = since_iso {
            q.push_str(" after:");
            q.push_str(d);
        }
        self.fetch_with_query(entity_id, &q, max_total).await
    }

    /// Fetch the last `max` messages of a Gmail thread, oldest-first, for
    /// thread-aware drafting (#32).
    ///
    /// Wraps Gmail `users.threads.get`. `max = 0` means no trim — the whole
    /// thread. Implementations SHOULD return the chronologically-ordered
    /// messages and leave token/char budgeting to the caller, but that is a
    /// preference, not a guarantee the provider makes: callers that depend on
    /// which message is oldest must order by `Email::date` themselves (#651).
    /// The default impl returns an empty Vec so test fakes that don't model
    /// threads still compile; `ComposioClient` overrides it with a real
    /// `GMAIL_FETCH_MESSAGE_BY_THREAD_ID` call.
    async fn fetch_thread_messages(
        &self,
        _entity_id: &str,
        _thread_id: &str,
        _max: u32,
    ) -> Result<Vec<Email>, GmailError> {
        Ok(Vec::new())
    }

    /// #2332 — the image attachments of one message, as (lower-case
    /// extension, bytes), at most `max`, for the drafter to look at. Best
    /// effort: a failure yields fewer images, never an error. The default
    /// returns none so test fakes need not model attachments.
    async fn image_attachments(
        &self,
        _entity_id: &str,
        _message_id: &str,
        _max: usize,
    ) -> Vec<(String, Vec<u8>)> {
        Vec::new()
    }

    /// Create a reply draft. Returns the draft ID.
    async fn create_draft(
        &self,
        entity_id: &str,
        to: &str,
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
    ) -> Result<String, GmailError>;

    /// Create a reply draft carrying Cc recipients (#629 reply-all). The
    /// default impl drops `cc` and delegates to [`create_draft`] so test
    /// fakes that don't model Cc keep compiling; `ComposioClient` overrides
    /// it to pass the list through `GMAIL_CREATE_EMAIL_DRAFT`'s `cc` param.
    async fn create_draft_with_cc(
        &self,
        entity_id: &str,
        to: &str,
        cc: &[String],
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
    ) -> Result<String, GmailError> {
        let _ = cc;
        self.create_draft(entity_id, to, subject, body, thread_id)
            .await
    }

    /// Create the draft of a queued compose attempt (#2388), stamping
    /// `compose_key` into the [`COMPOSE_KEY_HEADER`] MIME header so a later
    /// attempt at the same compose adopts this draft instead of writing a
    /// second one. Default impl drops the key and delegates to
    /// [`create_draft`], so test fakes keep compiling.
    async fn create_keyed_draft(
        &self,
        entity_id: &str,
        to: &str,
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
        compose_key: &str,
    ) -> Result<String, GmailError> {
        let _ = compose_key;
        self.create_draft(entity_id, to, subject, body, thread_id).await
    }

    /// The drafts that could be the compose `identity` describes (#2388) —
    /// narrowing only, see [`DraftCandidate::could_be`]. Default impl finds
    /// nothing, so a fake that doesn't model drafts reconciles as `Absent`.
    async fn find_compose_drafts(
        &self,
        entity_id: &str,
        identity: &ComposeIdentity<'_>,
    ) -> Result<Vec<DraftCandidate>, GmailError> {
        let _ = (entity_id, identity);
        Ok(Vec::new())
    }

    /// Whether the compose `identity` describes already has a draft in the
    /// mailbox (#2388). A candidate is adopted only when it carries exactly
    /// this compose's [`COMPOSE_KEY_HEADER`] value: matching recipients and
    /// subject are how candidates are found, never why one is reused.
    async fn reconcile_compose_draft(
        &self,
        entity_id: &str,
        identity: &ComposeIdentity<'_>,
    ) -> DraftReconciliation {
        let key = compose_key(identity);
        let found = match self.find_compose_drafts(entity_id, identity).await {
            Ok(found) => found,
            Err(e) => return DraftReconciliation::LookupFailed(e.to_string()),
        };
        let mut keyed: Vec<DraftCandidate> =
            found.into_iter().filter(|c| c.compose_key.as_deref() == Some(key.as_str())).collect();
        match keyed.len() {
            0 => DraftReconciliation::Absent,
            1 => DraftReconciliation::Adopted(keyed.remove(0)),
            _ => DraftReconciliation::Ambiguous(keyed),
        }
    }

    /// Replace an existing draft's content. Returns the NEW draft id — the
    /// old id is invalid afterwards.
    ///
    /// Composio has no update-draft tool (`GMAIL_UPDATE_DRAFT` 404s with
    /// Tool_ToolNotFound — #382), so "update" is modeled as create-then-delete
    /// using the two tools that do exist. `thread_id` re-attaches the new
    /// draft to a thread; pass the old draft's thread to keep a reply
    /// threaded. Delete failure is non-fatal (the caller's goal — a draft
    /// with the new content — is met); the orphaned old draft is logged.
    async fn update_draft(
        &self,
        entity_id: &str,
        draft_id: &str,
        to: &str,
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
    ) -> Result<String, GmailError> {
        let new_id = self
            .create_draft(entity_id, to, subject, body, thread_id)
            .await?;
        if let Err(e) = self.delete_draft(entity_id, draft_id).await {
            tracing::warn!(
                old_draft_id = draft_id,
                new_draft_id = %new_id,
                "update_draft: new draft created but old draft not deleted: {e}"
            );
        }
        Ok(new_id)
    }

    /// Send an existing draft. Returns the Gmail message id of the message
    /// that landed in SENT, when the provider reports one.
    ///
    /// #449: the id is what lets the OutboundObserver tell the daemon's own
    /// replies apart from replies the user typed in Gmail web/mobile. Callers
    /// MUST hand it to `Store::record_self_sent_message`. `None` means the
    /// provider didn't return an id — the send still succeeded, and the
    /// observer falls back to `Store::has_daemon_send_near`.
    async fn send_draft(
        &self,
        entity_id: &str,
        draft_id: &str,
    ) -> Result<Option<String>, GmailError>;

    /// Delete an unsent draft from Gmail/Drafts. Used to clean up orphans
    /// after revise and to discard drafts the approver chose to skip.
    async fn delete_draft(&self, entity_id: &str, draft_id: &str) -> Result<(), GmailError>;
}

pub struct ComposioClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    rate_limit_store: Option<Arc<augmentagent_store::Store>>,
    call_origin: &'static str,
    /// #1573 — the direct Google client, built on first use from
    /// `GOOGLE_OAUTH_CLIENT_ID` / `GOOGLE_OAUTH_CLIENT_SECRET`. Every method
    /// on this type routes `google:<address>` entities here and leaves
    /// Composio entities on the Composio path, so callers keep one client
    /// type while mailboxes migrate one reconnect at a time.
    google: std::sync::OnceLock<Result<Arc<crate::google::GoogleGmail>, String>>,
}

impl ComposioClient {
    pub fn new(api_key: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url: "https://backend.composio.dev".into(),
            api_key,
            rate_limit_store: None,
            call_origin: "unknown",
            google: std::sync::OnceLock::new(),
        }
    }

    /// Serve Google-connected entities through `google` instead of building
    /// one from the environment (tests, or an embedding that already holds
    /// a client).
    pub fn with_google(self, google: Arc<crate::google::GoogleGmail>) -> Self {
        let _ = self.google.set(Ok(google));
        self
    }

    /// The direct client for `entity_id`, when it is a Google-connected
    /// mailbox: `None` for a Composio entity, `Some(Err)` when the entity is
    /// Google's but the operator's OAuth client is not configured.
    fn google_route(
        &self,
        entity_id: &str,
    ) -> Option<Result<(Arc<crate::google::GoogleGmail>, String), GmailError>> {
        let email = crate::google::email_of(entity_id)?;
        let built = self.google.get_or_init(|| {
            crate::google::GoogleGmail::from_env()
                .map(|g| match &self.rate_limit_store {
                    // #1833 D12 — the daemon's store also receives each
                    // Gmail-direct message's sender authentication.
                    Some(store) => g.with_sender_auth_store(Arc::clone(store)),
                    None => g,
                })
                .map(Arc::new)
                .map_err(|e| e.to_string())
        });
        Some(match built {
            Ok(g) => Ok((Arc::clone(g), email.to_string())),
            Err(msg) => Err(GmailError::Invalid(format!(
                "{entity_id} is a Google-connected mailbox but the direct client is unavailable: {msg}"
            ))),
        })
    }

    pub fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    /// Shares one persisted cooldown across the daemon and separate CLI calls.
    pub fn with_rate_limit_store(mut self, store: Arc<augmentagent_store::Store>) -> Self {
        self.rate_limit_store = Some(store);
        self
    }

    /// #1384 — tags ledgered rate-limit refusals with where the call came
    /// from: `"interactive"` for an owner command, `"background"` for the
    /// poller/observers. Unset builders stay `"unknown"`.
    pub fn with_call_origin(mut self, origin: &'static str) -> Self {
        self.call_origin = origin;
        self
    }

    async fn execute(
        &self,
        action: &str,
        entity_id: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, GmailError> {
        if action == "GMAIL_FETCH_EMAILS" {
            self.reject_if_cooling_down(entity_id)?;
        }
        let url = format!("{}/api/v3/tools/execute/{}", self.base_url, action);
        let body = serde_json::json!({
            "user_id": entity_id,
            "arguments": arguments,
        });

        const MAX_ATTEMPTS: u32 = 3;
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let resp_result = self
                .http
                .post(&url)
                .header("x-api-key", &self.api_key)
                .json(&body)
                .send()
                .await;

            match resp_result {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        let v = resp.json::<serde_json::Value>().await?;
                        let checked = check_envelope(action, v);
                        match &checked {
                            Err(err @ GmailError::RateLimited { retry_after_ms, retry_after, log_id }) => {
                                // Ledgered for every action, not just fetch, so a
                                // future rate-limited search/send is not dropped.
                                self.ledger(GmailRateRefusal {
                                    observed_at_ms: wallclock_ms(),
                                    entity_id: entity_id.to_string(),
                                    // Resolved from the registry by the store.
                                    mailbox: None,
                                    action: action.to_string(),
                                    class: "envelope".into(),
                                    origin: self.call_origin.to_string(),
                                    retry_after_ms: Some(*retry_after_ms),
                                    retry_after_raw: Some(retry_after.clone()),
                                    provider_message: err.to_string(),
                                    headers_json: None,
                                    log_id: Some(log_id.clone()),
                                    attempt: attempt as i64,
                                });
                                if action == "GMAIL_FETCH_EMAILS" {
                                    // The background poller backs off through
                                    // the persisted cooldown (the next call is
                                    // short-circuited by reject_if_cooling_down),
                                    // so a fetch throttle surfaces at once rather
                                    // than being retried in-loop here.
                                    self.record_cooldown(entity_id, *retry_after_ms, Some(log_id))?;
                                } else if attempt < MAX_ATTEMPTS {
                                    // #1486 — Composio reports an upstream Gmail
                                    // throttle as an HTTP 200 envelope with
                                    // `successful:false`, so the write/profile
                                    // paths never reached the HTTP-429 backoff
                                    // below and failed on the first refusal.
                                    // Treat an envelope throttle like a 429: back
                                    // off and retry so a transient spike doesn't
                                    // lose a compose. If every attempt is refused
                                    // the parsed retry_after still rides the final
                                    // error, so the caller learns when to retry.
                                    tracing::warn!(
                                        action, attempt, retry_after = %retry_after,
                                        "composio envelope rate limit; backing off"
                                    );
                                    backoff(attempt).await;
                                    continue;
                                }
                            }
                            Ok(_) if action == "GMAIL_FETCH_EMAILS" => {
                                self.clear_cooldown(entity_id)?;
                            }
                            _ => {}
                        }
                        return checked;
                    }
                    // Retry 5xx and 429; surface 4xx (other than 429) immediately.
                    let retryable = status.as_u16() == 429 || status.is_server_error();
                    // #1384 — snapshot the rate-limit headers while the response
                    // is still live: `resp.text()` below consumes it, and these
                    // headers are the only non-wording evidence that separates a
                    // platform-budget 429 from an upstream per-user refusal.
                    let headers = (status.as_u16() == 429)
                        .then(|| snapshot_rate_limit_headers(resp.headers()));
                    let text = resp.text().await.unwrap_or_default();
                    let err = GmailError::Composio {
                        message: format!("{action} → {status}: {text}"),
                    };
                    if let Some((headers_json, retry)) = headers {
                        // Every observed 429 is a real refusal, retried or not.
                        self.ledger(GmailRateRefusal {
                            observed_at_ms: wallclock_ms(),
                            entity_id: entity_id.to_string(),
                            mailbox: None,
                            action: action.to_string(),
                            class: "http_429".into(),
                            origin: self.call_origin.to_string(),
                            retry_after_ms: retry.as_ref().and_then(|(ms, _)| *ms),
                            retry_after_raw: retry.map(|(_, raw)| raw),
                            provider_message: err.to_string(),
                            headers_json,
                            log_id: None,
                            attempt: attempt as i64,
                        });
                    }
                    if retryable && attempt < MAX_ATTEMPTS {
                        tracing::warn!(
                            action, status = %status, attempt, "composio retryable failure; backing off"
                        );
                        backoff(attempt).await;
                        continue;
                    }
                    return Err(err);
                }
                Err(e) if attempt < MAX_ATTEMPTS && is_transient_reqwest(&e) => {
                    tracing::warn!(action, attempt, "composio transport error; retrying: {e}");
                    backoff(attempt).await;
                    continue;
                }
                Err(e) => return Err(GmailError::Http(e)),
            }
        }
    }

    fn reject_if_cooling_down(&self, entity_id: &str) -> Result<(), GmailError> {
        let Some(store) = &self.rate_limit_store else {
            return Ok(());
        };
        let retry_after_ms = store
            .gmail_fetch_cooldown_until(entity_id, wallclock_ms())
            .map_err(|e| GmailError::Composio { message: format!("read Gmail cooldown: {e}") })?;
        if let Some(retry_after_ms) = retry_after_ms {
            // #1384 — deliberately NOT ledgered: this is our own refusal
            // replaying a boundary already recorded when the provider set it,
            // so counting it would inflate "how often the provider refuses us"
            // by every call we make during one cooldown window.
            return Err(rate_limited_error(retry_after_ms, "cached"));
        }
        Ok(())
    }

    /// Diagnostics only: a failed ledger write must never change the outcome
    /// or the error of the Gmail call that produced it (#1384).
    fn ledger(&self, row: GmailRateRefusal) {
        let Some(store) = &self.rate_limit_store else {
            return;
        };
        if let Err(e) = store.record_gmail_rate_refusal(&row) {
            let (action, class) = (&row.action, &row.class);
            tracing::warn!(%action, %class, "could not record Gmail rate-limit refusal: {e}");
        }
    }

    fn record_cooldown(&self, entity_id: &str, retry_after_ms: i64, log_id: Option<&str>) -> Result<(), GmailError> {
        if let Some(store) = &self.rate_limit_store {
            store.set_gmail_fetch_cooldown(entity_id, retry_after_ms, log_id)
                .map_err(|e| GmailError::Composio { message: format!("persist Gmail cooldown: {e}") })?;
        }
        Ok(())
    }

    fn clear_cooldown(&self, entity_id: &str) -> Result<(), GmailError> {
        if let Some(store) = &self.rate_limit_store {
            store.clear_gmail_fetch_cooldown(entity_id)
                .map_err(|e| GmailError::Composio { message: format!("clear Gmail cooldown: {e}") })?;
        }
        Ok(())
    }

    /// Resolve the Gmail address for a connected account via Composio's
    /// `GMAIL_GET_PROFILE` (wraps Gmail API `users.getProfile`). Composio
    /// doesn't surface the address on the connection itself, so this lookup
    /// is the only way to label an entity by who it actually is. The address
    /// lands at `data.response_data.emailAddress`; `find_string_field` walks
    /// to it regardless of the exact nesting.
    pub async fn get_profile_email(&self, entity_id: &str) -> Result<String, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.profile_email(&email).await;
        }
        let v = self
            .execute("GMAIL_GET_PROFILE", entity_id, serde_json::json!({}))
            .await?;
        find_string_field(&v, &["emailAddress", "email"]).ok_or_else(|| {
            GmailError::Decode(format!(
                "no emailAddress in GMAIL_GET_PROFILE response: {}",
                serde_json::to_string(&v).unwrap_or_default()
            ))
        })
    }

    /// Resolve a Gmail id — message id OR thread id — to the thread id it
    /// belongs to, scoped to one account's mailbox (#381).
    ///
    /// `GMAIL_CREATE_EMAIL_DRAFT`'s `thread_id` must be a real Gmail thread
    /// id; a message id 404s ("Requested entity was not found"). Callers
    /// usually hold a messageId from `gmail search`, so we accept either:
    ///
    /// 1. Try `users.messages.get` (format=minimal — tiny payload). A message
    ///    id resolves to its `threadId`; a thread-HEAD id also succeeds
    ///    (Gmail thread ids equal the first message's id) and maps to itself.
    /// 2. Fall back to `users.threads.get` for the rare valid thread id whose
    ///    head message was deleted.
    ///
    /// Both failing means the id isn't in THIS account's mailbox at all —
    /// commonly the thread lives in a different connected account.
    /// Enumerate a message's attachments (#937) via
    /// `GMAIL_FETCH_MESSAGE_BY_MESSAGE_ID` format=full — the only fetch shape
    /// that carries `attachmentList` with `attachmentId`s.
    pub async fn list_attachments(
        &self,
        entity_id: &str,
        message_id: &str,
    ) -> Result<Vec<AttachmentMeta>, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.list_attachments(&email, message_id).await;
        }
        // No inline `user_id` (see resolve_thread_id): account routing is the
        // execute() envelope's job.
        let args = serde_json::json!({
            "message_id": message_id,
            "format": "full",
        });
        let v = self
            .execute("GMAIL_FETCH_MESSAGE_BY_MESSAGE_ID", entity_id, args)
            .await?;
        Ok(attachments_from_fetch(&v))
    }

    /// Stage one attachment for download (#937) via `GMAIL_GET_ATTACHMENT`.
    /// Returns the presigned URL envelope; fetch the bytes with
    /// [`Self::download_url`]. `file_name` is required by Composio (it names
    /// the staged object) — pass the attachment's own filename.
    pub async fn get_attachment_file(
        &self,
        entity_id: &str,
        message_id: &str,
        attachment_id: &str,
        file_name: &str,
    ) -> Result<AttachmentFile, GmailError> {
        let args = serde_json::json!({
            "message_id": message_id,
            "attachment_id": attachment_id,
            "file_name": file_name,
        });
        let v = self.execute("GMAIL_GET_ATTACHMENT", entity_id, args).await?;
        parse_attachment_file(&v)
    }

    /// The bytes of one attachment plus the MIME type the provider reported,
    /// whichever transport the mailbox is on: Composio stages the file and
    /// hands back a presigned URL to download; Google returns the bytes
    /// inline from `messages.attachments.get` (#1573). `file_name` is only
    /// needed by Composio, which names the staged object after it.
    pub async fn fetch_attachment_bytes(
        &self,
        entity_id: &str,
        message_id: &str,
        attachment_id: &str,
        file_name: &str,
    ) -> Result<(Vec<u8>, Option<String>), GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            let bytes = g.attachment_bytes(&email, message_id, attachment_id).await?;
            return Ok((bytes, None));
        }
        let file = self
            .get_attachment_file(entity_id, message_id, attachment_id, file_name)
            .await?;
        let (bytes, content_type) = self.download_url(&file.s3url).await?;
        let mime = Some(file.mimetype)
            .filter(|m| !m.trim().is_empty())
            .or(content_type);
        Ok((bytes, mime))
    }

    /// GET a presigned URL (no Composio auth header — the signature IS the
    /// auth). Returns the bytes and the `Content-Type` the store reported.
    pub async fn download_url(&self, url: &str) -> Result<(Vec<u8>, Option<String>), GmailError> {
        // `reqwest::Client::new()` has no default timeout; a stalled peer
        // would otherwise hang `bytes()` forever. Per-request timeout covers
        // the body read too (CodeRabbit on #946).
        let resp = self
            .http
            .get(url)
            .timeout(std::time::Duration::from_secs(120))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GmailError::Composio {
                message: format!("attachment download → {status}: {}", text.trim()),
            });
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let bytes = resp.bytes().await?.to_vec();
        Ok((bytes, content_type))
    }

    pub async fn resolve_thread_id(
        &self,
        entity_id: &str,
        id: &str,
    ) -> Result<String, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.resolve_thread_id(&email, id).await;
        }
        // NOTE: no inline `user_id` in the arguments. The Gmail tools forward
        // it as the Gmail API `users/<user_id>/…` path segment, where only
        // 'me' or an email address is valid — a Composio entity id 403s with
        // "Delegation denied". Account routing is the execute() envelope's job.
        let args = serde_json::json!({
            "message_id": id,
            "format": "minimal",
        });
        // execute() rejects successful:false envelopes centrally (#402), so
        // an Ok here is a real hit.
        if let Ok(v) = self
            .execute("GMAIL_FETCH_MESSAGE_BY_MESSAGE_ID", entity_id, args)
            .await
        {
            if let Some(t) = find_string_field(&v, &["threadId", "thread_id"]) {
                return Ok(t);
            }
        }
        match self.fetch_thread_messages(entity_id, id, 1).await {
            Ok(msgs) if !msgs.is_empty() => Ok(id.to_string()),
            _ => Err(GmailError::Composio {
                message: format!(
                    "id {id} is neither a message nor a thread in this account's mailbox"
                ),
            }),
        }
    }

    /// Look up the thread an existing draft is attached to, via
    /// `GMAIL_LIST_DRAFTS` (there is no get-draft tool in the Composio
    /// catalog). Returns `Ok(None)` when the draft is standalone — Gmail
    /// gives an unthreaded draft its own thread (threadId == message id),
    /// and recreating against that thread would 404 once the draft is
    /// deleted — or when the draft isn't in the first `MAX_PAGES` pages.
    pub async fn get_draft_thread_id(
        &self,
        entity_id: &str,
        draft_id: &str,
    ) -> Result<Option<String>, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.draft_thread_id(&email, draft_id).await;
        }
        const MAX_PAGES: u32 = 5;
        let mut page_token: Option<String> = None;
        for _ in 0..MAX_PAGES {
            // No inline user_id — see resolve_thread_id for why.
            let mut args = serde_json::json!({
                "max_results": 100,
                "verbose": false,
            });
            if let Some(t) = &page_token {
                args["page_token"] = serde_json::Value::String(t.clone());
            }
            let v = self.execute("GMAIL_LIST_DRAFTS", entity_id, args).await?;
            let drafts = v
                .pointer("/data/drafts")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            for d in &drafts {
                if d.get("id").and_then(serde_json::Value::as_str) != Some(draft_id) {
                    continue;
                }
                let msg_id = d
                    .pointer("/message/id")
                    .and_then(serde_json::Value::as_str);
                let thread_id = d
                    .pointer("/message/threadId")
                    .or_else(|| d.pointer("/message/thread_id"))
                    .and_then(serde_json::Value::as_str);
                return Ok(match (msg_id, thread_id) {
                    (Some(m), Some(t)) if m != t => Some(t.to_string()),
                    _ => None,
                });
            }
            page_token = v
                .pointer("/data/next_page_token")
                .or_else(|| v.pointer("/data/nextPageToken"))
                .and_then(serde_json::Value::as_str)
                .map(String::from);
            if page_token.is_none() {
                break;
            }
        }
        Ok(None)
    }

    /// #417 — Upload a local file into Composio's attachment store and return
    /// the `{name, mimetype, s3key}` triple the Gmail tools take as their
    /// `attachment` argument.
    ///
    /// Flow (probed live 2026-07-09): POST `/api/v3/files/upload/request`
    /// with `{toolkit_slug, tool_slug, tool_input_field: "attachment",
    /// filename, mimetype, md5}` → `{key, new_presigned_url}`; PUT the raw
    /// bytes to the presigned URL (Content-Type must match the one signed
    /// into the URL); pass `key` as `s3key`. When the same md5 was uploaded
    /// before, the response can omit `new_presigned_url` — the object
    /// already exists and `key` is reusable as-is.
    pub async fn upload_attachment(
        &self,
        tool_slug: &str,
        path: &std::path::Path,
    ) -> Result<Attachment, GmailError> {
        // Validate the file now (the operator gets the error before any
        // draft exists) but defer the Composio upload to draft time, when the
        // target mailbox — and therefore the transport — is known (#1573).
        let meta = std::fs::metadata(path).map_err(|e| {
            GmailError::Decode(format!("read attachment {}: {e}", path.display()))
        })?;
        if !meta.is_file() {
            return Err(GmailError::Invalid(format!(
                "attachment {} is not a regular file",
                path.display()
            )));
        }
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("attachment")
            .to_string();
        let mimetype = guess_mimetype(&name).to_string();
        Ok(Attachment {
            name,
            mimetype,
            s3key: String::new(),
            path: Some(path.to_path_buf()),
            tool_slug: tool_slug.to_string(),
        })
    }

    /// Composio-path half of the attachment flow: upload the file behind
    /// `att` into Composio's object store unless that already happened.
    async fn ensure_uploaded(&self, att: &Attachment) -> Result<Attachment, GmailError> {
        use md5::{Digest, Md5};

        if !att.s3key.is_empty() {
            return Ok(att.clone());
        }
        let path = att.path.as_deref().ok_or_else(|| {
            GmailError::Invalid(format!("attachment {} has neither an upload key nor a source path", att.name))
        })?;
        let tool_slug = att.tool_slug.as_str();
        let bytes = std::fs::read(path).map_err(|e| {
            GmailError::Decode(format!("read attachment {}: {e}", path.display()))
        })?;
        let name = att.name.clone();
        let mimetype = att.mimetype.clone();
        let md5_hex = format!("{:x}", Md5::digest(&bytes));

        let url = format!("{}/api/v3/files/upload/request", self.base_url);
        let req = serde_json::json!({
            "toolkit_slug": "gmail",
            "tool_slug": tool_slug,
            "tool_input_field": "attachment",
            "filename": name,
            "mimetype": mimetype,
            "md5": md5_hex,
        });
        let resp = self
            .http
            .post(&url)
            .header("x-api-key", &self.api_key)
            .json(&req)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GmailError::Composio {
                message: format!("files/upload/request → {status}: {text}"),
            });
        }
        let v: serde_json::Value = resp.json().await?;
        let key = v
            .get("key")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                GmailError::Decode(format!(
                    "no key in upload response: {}",
                    serde_json::to_string(&v).unwrap_or_default()
                ))
            })?
            .to_string();
        if let Some(put_url) = v.get("new_presigned_url").and_then(serde_json::Value::as_str) {
            let put = self
                .http
                .put(put_url)
                .header("content-type", &mimetype)
                .body(bytes)
                .send()
                .await?;
            if !put.status().is_success() {
                let s = put.status();
                let t = put.text().await.unwrap_or_default();
                return Err(GmailError::Composio {
                    message: format!("attachment upload PUT → {s}: {t}"),
                });
            }
        }
        Ok(Attachment {
            name,
            mimetype,
            s3key: key,
            path: att.path.clone(),
            tool_slug: att.tool_slug.clone(),
        })
    }

    /// `create_draft` with zero or more uploaded attachments (#417) and
    /// optional cc/bcc lists (#439). Inherent (not on the `GmailApi` trait)
    /// so test fakes and the triage channel — which never attach or cc —
    /// stay untouched.
    ///
    /// `to` may carry SEVERAL addresses (`a@x.example.com, b@y.example.com`, display names
    /// allowed). Composio's `GMAIL_CREATE_EMAIL_DRAFT` takes exactly one
    /// `recipient_email` string plus an `extra_recipients` array — a
    /// comma-joined string is rejected as "Invalid email format" (#439) —
    /// so the split lives HERE rather than at each caller: the Revise
    /// redraft path round-trips the joined list through `emails.from` and
    /// must keep everyone on it.
    pub async fn create_draft_with_attachment(
        &self,
        entity_id: &str,
        to: &str,
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
        attachments: &[Attachment],
        cc: &[String],
        bcc: &[String],
    ) -> Result<String, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            let local = attachments
                .iter()
                .map(local_attachment)
                .collect::<Result<Vec<_>, _>>()?;
            return g
                .create_draft(
                    &email,
                    crate::google::DraftSpec {
                        to,
                        cc,
                        bcc,
                        subject,
                        body,
                        thread_id,
                        attachments: &local,
                        compose_key: None,
                    },
                )
                .await;
        }
        let recipients = split_recipients(to);
        let (first, rest) = recipients
            .split_first()
            .ok_or_else(|| GmailError::Invalid(format!("no recipient address in {to:?}")))?;
        let mut args = serde_json::json!({
            "recipient_email": first,
            "subject": subject,
            "body": crate::draft_body::plaintext(body),
            "is_html": false,
        });
        if !rest.is_empty() {
            args["extra_recipients"] = serde_json::json!(rest);
        }
        let cc: Vec<String> = cc.iter().flat_map(|s| split_recipients(s)).collect();
        if !cc.is_empty() {
            args["cc"] = serde_json::json!(cc);
        }
        let bcc: Vec<String> = bcc.iter().flat_map(|s| split_recipients(s)).collect();
        if !bcc.is_empty() {
            args["bcc"] = serde_json::json!(bcc);
        }
        if let Some(t) = thread_id {
            args["thread_id"] = serde_json::Value::String(t.to_string());
        }
        if attachments.len() > 1 {
            // GMAIL_CREATE_EMAIL_DRAFT's `attachment` argument is a single
            // object; dropping the rest silently would send less than asked.
            return Err(GmailError::Invalid(format!(
                "{} attachments requested, but a Composio-connected mailbox can carry only one; \
                 connect this mailbox through the direct Google client (#1584) to send several",
                attachments.len()
            )));
        }
        if let Some(att) = attachments.first() {
            let att = self.ensure_uploaded(att).await?;
            args["attachment"] = serde_json::json!({
                "name": att.name,
                "mimetype": att.mimetype,
                "s3key": att.s3key,
            });
        }
        let v = self.execute("GMAIL_CREATE_EMAIL_DRAFT", entity_id, args).await?;
        const DRAFT_ID_KEYS: &[&str] = &["draft_id", "draftId", "id"];
        if let Some(id) = find_string_field(&v, DRAFT_ID_KEYS) {
            return Ok(id);
        }
        Err(GmailError::Decode(format!(
            "missing draft id in response: {}",
            serde_json::to_string(&v).unwrap_or_default()
        )))
    }

    /// `update_draft` (create replacement + delete old) with an optional
    /// attachment (#417) and cc/bcc lists (#439) for the replacement.
    /// Mirrors the trait default; returns the NEW draft id.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_draft_with_attachment(
        &self,
        entity_id: &str,
        draft_id: &str,
        to: &str,
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
        attachments: &[Attachment],
        cc: &[String],
        bcc: &[String],
    ) -> Result<String, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            let local = attachments
                .iter()
                .map(local_attachment)
                .collect::<Result<Vec<_>, _>>()?;
            return g
                .update_draft(
                    &email,
                    draft_id,
                    crate::google::DraftSpec {
                        to,
                        cc,
                        bcc,
                        subject,
                        body,
                        thread_id,
                        attachments: &local,
                        compose_key: None,
                    },
                )
                .await;
        }
        let new_id = self
            .create_draft_with_attachment(
                entity_id, to, subject, body, thread_id, attachments, cc, bcc,
            )
            .await?;
        if let Err(e) = self.delete_draft(entity_id, draft_id).await {
            tracing::warn!(
                old_draft_id = draft_id,
                new_draft_id = %new_id,
                "update_draft: new draft created but old draft not deleted: {e}"
            );
        }
        Ok(new_id)
    }

    /// The subject a message on this thread will actually be sent under
    /// (#651).
    ///
    /// Gmail sends a threaded message under the thread's ORIGINAL subject and
    /// discards the one supplied alongside `thread_id`, so this — not any
    /// subject that happens to appear later in the thread — is what a compose
    /// must agree with. `max = 0` skips the trim in `fetch_thread_messages`,
    /// keeping the whole thread; [`thread_subject`] then picks the original
    /// out of it without trusting the order Composio returned, or reports
    /// [`ThreadSubject::Undetermined`] when the payload cannot say.
    pub async fn fetch_thread_subject(
        &self,
        entity_id: &str,
        thread_id: &str,
    ) -> Result<ThreadSubject, GmailError> {
        let messages = self.fetch_thread_messages(entity_id, thread_id, 0).await?;
        Ok(thread_subject(&messages))
    }

    /// Shared paginated fetch for `GMAIL_FETCH_EMAILS`. Walks pages up to
    /// `max_total` messages (in `PAGE_SIZE` chunks), deduping by `message_id`
    /// and guarding against a non-advancing pagination cursor.
    ///
    /// Composio has been observed to echo the SAME `next_page_token` (or repeat
    /// the first message) across pages; without dedup + a token-advance guard
    /// the loop happily re-appends one message until it fills `max_total`,
    /// producing N identical rows (#331). We therefore keep a `seen` set and
    /// only collect new ids, and stop when there is no next token, the token
    /// did not change, or a non-empty page contributed zero new messages.
    ///
    /// `max_pages` caps the walk (10 for interactive search, 25 for the tone
    /// backfill); `sleep_between_pages`, when set, adds an inter-page delay to
    /// stay under Composio's observed ~5 req/s ceiling.
    async fn fetch_paged(
        &self,
        entity_id: &str,
        query: &str,
        max_total: u32,
        max_pages: u32,
        sleep_between_pages: Option<Duration>,
    ) -> Result<Vec<Email>, GmailError> {
        let hits = self
            .fetch_paged_hits(entity_id, query, max_total, max_pages, sleep_between_pages)
            .await?;
        Ok(hits.into_iter().map(|h| h.email).collect())
    }

    /// [`GmailApi::fetch_with_query`] that keeps each message's Gmail labels
    /// (#2040), so `gmail search` can tell an unsent draft from a sent reply.
    pub async fn search_hits(
        &self,
        entity_id: &str,
        query: &str,
        max_total: u32,
    ) -> Result<Vec<SearchHit>, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.search_hits(&email, query, max_total).await;
        }
        self.fetch_paged_hits(entity_id, query, max_total, 10, None)
            .await
    }

    async fn fetch_paged_hits(
        &self,
        entity_id: &str,
        query: &str,
        max_total: u32,
        max_pages: u32,
        sleep_between_pages: Option<Duration>,
    ) -> Result<Vec<SearchHit>, GmailError> {
        const PAGE_SIZE: u32 = 20;

        let mut collected: Vec<SearchHit> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut page_token: Option<String> = None;

        for page in 0..max_pages {
            let want = (max_total as usize).saturating_sub(collected.len());
            if want == 0 {
                break;
            }
            let this_page = (want as u32).min(PAGE_SIZE);

            let mut args = serde_json::json!({
                "query": query,
                "max_results": this_page,
            });
            if let Some(tok) = &page_token {
                args["page_token"] = serde_json::Value::String(tok.clone());
            }

            let v = self.execute("GMAIL_FETCH_EMAILS", entity_id, args).await?;
            let parsed: FetchResp =
                serde_json::from_value(v).map_err(|e| GmailError::Decode(e.to_string()))?;

            let next_token = parsed.data.next_page_token.clone();
            let msgs = parsed.data.messages;
            let returned = msgs.len();

            let mut new_this_page = 0usize;
            for mut m in msgs {
                let labels = std::mem::take(&mut m.label_ids);
                if let Some(email) = m.into_email(entity_id) {
                    // Dedup by message id: a repeated message never gets added
                    // twice, no matter how many times Composio re-serves it.
                    if seen.insert(email.message_id.clone()) {
                        collected.push(SearchHit { email, labels });
                        new_this_page += 1;
                        if collected.len() >= max_total as usize {
                            break;
                        }
                    }
                }
            }

            if collected.len() >= max_total as usize {
                break;
            }
            // No further pages.
            if next_token.is_none() {
                break;
            }
            // Cursor did not advance — Composio is re-serving the same page;
            // continuing would loop until we hit `max_pages` for nothing.
            if next_token == page_token {
                break;
            }
            // A non-empty page that yielded zero new messages means results are
            // repeating behind a churning token; stop rather than spin.
            if returned > 0 && new_this_page == 0 {
                break;
            }
            page_token = next_token;

            if let Some(delay) = sleep_between_pages {
                if page + 1 < max_pages {
                    tokio::time::sleep(delay).await;
                }
            }
        }

        // Cheap invariant: never return more than asked for.
        collected.truncate(max_total as usize);
        Ok(collected)
    }
}

/// Slack subtracted from the inbound cursor before it becomes a Gmail
/// `after:` bound. Gmail matches `after:` against the message's internal
/// date, which can trail our wall-clock by delivery latency, and the cursor
/// itself is stamped *after* the fetch returns; an hour covers both with
/// margin while keeping each tick's page count proportional to one hour of
/// mail rather than the whole unread backlog.
pub(crate) const UNREAD_CURSOR_SLACK_MS: i64 = 60 * 60 * 1000;

/// Build the inbound poll query. `after:` accepts epoch *seconds*, which is
/// second-granular (unlike the `YYYY/MM/DD` form the sent-mail observer uses).
pub(crate) fn unread_query(since_ms: Option<i64>) -> String {
    match since_ms {
        Some(ms) => {
            let secs = (ms - UNREAD_CURSOR_SLACK_MS).max(0) / 1000;
            format!("is:unread after:{secs}")
        }
        None => "is:unread".to_string(),
    }
}

fn is_transient_reqwest(e: &reqwest::Error) -> bool {
    e.is_timeout() || e.is_connect() || e.is_request()
}

/// An uploaded Composio attachment, ready to pass to the Gmail draft/send
/// tools as their `attachment` argument (#417).
#[derive(Debug, Clone)]
pub struct Attachment {
    pub name: String,
    pub mimetype: String,
    /// Composio object key. Empty until [`ComposioClient::ensure_uploaded`]
    /// runs — the upload is deferred to draft time so a Google-connected
    /// mailbox (#1573), which sends the bytes inline, never touches
    /// Composio's object store.
    pub s3key: String,
    /// Local source file, read at draft time.
    pub path: Option<std::path::PathBuf>,
    /// Composio tool the upload is bound to (`GMAIL_CREATE_EMAIL_DRAFT`).
    pub tool_slug: String,
}

/// The inline form of a staged attachment for the direct Google client.
fn local_attachment(att: &Attachment) -> Result<crate::google::LocalAttachment, GmailError> {
    let path = att.path.as_deref().ok_or_else(|| {
        GmailError::Invalid(format!(
            "attachment {} was staged for Composio only and has no local source to send through Google",
            att.name
        ))
    })?;
    let mut local = crate::google::LocalAttachment::read(path)?;
    local.name = att.name.clone();
    local.mimetype = att.mimetype.clone();
    Ok(local)
}

/// Best-effort mimetype from the filename extension. Composio requires one
/// for the presigned upload; unknown extensions fall back to octet-stream
/// (Gmail still attaches them fine).
pub fn guess_mimetype(filename: &str) -> &'static str {
    let ext = filename.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "txt" | "text" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Extract the bare email address from an RFC 5322 header-style string.
/// `Name <x@y.example.com>` → `x@y.example.com`. Already-bare addresses pass through.
pub fn extract_bare_email(raw: &str) -> String {
    if let (Some(open), Some(close)) = (raw.find('<'), raw.rfind('>')) {
        if open < close {
            return raw[open + 1..close].trim().to_string();
        }
    }
    raw.trim().to_string()
}

/// Split an RFC 5322-style recipient list into raw entries, display names
/// intact (`"Doe, John" <j@example.com>` stays one entry). Commas inside
/// double quotes or angle brackets don't split.
pub fn split_recipient_entries(raw: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut in_angle = false;
    for c in raw.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            '<' if !in_quotes => {
                in_angle = true;
                cur.push(c);
            }
            '>' if !in_quotes => {
                in_angle = false;
                cur.push(c);
            }
            ',' if !in_quotes && !in_angle => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    parts.push(cur);
    parts
}

/// Split an RFC 5322-style recipient list into bare addresses (#439). Each
/// entry from [`split_recipient_entries`] is reduced via [`extract_bare_email`]
/// and empty parts are dropped.
pub fn split_recipients(raw: &str) -> Vec<String> {
    split_recipient_entries(raw)
        .iter()
        .map(|p| extract_bare_email(p))
        .filter(|p| !p.is_empty())
        .collect()
}

/// Canonical form of a subject for comparison (#651). Strips leading `Re:`
/// prefixes — mail clients stack them, and a reply is sent under the subject
/// it replies to — then folds case and collapses whitespace runs. The colon
/// is required, so "Regarding x" keeps its first word.
///
/// `Fwd:`/`Fw:` are deliberately NOT stripped. A forward is a different
/// subject line, and Gmail would still send it under the thread's own
/// subject, so `--subject "Fwd: X"` on a thread titled "X" is precisely the
/// header/intent mismatch this comparison exists to catch.
pub fn normalize_subject(raw: &str) -> String {
    const REPLY: &str = "re:";
    let mut rest = raw.trim();
    while rest
        .get(..REPLY.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(REPLY))
    {
        rest = rest[REPLY.len()..].trim_start();
    }
    rest.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// What Gmail will send a threaded message under (#651).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadSubject {
    /// The thread's original subject — the header recipients will see.
    Original(String),
    /// The thread carries more than one subject and the provider gave us no
    /// timestamps to order them by, so which one Gmail will use is unknowable
    /// from this payload.
    Undetermined,
    /// No message on the thread carries a subject: nothing to compare.
    Missing,
}

/// Which subject a threaded message goes out under: the one on the thread's
/// OLDEST message, decided from each message's own timestamp rather than the
/// order Composio returned them in.
///
/// `GMAIL_FETCH_MESSAGE_BY_THREAD_ID` documents no ordering guarantee, and we
/// have seen Composio reshuffle and re-serve pages before (#331), so a
/// newest-first payload must not let a subject someone introduced mid-thread
/// pass for the original. Where the thread carries a single subject the order
/// cannot change the answer; where it carries several and any of them is
/// undated we refuse to guess ([`ThreadSubject::Undetermined`]) rather than
/// verify a compose against a subject that may not be the one sent. Blank
/// subjects are ignored: Gmail threads under the first real one.
fn thread_subject(messages: &[Email]) -> ThreadSubject {
    let titled: Vec<&Email> = messages
        .iter()
        .filter(|m| !m.subject.trim().is_empty())
        .collect();
    let Some(first) = titled.first().copied() else {
        return ThreadSubject::Missing;
    };
    let renamed = titled
        .iter()
        .any(|m| normalize_subject(&m.subject) != normalize_subject(&first.subject));
    if renamed && titled.iter().any(|m| parse_rfc2822_or_ms(&m.date) == 0) {
        return ThreadSubject::Undetermined;
    }
    let oldest = titled
        .iter()
        .min_by_key(|m| match parse_rfc2822_or_ms(&m.date) {
            0 => i64::MAX,
            ms => ms,
        })
        .copied()
        .unwrap_or(first);
    ThreadSubject::Original(oldest.subject.clone())
}

// ----- #2388: compose identity, its key, and draft reconciliation ----------

/// The MIME header a queued compose stamps its idempotency key into, so a
/// retried attempt recognises the draft it already created.
pub const COMPOSE_KEY_HEADER: &str = "X-AugmentAgent-Compose-Key";

/// How many candidate drafts a lookup considers — the walk is per-draft on
/// the Google transport.
pub(crate) const MAX_DRAFT_CANDIDATES: usize = 10;

/// Everything that decides whether two queued compose attempts are the same
/// draft (#2388).
#[derive(Debug, Clone, Copy)]
pub struct ComposeIdentity<'a> {
    pub entity_id: &'a str,
    /// The thread the compose replies on; `None` for a fresh compose.
    pub thread_id: Option<&'a str>,
    pub to: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
}

/// `sha256(entity, thread?, recipients, subject, sha256(body))`, hex — the
/// value a queued compose puts in [`COMPOSE_KEY_HEADER`]. The body rides in
/// as its own digest, so the key never carries draft text into a MIME header
/// or a log line; fields are length-prefixed and an absent thread gets its
/// own tag, so no two identities collide by concatenation; recipients and
/// subject are normalised, so the same compose re-queued from differently
/// formatted headers keys the same.
pub fn compose_key(identity: &ComposeIdentity<'_>) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    hash_field(&mut h, identity.entity_id.trim());
    if let Some(thread) = compose_thread(identity) {
        h.update([1u8]);
        hash_field(&mut h, thread);
    } else {
        h.update([0u8]);
    }
    hash_field(&mut h, &compose_recipients(identity.to).join(","));
    hash_field(&mut h, &normalize_subject(identity.subject));
    let body = Sha256::digest(crate::draft_body::plaintext(identity.body).as_bytes());
    hash_field(&mut h, &hex::encode(body));
    hex::encode(h.finalize())
}

fn hash_field(h: &mut sha2::Sha256, value: &str) {
    use sha2::Digest;
    h.update((value.len() as u64).to_be_bytes());
    h.update(value.as_bytes());
}

/// The identity's thread, or `None` when it names none — a blank thread id
/// is no thread, not a thread called "".
fn compose_thread<'a>(identity: &ComposeIdentity<'a>) -> Option<&'a str> {
    identity.thread_id.map(str::trim).filter(|t| !t.is_empty())
}

/// Recipients in the form two equivalent compose attempts agree on: bare
/// addresses, lower-cased, sorted and de-duplicated.
fn compose_recipients(to: &str) -> Vec<String> {
    let mut addrs: Vec<String> = split_recipients(to).iter().map(|a| a.to_lowercase()).collect();
    addrs.sort();
    addrs.dedup();
    addrs
}

/// The provider-side narrowing for a candidate search: `None` when the
/// identity names a thread, because neither transport can query drafts by
/// thread. A hint only — both transports re-check every candidate with
/// [`DraftCandidate::could_be`], so ignoring it stays correct, just slower.
pub(crate) fn compose_candidate_query(identity: &ComposeIdentity<'_>) -> Option<String> {
    if compose_thread(identity).is_some() {
        return None;
    }
    let mut terms: Vec<String> = compose_recipients(identity.to).iter().map(|a| format!("to:{a}")).collect();
    let subject = normalize_subject(identity.subject);
    if !subject.is_empty() {
        terms.push(format!("subject:\"{}\"", subject.replace('"', "")));
    }
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// A draft a compose-key lookup is considering adopting (#2388).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftCandidate {
    pub draft_id: String,
    /// The thread the draft replies on; `None` for a standalone draft (Gmail
    /// gives those a thread of their own, `threadId` == message id).
    pub thread_id: Option<String>,
    /// `To` and `Subject` as the provider returned them.
    pub to: String,
    pub subject: String,
    /// The [`COMPOSE_KEY_HEADER`] value the draft carries, when it has one.
    pub compose_key: Option<String>,
}

impl DraftCandidate {
    /// Whether this draft is worth reading the compose key of: it sits on the
    /// identity's thread, or — for a compose with no thread — goes to the same
    /// recipients under the same subject. Narrowing only; adoption needs the
    /// exact key, because a draft matching on subject and recipients may well
    /// be one the owner typed.
    pub fn could_be(&self, identity: &ComposeIdentity<'_>) -> bool {
        match compose_thread(identity) {
            Some(thread) => self.thread_id.as_deref() == Some(thread),
            None => {
                compose_recipients(&self.to) == compose_recipients(identity.to) && normalize_subject(&self.subject) == normalize_subject(identity.subject)
            }
        }
    }
}

/// What a compose-key lookup found in the mailbox (#2388).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftReconciliation {
    /// No draft carries this compose key: the attempt may create one.
    Absent,
    /// Exactly one draft carries it: adopt it instead of drafting a second
    /// copy of the same compose.
    Adopted(DraftCandidate),
    /// Several drafts carry it — retrying cannot make the mailbox
    /// unambiguous, so the attempt stops and a human picks.
    Ambiguous(Vec<DraftCandidate>),
    /// The mailbox could not be searched, so whether a draft already exists
    /// is unknown: creating one risks the duplicate the key exists to stop.
    LookupFailed(String),
}

/// One `GMAIL_LIST_DRAFTS` / `drafts.get` entry as a [`DraftCandidate`], or
/// `None` when it carries no draft id to adopt. The message decodes through
/// [`FetchMessage`], which already reads `payload.headers` case-insensitively
/// and degrades leniently on Composio response drift.
pub(crate) fn draft_candidate(draft: &serde_json::Value) -> Option<DraftCandidate> {
    let draft_id = draft.get("id").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())?.to_string();
    let message: FetchMessage = draft.get("message").cloned().and_then(|m| serde_json::from_value(m).ok()).unwrap_or_default();
    let header = |name: &str, top: &Option<String>| message.header(name).or_else(|| top.clone()).unwrap_or_default();
    Some(DraftCandidate {
        draft_id,
        // A standalone draft's thread is its own message: treat it as no
        // thread, the way `get_draft_thread_id` does.
        thread_id: match (&message.message_id, &message.thread_id) {
            (Some(m), Some(t)) if m != t => Some(t.clone()),
            _ => None,
        },
        to: header("To", &message.to),
        subject: header("Subject", &message.subject),
        compose_key: message.header(COMPOSE_KEY_HEADER),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_bare_strips_display_name() {
        assert_eq!(extract_bare_email("Name <x@y.example.com>"), "x@y.example.com");
        assert_eq!(extract_bare_email("\"Quoted Name\" <x@y.example.com>"), "x@y.example.com");
    }

    #[test]
    fn extract_bare_passes_through_simple() {
        assert_eq!(extract_bare_email("x@y.example.com"), "x@y.example.com");
        assert_eq!(extract_bare_email("  x@y.example.com  "), "x@y.example.com");
    }

    #[test]
    fn extract_bare_handles_plus_addressing() {
        assert_eq!(
            extract_bare_email("User <user+tag@example.com>"),
            "user+tag@example.com"
        );
    }

    // ---- #439: multi-recipient splitting ----

    #[test]
    fn split_recipients_comma_list() {
        assert_eq!(
            split_recipients("nayra@example.com,bo@example.com"),
            vec!["nayra@example.com", "bo@example.com"]
        );
        // The space-after-comma variant from the second failure log.
        assert_eq!(
            split_recipients("nayra@example.com, bo@example.com"),
            vec!["nayra@example.com", "bo@example.com"]
        );
    }

    #[test]
    fn split_recipients_single_passthrough() {
        assert_eq!(split_recipients("x@y.example.com"), vec!["x@y.example.com"]);
        assert_eq!(split_recipients("Name <x@y.example.com>"), vec!["x@y.example.com"]);
    }

    #[test]
    fn split_recipients_display_names_with_quoted_comma() {
        assert_eq!(
            split_recipients(r#""Doe, John" <j@x.example.com>, Jane <jane@y.example.com>"#),
            vec!["j@x.example.com", "jane@y.example.com"]
        );
    }

    #[test]
    fn split_recipients_drops_empty_parts() {
        assert_eq!(split_recipients("a@x.example.com,, b@y.example.com,"), vec!["a@x.example.com", "b@y.example.com"]);
        assert!(split_recipients("").is_empty());
        assert!(split_recipients(" , ").is_empty());
    }

    // ---- #651: subject comparison across a thread ----

    #[test]
    fn normalize_subject_strips_stacked_reply_prefixes() {
        assert_eq!(normalize_subject("RE:  Re: Hello  world"), "hello world");
        assert_eq!(normalize_subject("  Hello world  "), "hello world");
    }

    // A forward is a different subject line, not a prefix to fold away: a
    // thread titled "X" does not send "Fwd: X" (#651).
    #[test]
    fn normalize_subject_keeps_forward_prefixes() {
        assert_ne!(
            normalize_subject("Fwd: Ground Floor?"),
            normalize_subject("Ground Floor?")
        );
        assert_ne!(
            normalize_subject("Fw: Ground Floor?"),
            normalize_subject("Ground Floor?")
        );
        // ...but replying to a forwarded thread still matches it.
        assert_eq!(
            normalize_subject("Re: Fwd: Ground Floor?"),
            normalize_subject("Fwd: Ground Floor?")
        );
    }

    #[test]
    fn normalize_subject_keeps_words_that_merely_start_with_re() {
        assert_eq!(normalize_subject("Regarding x"), "regarding x");
        assert_eq!(normalize_subject("Reply to this"), "reply to this");
    }

    #[test]
    fn unread_query_bounds_by_cursor_with_slack() {
        assert_eq!(unread_query(None), "is:unread");
        // 2026-10-24T14:00:00Z = 1_792_850_400_000 ms; minus one hour of
        // slack and converted to whole seconds.
        let q = unread_query(Some(1_792_850_400_000));
        assert_eq!(q, "is:unread after:1792846800");
        // A cursor inside the slack window clamps at the epoch, never negative.
        assert_eq!(unread_query(Some(1_000)), "is:unread after:0");
    }

    #[test]
    fn parses_composio_rate_limit_retry_timestamp() {
        assert_eq!(
            parse_rate_limit_retry_after(
                "User-rate limit exceeded. Retry after 2099-01-01T00:00:00Z"
            ),
            Some((4_070_908_800_000, "2099-01-01T00:00:00Z".to_string()))
        );
        assert!(parse_rate_limit_retry_after("invalid credentials").is_none());
    }

    // ---- #1486: throttle classification is action-agnostic ----

    #[test]
    fn rate_limit_classifier_matches_throttles_and_spares_other_errors() {
        // The draft path's live symptom, plus the wordings Gmail/Composio use.
        for throttle in [
            "Failed to fetch user profile: 429",
            "User-rate limit exceeded. Retry after 2099-01-01T00:00:00Z",
            "rateLimitExceeded",
            "userRateLimitExceeded",
            "Quota exceeded for quota metric 'Queries'",
            "429 Too Many Requests",
        ] {
            assert!(looks_like_rate_limit(throttle), "should be a throttle: {throttle:?}");
        }
        // Auth / not-found / validation envelopes must NOT read as throttles,
        // or they'd be retried and mislabelled (#164, delete/send tests).
        for other in [
            "Requested entity was not found.",
            "Invalid delete request",
            "Invalid API key: ak_637S7*",
            "internal error 14295",
            "draft 4290 not found",
        ] {
            assert!(!looks_like_rate_limit(other), "should NOT be a throttle: {other:?}");
        }
    }

    #[test]
    fn mentions_status_429_requires_a_standalone_token() {
        assert!(mentions_status_429("profile: 429"));
        assert!(mentions_status_429("429"));
        assert!(mentions_status_429("(429)"));
        // Embedded in a longer number — not a status code.
        assert!(!mentions_status_429("14295"));
        assert!(!mentions_status_429("4290"));
        assert!(!mentions_status_429("no code here"));
    }

    #[test]
    fn parse_rate_limit_retry_after_reads_delta_seconds() {
        let before = wallclock_ms();
        let (ms, raw) = parse_rate_limit_retry_after("rate limit exceeded, retry after 30")
            .expect("a bare delta-seconds boundary must parse");
        let after = wallclock_ms();
        assert_eq!(raw, "30");
        assert!(
            (before + 30_000..=after + 30_000).contains(&ms),
            "delta-seconds boundary off: {ms} not in [{}, {}]",
            before + 30_000,
            after + 30_000
        );
    }

    #[test]
    fn retry_after_overflow_is_ignored() {
        assert!(parse_rate_limit_retry_after("retry after 9223372036854775807").is_none());
    }

    // The draft-creation path is exactly what #1486 is about: Composio returns
    // the upstream throttle in an HTTP 200 `successful:false` envelope, which
    // never reached the HTTP-429 backoff. A transient throttle must now be
    // retried, not lost on the first refusal.
    #[tokio::test]
    async fn create_draft_retries_envelope_throttle_then_succeeds() {
        let throttle = r#"{"successful":false,"error":"Failed to fetch user profile: 429","log_id":"lg1"}"#;
        let success = r#"{"successful":true,"data":{"response_data":{"id":"r-draft-1"}}}"#;
        let addr = spawn_sequence_http(vec![(200, throttle), (200, success)]).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let id = client
            .create_draft("entity-x", "to@example.com", "subj", "body", None)
            .await
            .expect("an envelope throttle must be retried, not surfaced on the first refusal");
        assert_eq!(id, "r-draft-1");
    }

    // The asymmetry the issue calls out: the search path reports a retry-after,
    // the draft path did not. A persistent throttle on the draft path must now
    // surface the SAME typed RateLimited carrying the provider's boundary.
    #[tokio::test]
    async fn create_draft_surfaces_retry_after_from_envelope_like_search() {
        let body = r#"{"successful":false,"error":"User-rate limit exceeded. Retry after 2099-01-01T00:00:00Z","log_id":"lg2"}"#;
        let addr = spawn_repeating_http(200, body, "").await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let err = client
            .create_draft("entity-x", "to@example.com", "subj", "body", None)
            .await
            .expect_err("a persistent throttle must surface after the retries");
        assert!(
            matches!(&err, GmailError::RateLimited { retry_after_ms, .. } if *retry_after_ms == 4_070_908_800_000),
            "draft path must raise RateLimited with the provider boundary, got: {err}"
        );
        let display = format!("{err}");
        assert!(
            display.contains("2099-01-01T00:00:00Z"),
            "the retry-after must ride the draft-path error the way the search path's does: {display}"
        );
    }

    // The exact live symptom — a bare "… 429" that names no boundary — is now a
    // throttle, and the caller is handed a default retry-after window to act on
    // rather than an opaque Composio error.
    #[tokio::test]
    async fn create_draft_classifies_bare_429_profile_message() {
        let body = r#"{"successful":false,"error":"Failed to fetch user profile: 429","log_id":"lg3"}"#;
        let addr = spawn_repeating_http(200, body, "").await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let before = wallclock_ms();
        let err = client
            .create_draft("entity-x", "to@example.com", "subj", "body", None)
            .await
            .expect_err("a bare 429 is a throttle, not a generic error");
        match err {
            GmailError::RateLimited { retry_after_ms, retry_after, log_id } => {
                assert_eq!(log_id, "lg3");
                assert!(
                    retry_after_ms >= before + DEFAULT_ENVELOPE_RATE_LIMIT_MS,
                    "an unspecified boundary must fall back to the default window: {retry_after_ms}"
                );
                assert!(!retry_after.is_empty(), "a retry-after string must be surfaced");
            }
            other => panic!("expected RateLimited, got: {other}"),
        }
    }

    // ---- #629: To/Cc recovery from the fetch payload ----
    //
    // Composio returns the full To list top-level and the Cc only inside
    // `payload.headers` (probed live 2026-08-17; the header name has been
    // seen as both `Cc` and `CC`). Reply-all depends on both landing on
    // `Email`.

    #[test]
    fn fetch_message_maps_top_level_to_and_cc_header() {
        let v = serde_json::json!({
            "messageId": "m1",
            "threadId": "t1",
            "sender": "a@example.com",
            "messageText": "hi",
            "messageTimestamp": "2026-08-17T00:00:00Z",
            "to": "Ann <ann@example.com>, bo@example.com",
            "payload": {"headers": [
                {"name": "Subject", "value": "irrelevant"},
                {"name": "CC", "value": "\"cee@example.com\" <cee@example.com>, Dee <dee@example.com>"}
            ]}
        });
        let m: super::FetchMessage = serde_json::from_value(v).unwrap();
        let e = m.into_email("acct").unwrap();
        assert_eq!(e.to, "Ann <ann@example.com>, bo@example.com");
        assert_eq!(
            e.cc,
            "\"cee@example.com\" <cee@example.com>, Dee <dee@example.com>"
        );
    }

    #[test]
    fn fetch_message_falls_back_to_the_to_header_and_tolerates_absent_payload() {
        // No top-level `to` → dig it out of the raw headers.
        let v = serde_json::json!({
            "messageId": "m2",
            "sender": "a@example.com",
            "payload": {"headers": [{"name": "To", "value": "b@example.com"}]}
        });
        let m: super::FetchMessage = serde_json::from_value(v).unwrap();
        let e = m.into_email("acct").unwrap();
        assert_eq!(e.to, "b@example.com");
        assert_eq!(e.cc, "");

        // No payload at all (some Composio responses omit it) → empty, not
        // a decode failure.
        let v = serde_json::json!({"messageId": "m3", "sender": "a@example.com"});
        let m: super::FetchMessage = serde_json::from_value(v).unwrap();
        let e = m.into_email("acct").unwrap();
        assert_eq!(e.to, "");
        assert_eq!(e.cc, "");
    }

    #[test]
    fn fetch_message_survives_a_shape_shifted_payload() {
        // #331 lesson: Composio fields drift shape between builds. A payload
        // that is a string / number / oddly-typed headers list must degrade
        // to "no cc", never abort the decode (which would drop every email
        // in the page).
        for bad_payload in [
            serde_json::json!("not an object"),
            serde_json::json!(42),
            serde_json::json!({"headers": "nope"}),
            serde_json::json!({"headers": [{"name": 5}]}),
            serde_json::Value::Null,
        ] {
            let v = serde_json::json!({
                "messageId": "m4",
                "sender": "a@example.com",
                "to": "b@example.com",
                "payload": bad_payload,
            });
            let m: super::FetchMessage =
                serde_json::from_value(v).expect("lenient payload must not fail decode");
            let e = m.into_email("acct").unwrap();
            assert_eq!(e.to, "b@example.com");
            assert_eq!(e.cc, "");
        }
    }

    // #811: an attachment-only email (empty body, one PDF) drafted as "there is
    // no attachment" because nothing in the fetch decode looked at attachment
    // metadata. Composio's own `attachmentList` is the primary signal; the raw
    // `Content-Type: multipart/mixed` header is the fallback for builds that
    // omit it.

    // ---- #937: attachment enumeration + download plumbing ----

    #[test]
    fn attachments_from_fetch_parses_the_live_composio_shape() {
        // Probed live 2026-09-02 against GMAIL_FETCH_MESSAGE_BY_MESSAGE_ID
        // format=full: entries carry attachmentId / filename / mimeType.
        let v = serde_json::json!({
            "successful": true,
            "data": {
                "messageId": "1a05eed77b9f2074",
                "attachmentList": [
                    {"attachmentId": "ANGjdJ_abc", "filename": "PCT REPORTS .pdf", "mimeType": "application/pdf"},
                    {"attachment_id": "second", "filename": "notes.docx"}
                ]
            }
        });
        let metas = super::attachments_from_fetch(&v);
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].attachment_id.as_deref(), Some("ANGjdJ_abc"));
        assert_eq!(metas[0].filename.as_deref(), Some("PCT REPORTS .pdf"));
        assert_eq!(metas[0].mime_type.as_deref(), Some("application/pdf"));
        assert_eq!(metas[0].label(), "PCT REPORTS .pdf (application/pdf)");
        // snake_case alias + missing mime degrade gracefully.
        assert_eq!(metas[1].attachment_id.as_deref(), Some("second"));
        assert_eq!(metas[1].label(), "notes.docx");
        // mime_type snake_case alias (CodeRabbit on #946).
        let v = serde_json::json!({"data": {"attachmentList": [
            {"attachmentId": "x", "filename": "a.pdf", "mime_type": "application/pdf"}
        ]}});
        assert_eq!(super::attachments_from_fetch(&v)[0].mime_type.as_deref(), Some("application/pdf"));
    }

    #[test]
    fn attachments_from_fetch_is_lenient_about_shape_drift() {
        // #331 lesson: never abort on a drifted list — degrade to empty.
        for bad in [
            serde_json::json!({"data": {"attachmentList": "nope"}}),
            serde_json::json!({"data": {"attachmentList": null}}),
            serde_json::json!({"data": {}}),
            serde_json::json!({"data": {"attachmentList": [42, "x"]}}),
            serde_json::json!("not an object"),
        ] {
            assert!(super::attachments_from_fetch(&bad).is_empty(), "{bad}");
        }
        // Mixed: bad entries are dropped, good ones kept.
        let v = serde_json::json!({"data": {"attachmentList": [
            {"attachmentId": "ok", "filename": "a.pdf"}, 7
        ]}});
        assert_eq!(super::attachments_from_fetch(&v).len(), 1);
    }

    #[test]
    fn pick_attachment_by_id_or_case_insensitive_name() {
        let metas = super::attachments_from_fetch(&serde_json::json!({"data": {"attachmentList": [
            {"attachmentId": "ID1", "filename": "PCT REPORTS .pdf", "mimeType": "application/pdf"},
            {"attachmentId": "ID2", "filename": "invoice.pdf", "mimeType": "application/pdf"},
            {"attachmentId": "ID3", "filename": "invoice.pdf", "mimeType": "application/pdf"}
        ]}}));
        // Exact id.
        let (idx, m) = super::pick_attachment(&metas, Some("ID2"), None).unwrap();
        assert_eq!((idx, m.attachment_id.as_deref()), (1, Some("ID2")));
        // Name: case-insensitive, whitespace-trimmed (the real filename has a
        // trailing space before the extension).
        let (idx, m) = super::pick_attachment(&metas, None, Some("pct reports .PDF")).unwrap();
        assert_eq!((idx, m.attachment_id.as_deref()), (0, Some("ID1")));
        let (idx, _) = super::pick_attachment(&metas, None, Some("  PCT REPORTS .pdf  ")).unwrap();
        assert_eq!(idx, 0);
        // Ambiguous name → error that says so.
        let err = super::pick_attachment(&metas, None, Some("invoice.pdf")).unwrap_err();
        assert!(err.to_string().contains("ambiguous"), "{err}");
        // Unknown id / name → error listing what IS there.
        let err = super::pick_attachment(&metas, Some("nope"), None).unwrap_err();
        assert!(err.to_string().contains("PCT REPORTS .pdf"), "{err}");
        let err = super::pick_attachment(&metas, None, Some("missing.pdf")).unwrap_err();
        assert!(err.to_string().contains("invoice.pdf"), "{err}");
        // CodeRabbit on #946: `gmail search` prints `name (mime)`; an agent
        // that pastes that whole string must still land on the file.
        let (idx, _) = super::pick_attachment(&metas, None, Some("PCT REPORTS .pdf (application/pdf)")).unwrap();
        assert_eq!(idx, 0);
        // …but a literal filename that happens to end in a parenthetical wins
        // over the stripped form.
        let paren = super::attachments_from_fetch(&serde_json::json!({"data": {"attachmentList": [
            {"attachmentId": "P1", "filename": "plan (final).pdf"},
            {"attachmentId": "P2", "filename": "plan"}
        ]}}));
        let (idx, _) = super::pick_attachment(&paren, None, Some("plan (final).pdf")).unwrap();
        assert_eq!(idx, 0);
        // Neither selector → error.
        assert!(super::pick_attachment(&metas, None, None).is_err());
        // Empty list → error.
        assert!(super::pick_attachment(&[], Some("ID1"), None).is_err());
    }

    #[test]
    fn parse_attachment_file_reads_data_file_from_get_attachment() {
        // Probed live 2026-09-02: GMAIL_GET_ATTACHMENT → data.file{name,mimetype,s3url}
        // where s3url is a presigned (Cloudflare R2) URL.
        let v = serde_json::json!({
            "successful": true,
            "data": {"file": {
                "name": "PCT REPORTS .pdf",
                "mimetype": "application/pdf",
                "s3url": "https://temp.example.r2.cloudflarestorage.com/x?sig=1"
            }}
        });
        let f = super::parse_attachment_file(&v).unwrap();
        assert_eq!(f.name, "PCT REPORTS .pdf");
        assert_eq!(f.mimetype, "application/pdf");
        assert!(f.s3url.starts_with("https://temp.example"));

        // No file / no s3url → decode error naming the field.
        let err = super::parse_attachment_file(&serde_json::json!({"data": {}})).unwrap_err();
        assert!(err.to_string().contains("s3url"), "{err}");
    }

    #[test]
    fn fetch_message_surfaces_attachment_metadata() {
        let v = serde_json::json!({
            "messageId": "m1",
            "sender": "matt@example.com",
            "subject": "Resume",
            "attachmentList": [
                {"filename": "resume.pdf", "mimeType": "application/pdf", "attachmentId": "x"}
            ]
        });
        let m: super::FetchMessage = serde_json::from_value(v).unwrap();
        let e = m.into_email("acct").unwrap();
        assert_eq!(e.attachments, vec!["resume.pdf (application/pdf)"]);
    }

    #[test]
    fn fetch_message_falls_back_to_the_multipart_mixed_header() {
        // No attachmentList, but the raw Content-Type says the message carries
        // a non-inline part — enough to stop the drafter asserting absence.
        let v = serde_json::json!({
            "messageId": "m2",
            "sender": "matt@example.com",
            "payload": {"headers": [
                {"name": "Content-Type", "value": "multipart/mixed; boundary=\"abc\""}
            ]}
        });
        let m: super::FetchMessage = serde_json::from_value(v).unwrap();
        let e = m.into_email("acct").unwrap();
        assert_eq!(e.attachments, vec!["(attachment — filename unavailable)"]);
    }

    #[test]
    fn fetch_message_reports_no_attachment_for_inline_and_plain_shapes() {
        // multipart/related and multipart/alternative are inline-image / HTML
        // shapes — claiming an attachment there would be a false positive.
        for content_type in [
            "multipart/related; boundary=\"x\"",
            "multipart/alternative; boundary=\"x\"",
            "text/plain; charset=UTF-8",
        ] {
            let v = serde_json::json!({
                "messageId": "m3",
                "sender": "a@example.com",
                "payload": {"headers": [{"name": "Content-Type", "value": content_type}]}
            });
            let m: super::FetchMessage = serde_json::from_value(v).unwrap();
            let e = m.into_email("acct").unwrap();
            assert!(
                e.attachments.is_empty(),
                "{content_type} must not claim an attachment"
            );
        }

        // No signal at all → empty, same as today.
        let v = serde_json::json!({"messageId": "m4", "sender": "a@example.com"});
        let m: super::FetchMessage = serde_json::from_value(v).unwrap();
        assert!(m.into_email("acct").unwrap().attachments.is_empty());
    }

    #[test]
    fn fetch_message_survives_a_shape_shifted_attachment_list() {
        // #331 lesson again: a drifted `attachmentList` must degrade to "no
        // attachments", never abort the decode of the whole page.
        for bad in [
            serde_json::json!("nope"),
            serde_json::json!(42),
            serde_json::json!([{"filename": 5}]),
            serde_json::Value::Null,
        ] {
            let v = serde_json::json!({
                "messageId": "m5",
                "sender": "a@example.com",
                "attachmentList": bad,
            });
            let m: super::FetchMessage =
                serde_json::from_value(v).expect("lenient attachment list must not fail decode");
            assert!(m.into_email("acct").unwrap().attachments.is_empty());
        }
    }

    #[test]
    fn fetch_message_labels_attachments_missing_a_filename_or_mime_type() {
        let v = serde_json::json!({
            "messageId": "m6",
            "sender": "a@example.com",
            "attachmentList": [
                {"mimeType": "application/pdf"},
                {"filename": "notes.txt"},
            ]
        });
        let m: super::FetchMessage = serde_json::from_value(v).unwrap();
        let e = m.into_email("acct").unwrap();
        assert_eq!(
            e.attachments,
            vec!["(attachment — filename unavailable)", "notes.txt"]
        );
    }

    // ---- #164: tool-error propagation ----
    //
    // Regression test for the bug where the reasoner narrated a fabricated
    // "harness permission prompt" instead of surfacing the actual upstream
    // 401 from Composio. The propagation path under test is:
    //   ComposioClient::execute (formats `{action} → {status}: {text}`)
    //     → GmailError::Composio { message }
    //     → Display impl ("composio: {message}")
    // Anything above this layer (the CLI, anyhow chain, the reasoner's
    // tool-output capture) forwards the Display string verbatim. As long
    // as the response body lands in that string, the model has the real
    // error in context and is given clear-prompt instructions not to
    // editorialize it (see schema/wiki-ask.md, skills/email-triage/SKILL.md).
    //
    // We mock Composio with a one-shot tokio TCP listener that replies 401
    // with the same JSON shape the real revoked-key incident produced, then
    // assert the resulting GmailError::Composio Display string contains
    // both "401" and "Invalid API key". No actual model call is needed —
    // this tests the tool-error formatting layer the model relies on.

    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Spawn a single-response HTTP/1.1 mock that returns `body` with `status`
    /// to the first POST it sees, then closes. Returns the bound address.
    async fn spawn_one_shot_http(status: u16, body: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Drain the request enough to know the client finished sending
            // headers. We only need the status line and headers; reqwest will
            // happily move on once the response is received.
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 {status} Unauthorized\r\nContent-Length: {len}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                len = body.len(),
                body = body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
        addr
    }

    /// A mock that replies with the SAME `body`/`status` to EVERY request it
    /// receives (each on a fresh `Connection: close` socket), so a paginated
    /// caller that keeps requesting sees the same page repeated — the Composio
    /// "stuck cursor" shape behind #331. `extra_headers` are appended verbatim
    /// (each must end in CRLF), which #1384 uses to send rate-limit headers.
    async fn spawn_repeating_http(
        status: u16,
        body: &'static str,
        extra_headers: &'static str,
    ) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Length: {len}\r\nContent-Type: application/json\r\n{extra_headers}Connection: close\r\n\r\n{body}",
                        len = body.len(),
                        body = body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        addr
    }

    /// A mock that serves `responses` in request order (one entry per request,
    /// each on a fresh `Connection: close` socket); once the list is exhausted
    /// every further request repeats the LAST entry. Drives the `execute` retry
    /// loop through a throttle-then-recover sequence (#1486).
    async fn spawn_sequence_http(responses: Vec<(u16, &'static str)>) -> SocketAddr {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let responses = Arc::new(responses);
        let seen = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let responses = Arc::clone(&responses);
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let idx = seen.fetch_add(1, Ordering::SeqCst).min(responses.len() - 1);
                    let (status, body) = responses[idx];
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Length: {len}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                        len = body.len(),
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        addr
    }

    /// One-shot mock that CAPTURES the request (headers + body) and sends it
    /// down the returned channel, so a test can assert on the exact JSON the
    /// client put on the wire (#439). Replies 200 with `body`.
    async fn spawn_capturing_http(
        body: &'static str,
    ) -> (SocketAddr, tokio::sync::oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Read until the headers are complete AND Content-Length bytes of
            // body have arrived — a single read can return a partial request.
            let mut raw: Vec<u8> = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let Ok(n) = socket.read(&mut buf).await else { break };
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some(header_end) = text.find("\r\n\r\n") {
                    let content_len = text
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(str::trim).map(str::to_string))
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    if raw.len() >= header_end + 4 + content_len {
                        break;
                    }
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&raw).into_owned());
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                len = body.len(),
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
        (addr, rx)
    }

    // ---- #439: multi-recipient / cc / bcc land as the array params Composio
    // actually accepts, not a comma-joined `recipient_email` string ----

    // ---- #2332: image attachments for the drafter ----

    #[test]
    fn draft_image_ext_takes_only_formats_the_models_open() {
        let meta = |name: Option<&str>, mime: Option<&str>| AttachmentMeta {
            filename: name.map(str::to_string),
            mime_type: mime.map(str::to_string),
            attachment_id: Some("A1".into()),
        };
        assert_eq!(draft_image_ext(&meta(Some("Plan.PNG"), Some("image/png"))).as_deref(), Some("png"));
        assert_eq!(draft_image_ext(&meta(Some("photo.jpeg"), None)).as_deref(), Some("jpeg"));
        assert_eq!(draft_image_ext(&meta(Some("scan.jpg"), Some("application/octet-stream"))).as_deref(), Some("jpg"));
        // No usable name: the type decides.
        assert_eq!(draft_image_ext(&meta(None, Some("image/webp"))).as_deref(), Some("webp"));
        assert_eq!(draft_image_ext(&meta(Some("noext"), Some("IMAGE/GIF; name=x"))).as_deref(), Some("gif"));
        // Not an image, an unsupported image, or a name that lies about its type.
        assert_eq!(draft_image_ext(&meta(Some("r.pdf"), Some("application/pdf"))), None);
        assert_eq!(draft_image_ext(&meta(Some("IMG_1.HEIC"), Some("image/heic"))), None);
        assert_eq!(draft_image_ext(&meta(Some("logo.svg"), Some("image/svg+xml"))), None);
        assert_eq!(draft_image_ext(&meta(Some("report.png"), Some("application/pdf"))), None);
        assert_eq!(draft_image_ext(&meta(None, None)), None);
    }

    #[tokio::test]
    async fn image_attachments_downloads_nothing_for_a_message_without_images() {
        let resp = r#"{"successful":true,"data":{"messageId":"m1","attachmentList":[{"attachmentId":"A1","filename":"r.pdf","mimeType":"application/pdf"}]}}"#;
        // The capturing server answers one request: a second (a download)
        // would fail the listing-only expectation by yielding an image.
        let (addr, captured) = spawn_capturing_http(resp).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));
        assert!(client.image_attachments("entity-x", "m1", 4).await.is_empty());
        let raw = captured.await.expect("request captured");
        assert!(raw.contains("GMAIL_FETCH_MESSAGE_BY_MESSAGE_ID"), "{raw}");
    }

    // ---- #937: list_attachments / get_attachment_file / download_url ----

    #[tokio::test]
    async fn list_attachments_fetches_the_message_in_full_format() {
        let resp = r#"{"successful":true,"data":{"messageId":"m1","attachmentList":[{"attachmentId":"A1","filename":"r.pdf","mimeType":"application/pdf"}]}}"#;
        let (addr, captured) = spawn_capturing_http(resp).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let metas = client.list_attachments("entity-x", "m1").await.expect("list ok");
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].attachment_id.as_deref(), Some("A1"));

        let raw = captured.await.expect("request captured");
        assert!(raw.contains("/api/v3/tools/execute/GMAIL_FETCH_MESSAGE_BY_MESSAGE_ID"), "{raw}");
        let body = raw.split("\r\n\r\n").nth(1).expect("body");
        let json: serde_json::Value = serde_json::from_str(body).expect("json body");
        assert_eq!(json["user_id"], "entity-x");
        assert_eq!(json["arguments"]["message_id"], "m1");
        assert_eq!(json["arguments"]["format"], "full");
        // No inline user_id in arguments — a Composio entity id there 403s.
        assert!(json["arguments"].get("user_id").is_none());
    }

    #[tokio::test]
    async fn get_attachment_file_sends_the_three_required_params() {
        let resp = r#"{"successful":true,"data":{"file":{"name":"r.pdf","mimetype":"application/pdf","s3url":"https://files.example/r.pdf"}}}"#;
        let (addr, captured) = spawn_capturing_http(resp).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let f = client
            .get_attachment_file("entity-x", "m1", "A1", "r.pdf")
            .await
            .expect("get ok");
        assert_eq!(f.s3url, "https://files.example/r.pdf");

        let raw = captured.await.expect("request captured");
        assert!(raw.contains("/api/v3/tools/execute/GMAIL_GET_ATTACHMENT"), "{raw}");
        let body = raw.split("\r\n\r\n").nth(1).expect("body");
        let json: serde_json::Value = serde_json::from_str(body).expect("json body");
        assert_eq!(json["arguments"]["message_id"], "m1");
        assert_eq!(json["arguments"]["attachment_id"], "A1");
        assert_eq!(json["arguments"]["file_name"], "r.pdf");
    }

    #[tokio::test]
    async fn get_attachment_file_surfaces_an_unsuccessful_envelope() {
        let resp = r#"{"successful":false,"error":"Requested entity was not found.","log_id":"lg1"}"#;
        let addr = spawn_repeating_http(200, resp, "").await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));
        let err = client
            .get_attachment_file("entity-x", "m1", "A1", "r.pdf")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[tokio::test]
    async fn download_url_returns_the_bytes_and_content_type() {
        // Presigned-URL GET: plain bytes, not a Composio envelope.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let body = b"%PDF-1.4 fake";
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/pdf\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body).await;
            let _ = socket.shutdown().await;
        });
        let client = ComposioClient::new("ak_fake".into());
        let (bytes, ct) = client
            .download_url(&format!("http://{addr}/r.pdf"))
            .await
            .expect("download ok");
        assert_eq!(bytes, b"%PDF-1.4 fake");
        assert_eq!(ct.as_deref(), Some("application/pdf"));
    }

    #[tokio::test]
    async fn download_url_rejects_non_2xx() {
        let addr = spawn_one_shot_http(403, "denied").await;
        let client = ComposioClient::new("ak_fake".into());
        let err = client
            .download_url(&format!("http://{addr}/r.pdf"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"), "{err}");
    }

    #[tokio::test]
    async fn draft_legacy_breaks_are_plaintext_newlines_on_the_wire() {
        let (addr, captured) = spawn_capturing_http(r#"{"successful":true,"data":{"id":"synthetic-draft"}}"#).await;
        let client = ComposioClient::new("synthetic".into()).with_base_url(format!("http://{addr}"));
        client.create_draft_with_attachment("synthetic-account", "recipient@example.test", "Synthetic reply",
            "Hello,<br/><br />First & second < quarter.", Some("synthetic-thread"), &[],
            &["copy@example.test".into()], &[]).await.unwrap();
        let request = captured.await.unwrap();
        let body = request.split_once("\r\n\r\n").unwrap().1;
        let value: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["arguments"]["body"], "Hello,\n\nFirst & second < quarter.");
        assert_eq!(value["arguments"]["thread_id"], "synthetic-thread");
        assert_eq!(value["arguments"]["cc"], serde_json::json!(["copy@example.test"]));
    }

    #[tokio::test]
    async fn create_draft_splits_to_into_recipient_email_and_extra_recipients() {
        let resp = r#"{"successful":true,"data":{"response_data":{"id":"DRAFT439"}}}"#;
        let (addr, captured) = spawn_capturing_http(resp).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let id = client
            .create_draft_with_attachment(
                "entity-x",
                "nayra@example.com, Bo <bo@example.com>",
                "subj",
                "body",
                None,
                &[],
                &["cc1@x.example.com,cc2@y.example.com".into()],
                &["hidden@z.example.com".into()],
            )
            .await
            .expect("multi-recipient draft must succeed");
        assert_eq!(id, "DRAFT439");

        let raw = captured.await.expect("request captured");
        let json_start = raw.find("\r\n\r\n").expect("has body") + 4;
        let v: serde_json::Value = serde_json::from_str(&raw[json_start..]).expect("json body");
        let args = &v["arguments"];
        assert_eq!(args["recipient_email"], "nayra@example.com");
        assert_eq!(args["extra_recipients"], serde_json::json!(["bo@example.com"]));
        assert_eq!(args["cc"], serde_json::json!(["cc1@x.example.com", "cc2@y.example.com"]));
        assert_eq!(args["bcc"], serde_json::json!(["hidden@z.example.com"]));
    }

    #[tokio::test]
    async fn create_draft_single_recipient_omits_array_params() {
        let resp = r#"{"successful":true,"data":{"response_data":{"id":"DRAFT1"}}}"#;
        let (addr, captured) = spawn_capturing_http(resp).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        client
            .create_draft("entity-x", "solo@x.example.com", "s", "b", None)
            .await
            .expect("single-recipient draft");

        let raw = captured.await.expect("request captured");
        let json_start = raw.find("\r\n\r\n").expect("has body") + 4;
        let v: serde_json::Value = serde_json::from_str(&raw[json_start..]).expect("json body");
        let args = &v["arguments"];
        assert_eq!(args["recipient_email"], "solo@x.example.com");
        // Absent — Composio treats empty arrays fine, but the pre-#439 wire
        // shape (no extra keys) is preserved for the single case.
        assert!(args.get("extra_recipients").is_none());
        assert!(args.get("cc").is_none());
        assert!(args.get("bcc").is_none());
        // #2388: only a queued compose stamps a compose key.
        assert!(args.get("extra_headers").is_none());
    }

    #[tokio::test]
    async fn create_draft_rejects_empty_recipient_list() {
        let client = ComposioClient::new("ak_fake".into());
        let err = client
            .create_draft("entity-x", " , ", "s", "b", None)
            .await
            .expect_err("empty recipient list must fail client-side");
        assert!(matches!(err, GmailError::Invalid(_)), "got: {err}");
    }

    // ---- #2388: the compose key on the Composio transport ----

    #[tokio::test]
    async fn a_queued_compose_draft_stamps_its_key_as_an_extra_header() {
        let resp = r#"{"successful":true,"data":{"response_data":{"id":"d-keyed"}}}"#;
        let (addr, captured) = spawn_capturing_http(resp).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let id = client.create_keyed_draft("entity-x", "dana@example.com", "Ground floor", "Body text", Some("t-1"), "key-abc").await;
        assert_eq!(id.expect("a keyed draft must be created"), "d-keyed");

        let raw = captured.await.expect("request captured");
        let json_start = raw.find("\r\n\r\n").expect("has body") + 4;
        let v: serde_json::Value = serde_json::from_str(&raw[json_start..]).expect("json body");
        assert_eq!(v["arguments"]["extra_headers"][COMPOSE_KEY_HEADER], "key-abc");
        assert_eq!(v["arguments"]["thread_id"], "t-1");
    }

    #[tokio::test]
    async fn a_composio_listing_adopts_only_the_draft_whose_key_header_matches() {
        let identity = ComposeIdentity { entity_id: "entity-x", thread_id: Some("t-1"), to: "Dana Example <dana@example.com>", subject: "Ground floor", body: "Body text" };
        // The listing holds this compose's key on another thread, an unkeyed
        // draft on the target thread, and the draft actually written for it.
        let key = compose_key(&identity);
        let draft = |id: &str, thread: &str, k: Option<&str>| {
            let mut headers = vec![
                serde_json::json!({"name": "To", "value": "dana@example.com"}),
                serde_json::json!({"name": "Subject", "value": "Ground floor"}),
            ];
            if let Some(k) = k {
                headers.push(serde_json::json!({"name": COMPOSE_KEY_HEADER, "value": k}));
            }
            serde_json::json!({"id": id, "message": {"id": format!("m-{id}"), "threadId": thread, "payload": {"headers": headers}}})
        };
        let listing = serde_json::json!({"successful": true, "data": {"drafts": [
            draft("d-elsewhere", "t-9", Some(&key)),
            draft("d-unkeyed", "t-1", None),
            draft("d-keyed", "t-1", Some(&key)),
        ]}})
        .to_string();
        // The shared mock takes a `&'static str`; the key is computed, so the
        // body cannot be a literal — one small leak per test run.
        let addr = spawn_repeating_http(200, Box::leak(listing.into_boxed_str()), "").await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        match client.reconcile_compose_draft("entity-x", &identity).await {
            DraftReconciliation::Adopted(c) => {
                assert_eq!(c.draft_id, "d-keyed");
                assert_eq!(c.thread_id.as_deref(), Some("t-1"));
            }
            other => panic!("the keyed draft on the target thread must be adopted, got {other:?}"),
        }
    }

    // ---- #331: dedup + timestamp regressions ----
    //
    // Composio returned the same message (one messageId) across pages while
    // echoing a non-advancing next_page_token. The old loop blindly extended
    // its result vec, so a `--limit N` search came back as N identical rows
    // with empty date fields. This test reproduces that exact shape and
    // asserts: (1) the result is deduped to a single message, (2) the loop
    // terminates (token-advance guard, not the page cap), and (3) the
    // `messageTimestamp` field populates Email.date.
    #[tokio::test]
    async fn search_hits_keep_gmail_labels_so_a_draft_is_not_a_sent_reply() {
        // #2040: a saved reply draft and a sent reply looked identical in
        // `gmail search`; Composio returns `labelIds`, which must survive.
        let body = r#"{"data":{"messages":[
            {"id":"D1","from":"me@example.com","subject":"Re: invite","messageText":"draft","labelIds":["DRAFT"]},
            {"id":"S1","from":"me@example.com","subject":"Re: invite","messageText":"sent","labelIds":["SENT","IMPORTANT"]},
            {"id":"X1","from":"a@example.com","subject":"invite","messageText":"odd","labelIds":"INBOX"}
        ]}}"#;
        let addr = spawn_repeating_http(200, body, "").await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));
        let hits = client.search_hits("entity-x", "subject:invite", 3).await.unwrap();
        let got: Vec<(&str, bool, Vec<&str>)> = hits
            .iter()
            .map(|h| (h.email.message_id.as_str(), h.is_draft(), h.labels.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            got,
            [
                ("D1", true, vec!["DRAFT"]),
                ("S1", false, vec!["SENT", "IMPORTANT"]),
                ("X1", false, vec![]),
            ],
            "labels kept per hit; a malformed labelIds is empty, not a failed decode"
        );
    }

    #[tokio::test]
    async fn fetch_with_query_dedups_repeated_message_and_parses_timestamp() {
        let body = r#"{"data":{"messages":[{"id":"MSG1","from":"me@example.com","subject":"Invoice #35","messageTimestamp":"2026-01-17T21:11:09Z","messageText":"hi"}],"nextPageToken":"STUCK_CURSOR"}}"#;
        let addr = spawn_repeating_http(200, body, "").await;
        let base = format!("http://{addr}");
        let client = ComposioClient::new("ak_fake".into()).with_base_url(base);

        let emails = client
            .fetch_with_query("entity-x", "subject:Invoice #35 from:me", 3)
            .await
            .expect("search should succeed");

        // Bug 1: a stuck cursor re-serving one message must NOT fill the limit
        // with duplicates — exactly one distinct message comes back.
        assert_eq!(
            emails.len(),
            1,
            "expected dedup to a single message, got {} rows",
            emails.len()
        );
        assert_eq!(emails[0].message_id, "MSG1");
        // Bug 2: messageTimestamp must land in Email.date (was blank before).
        assert_eq!(emails[0].date, "2026-01-17T21:11:09Z");
        // And the coincidentally-covered fields still populate.
        assert_eq!(emails[0].subject, "Invoice #35");
        assert_eq!(emails[0].from, "me@example.com");
    }

    // #331 follow-up: some Composio builds emit `internalDate` as epoch-ms (a
    // JSON number). The timestamp field must accept that without hard-failing
    // the whole decode — the number is stringified into Email.date so the
    // downstream epoch-ms parser can use it.
    #[tokio::test]
    async fn fetch_with_query_accepts_numeric_internal_date() {
        let body = r#"{"data":{"messages":[{"id":"MSG9","from":"sender@example.com","subject":"Re: ping","internalDate":1737147069000,"messageText":"hi"}]}}"#;
        let addr = spawn_repeating_http(200, body, "").await;
        let base = format!("http://{addr}");
        let client = ComposioClient::new("ak_fake".into()).with_base_url(base);

        let emails = client
            .fetch_with_query("entity-x", "in:inbox", 1)
            .await
            .expect("a numeric internalDate must not fail the decode");

        assert_eq!(emails.len(), 1, "expected the message to parse, not error out");
        assert_eq!(emails[0].message_id, "MSG9");
        // The epoch-ms number is stringified into date (parse_date_ms handles it).
        assert_eq!(emails[0].date, "1737147069000");
    }

    /// #1833 D12 — Composio-backed mail never gets a sender-auth record,
    /// even when the payload carries a Google header: the gate sees `None`
    /// and returns `sender_unauthenticated`.
    #[tokio::test]
    async fn composio_account_none() {
        use std::sync::Arc;
        let body = r#"{"data":{"messages":[{"id":"MSGC","from":"jane@work.example.test","subject":"hi","messageTimestamp":"2026-01-17T21:11:09Z","messageText":"hi","payload":{"headers":[{"name":"Authentication-Results","value":"mx.google.com; dmarc=pass header.from=work.example.test"}]}}]}}"#;
        let addr = spawn_repeating_http(200, body, "").await;
        let db = tempfile::NamedTempFile::new().unwrap();
        let store = Arc::new(augmentagent_store::Store::open(db.path()).unwrap());
        let client = ComposioClient::new("ak_fake".into())
            .with_base_url(format!("http://{addr}"))
            .with_rate_limit_store(Arc::clone(&store));
        let emails = client.fetch_with_query("entity-composio", "in:inbox", 1).await.unwrap();
        assert_eq!(emails.len(), 1);
        assert_eq!(emails[0].message_id, "MSGC");
        assert_eq!(store.email_sender_auth("MSGC").unwrap(), None);
    }

    #[tokio::test]
    async fn rate_limited_fetch_latches_entity_and_short_circuits_the_next_call() {
        use std::sync::Arc;

        let body = r#"{"successful":false,"error":"User-rate limit exceeded. Retry after 2099-01-01T00:00:00Z","log_id":"log_797"}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let db = tempfile::NamedTempFile::new().unwrap();
        let store = Arc::new(augmentagent_store::Store::open(db.path()).unwrap());
        let client = ComposioClient::new("ak_fake".into())
            .with_base_url(format!("http://{addr}"))
            .with_rate_limit_store(Arc::clone(&store));

        let first = client
            .fetch_with_query("entity-limited", "anything", 1)
            .await
            .expect_err("provider rate limit must surface as an error");
        assert!(matches!(first, GmailError::RateLimited { .. }), "got: {first}");

        let second = client
            .fetch_with_query("entity-limited", "anything", 1)
            .await
            .expect_err("known cooldown must be rejected locally before HTTP");
        assert!(matches!(second, GmailError::RateLimited { .. }), "got: {second}");
        assert_eq!(
            store.gmail_fetch_cooldown_until("entity-limited", 0).unwrap(),
            Some(4_070_908_800_000),
            "the provider retry timestamp must be persisted for every caller"
        );
    }

    // ---- #1384: every provider rate-limit refusal lands in the ledger ----

    #[tokio::test]
    async fn platform_429_ledgers_header_derived_retry_after_and_allowance() {
        use std::sync::Arc;
        // Every request is refused, so each of the client's retries sees a 429.
        let addr = spawn_repeating_http(
            429,
            r#"{"error":"rate limit exceeded"}"#,
            // Standard spellings alongside the vendor ones: both must survive.
            "Retry-After: 30\r\nRateLimit-Remaining: 0\r\nRateLimit-Reset: 30\r\nX-RateLimit-Limit: 60\r\n",
        )
        .await;
        let db = tempfile::NamedTempFile::new().unwrap();
        let store = Arc::new(augmentagent_store::Store::open(db.path()).unwrap());
        let client = ComposioClient::new("ak_fake".into())
            .with_base_url(format!("http://{addr}"))
            .with_rate_limit_store(Arc::clone(&store))
            .with_call_origin("interactive");

        let before = wallclock_ms();
        client
            .fetch_with_query("entity-429", "anything", 1)
            .await
            .expect_err("a 429 must surface as an error");

        let rows = store.gmail_rate_refusals_between(0, i64::MAX).unwrap();
        let row = rows.first().expect("the platform refusal must be recorded");
        assert_eq!(
            (&*row.class, &*row.origin, &*row.action),
            ("http_429", "interactive", "GMAIL_FETCH_EMAILS")
        );
        assert_eq!(row.retry_after_raw.as_deref(), Some("30"));
        let ms = row.retry_after_ms.expect("Retry-After must be read from the live headers");
        assert!((ms - (before + 30_000)).abs() < 5_000, "retry-after boundary off: {ms}");
        let headers = row.headers_json.as_deref().expect("headers must be captured");
        for key in ["retry-after", "ratelimit-remaining", "ratelimit-reset", "x-ratelimit-limit"] {
            assert!(headers.contains(key), "missing {key} in {headers}");
        }
        // Each retried attempt sees its own refusal, so each is its own row.
        assert_eq!(
            rows.iter().map(|r| r.attempt).collect::<Vec<_>>(),
            (1..=rows.len() as i64).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn user_rate_envelope_ledgers_the_provider_class_and_excludes_cached_replays() {
        use std::sync::Arc;
        let body = r#"{"successful":false,"error":"User-rate limit exceeded. Retry after 2099-01-01T00:00:00Z","log_id":"log_1384"}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let db = tempfile::NamedTempFile::new().unwrap();
        let store = Arc::new(augmentagent_store::Store::open(db.path()).unwrap());
        let client = ComposioClient::new("ak_fake".into())
            .with_base_url(format!("http://{addr}"))
            .with_rate_limit_store(Arc::clone(&store))
            .with_call_origin("background");

        client.fetch_unread("entity-envelope", 1).await.expect_err("the envelope must error");

        let rows = store.gmail_rate_refusals_between(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((&*rows[0].class, &*rows[0].origin), ("envelope", "background"));
        assert_eq!(rows[0].log_id.as_deref(), Some("log_1384"));
        assert_eq!(rows[0].retry_after_ms, Some(4_070_908_800_000));
        assert_eq!(rows[0].headers_json, None);

        // The cached-cooldown short-circuit is our own refusal replaying a
        // boundary already counted, so it must not add a row.
        client.fetch_unread("entity-envelope", 1).await.expect_err("the cooldown still rejects");
        assert_eq!(
            store.gmail_rate_refusals_between(0, i64::MAX).unwrap().len(),
            1,
            "a cached cooldown replay must not inflate the refusal count"
        );
    }

    #[tokio::test]
    async fn composio_401_propagates_status_and_message_to_error_display() {
        let body =
            r#"{"error":{"message":"Invalid API key: ak_637S7*","code":10401,"type":"auth"}}"#;
        let addr = spawn_one_shot_http(401, body).await;
        let base = format!("http://{addr}");
        let client = ComposioClient::new("ak_637S7_fake".into()).with_base_url(base);

        let err = client
            .create_draft("entity-x", "to@example.com", "subj", "body", None)
            .await
            .expect_err("401 must surface as an error");
        let display = format!("{err}");

        // The reasoner-visible string must carry the real 401 signal so the
        // model cannot justifiably invent a "permission prompt" narrative.
        assert!(
            display.contains("401"),
            "missing 401 in error display: {display}"
        );
        assert!(
            display.contains("Invalid API key"),
            "missing upstream message in error display: {display}"
        );
        // And it should be tagged as a composio error so the model can route
        // it correctly (vs. e.g. a local file-read error).
        assert!(
            display.starts_with("composio:"),
            "missing composio tag in error display: {display}"
        );
        // The action name must be present so the operator can locate the
        // failing call.
        assert!(
            display.contains("GMAIL_CREATE_EMAIL_DRAFT"),
            "missing action in error display: {display}"
        );
    }

    // ---- #381: --thread-id resolution ----

    // A messageId (the only id `gmail search` used to print) must resolve to
    // the thread it belongs to via users.messages.get, so compose can accept
    // either id form.
    #[tokio::test]
    async fn resolve_thread_id_maps_message_id_to_thread() {
        let body = r#"{"successful":true,"data":{"id":"MSG2","threadId":"THREAD1","labelIds":["INBOX"]}}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let t = client
            .resolve_thread_id("entity-x", "MSG2")
            .await
            .expect("message id should resolve");
        assert_eq!(t, "THREAD1");
    }

    // ---- #651: the subject a threaded compose must agree with ----

    // `fetch_thread_subject` asks for `max = 0` meaning "no trim". Were that
    // ever read as "keep zero messages" it would report a subject-less thread
    // and wave every conflicting --subject straight through the guard, so pin
    // the contract here rather than in a doc comment alone.
    #[tokio::test]
    async fn fetch_thread_messages_keeps_the_whole_thread_when_max_is_zero() {
        let body = r#"{"successful":true,"data":{"messages":[
            {"id":"M1","threadId":"T1","subject":"Ground Floor as a venue?","from":"bob@example.com","messageTimestamp":"2026-08-12T17:02:00Z"},
            {"id":"M2","threadId":"T1","subject":"Re: Ground Floor as a venue?","from":"alice@example.com","messageTimestamp":"2026-08-14T09:30:00Z"}
        ]}}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let msgs = client
            .fetch_thread_messages("entity-x", "T1", 0)
            .await
            .expect("thread should fetch");
        let ids: Vec<&str> = msgs.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(ids, vec!["M1", "M2"], "max = 0 must not trim the thread");
    }

    // A rename part-way down the thread does NOT change what Gmail sends
    // under, so the oldest subject is the one we report — and we must reach
    // it from the timestamps, not from the position Composio put it in.
    // Served newest-first here: reading the first message would report the
    // rename and re-open #651.
    #[tokio::test]
    async fn fetch_thread_subject_returns_the_original_in_any_provider_order() {
        let body = r#"{"successful":true,"data":{"messages":[
            {"id":"M2","threadId":"T1","subject":"Renamed mid-thread","from":"alice@example.com","messageTimestamp":"2026-08-14T09:30:00Z"},
            {"id":"M1","threadId":"T1","subject":"Ground Floor as a venue?","from":"bob@example.com","messageTimestamp":"2026-08-12T17:02:00Z"}
        ]}}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let subject = client
            .fetch_thread_subject("entity-x", "T1")
            .await
            .expect("thread subject should fetch");
        assert_eq!(
            subject,
            ThreadSubject::Original("Ground Floor as a venue?".into())
        );
    }

    // Renamed mid-thread AND undated: nothing in the payload says which
    // subject came first, so we must not name one — verifying a compose
    // against a guess is how #651 reached recipients in the first place.
    #[tokio::test]
    async fn fetch_thread_subject_is_undetermined_when_a_renamed_thread_is_undated() {
        let body = r#"{"successful":true,"data":{"messages":[
            {"id":"M1","threadId":"T1","subject":"Ground Floor as a venue?","from":"bob@example.com"},
            {"id":"M2","threadId":"T1","subject":"Renamed mid-thread","from":"alice@example.com"}
        ]}}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let subject = client
            .fetch_thread_subject("entity-x", "T1")
            .await
            .expect("thread subject should fetch");
        assert_eq!(subject, ThreadSubject::Undetermined);
    }

    // One subject on the whole thread (bare and `Re:`-prefixed are the same
    // subject): no ordering is needed to know what Gmail sends under, so an
    // undated payload is still answerable. The subject-less message is
    // skipped — Gmail would not have threaded under it.
    #[tokio::test]
    async fn fetch_thread_subject_reads_an_undated_single_subject_thread() {
        let body = r#"{"successful":true,"data":{"messages":[
            {"id":"M1","threadId":"T1","subject":"","from":"bob@example.com"},
            {"id":"M2","threadId":"T1","subject":"Ground Floor as a venue?","from":"bob@example.com"},
            {"id":"M3","threadId":"T1","subject":"Re: Ground Floor as a venue?","from":"alice@example.com"}
        ]}}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let subject = client
            .fetch_thread_subject("entity-x", "T1")
            .await
            .expect("thread subject should fetch");
        assert_eq!(
            subject,
            ThreadSubject::Original("Ground Floor as a venue?".into())
        );
    }

    // A failed lookup must surface as an error so the caller can fail closed
    // rather than send under an unverified subject.
    #[tokio::test]
    async fn fetch_thread_subject_surfaces_provider_failure() {
        let addr = spawn_one_shot_http(500, r#"{"error":"upstream exploded"}"#).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        client
            .fetch_thread_subject("entity-x", "T1")
            .await
            .expect_err("a provider failure must not look like an empty thread");
    }

    // An id that is neither a message nor a thread in this mailbox (the
    // wrong-account case behind #381) must fail with an actionable error,
    // not a raw Gmail 404.
    #[tokio::test]
    async fn resolve_thread_id_rejects_unknown_id() {
        // Served for BOTH the messages.get and threads.get attempts.
        let body = r#"{"successful":false,"error":"Requested entity was not found.","data":{}}"#;
        let addr = spawn_repeating_http(200, body, "").await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let err = client
            .resolve_thread_id("entity-x", "BOGUS")
            .await
            .expect_err("unknown id must not resolve");
        let display = format!("{err}");
        assert!(
            display.contains("neither a message nor a thread"),
            "unhelpful error: {display}"
        );
    }

    // ---- #382: update_draft = create new + delete old ----

    // GMAIL_UPDATE_DRAFT doesn't exist in the Composio catalog, so the
    // default impl recreates the draft. The caller must get the NEW id back.
    #[tokio::test]
    async fn update_draft_recreates_and_returns_new_id() {
        // Same body serves both the create (draft id lookup) and the delete.
        let body = r#"{"successful":true,"data":{"id":"NEWDRAFT"}}"#;
        let addr = spawn_repeating_http(200, body, "").await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let new_id = client
            .update_draft("entity-x", "OLDDRAFT", "to@example.com", "subj", "body", None)
            .await
            .expect("update via recreate should succeed");
        assert_eq!(new_id, "NEWDRAFT");
    }

    // ---- #417: attachment upload flow ----

    // upload_attachment: request a presigned URL (mock A), PUT the bytes to
    // it (mock B), return {name, mimetype, s3key} with the server's key.
    #[tokio::test]
    async fn upload_attachment_requests_url_puts_bytes_and_returns_key() {
        // Mock B accepts the PUT.
        let put_addr = spawn_one_shot_http(200, "").await;
        // Mock A hands out the presigned URL pointing at mock B. Body must be
        // built at runtime (addr), so spawn_repeating_http can't be used with
        // a static str — inline a one-shot with a leaked String instead.
        let body: &'static str = Box::leak(
            format!(
                r#"{{"id":"up_1","key":"317291/gmail/GMAIL_CREATE_EMAIL_DRAFT/request/abc","new_presigned_url":"http://{put_addr}/put"}}"#
            )
            .into_boxed_str(),
        );
        let req_addr = spawn_one_shot_http(200, body).await;
        let client =
            ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{req_addr}"));

        let tmp = tempfile::NamedTempFile::with_suffix(".pdf").unwrap();
        std::fs::write(tmp.path(), b"%PDF-1.4 fake resume bytes").unwrap();

        let staged = client
            .upload_attachment("GMAIL_CREATE_EMAIL_DRAFT", tmp.path())
            .await
            .expect("staging should succeed");
        // #1573 — staging is local; the Composio upload runs at draft time.
        assert!(staged.s3key.is_empty());
        let att = client
            .ensure_uploaded(&staged)
            .await
            .expect("upload should succeed");
        assert!(att.name.ends_with(".pdf"));
        assert_eq!(att.mimetype, "application/pdf");
        assert_eq!(att.s3key, "317291/gmail/GMAIL_CREATE_EMAIL_DRAFT/request/abc");
    }

    /// #1507 AC8 — a signed PDF is binary; `compose --attach` must upload
    /// exactly its bytes (no text decoding), and the md5 Composio checks must
    /// be the md5 of the file on disk.
    #[tokio::test]
    async fn upload_attachment_sends_the_exact_file_bytes_and_md5() {
        use md5::{Digest, Md5};
        async fn capture_raw(body: String) -> (SocketAddr, tokio::sync::oneshot::Receiver<Vec<u8>>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 { break; }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                        let len = head.lines().find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                        if raw.len() >= end + 4 + len {
                            let _ = tx.send(raw[end + 4..end + 4 + len].to_vec());
                            break;
                        }
                    }
                }
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
            (addr, rx)
        }
        let (put_addr, put_body) = capture_raw(String::new()).await;
        let (req_addr, req_body) = capture_raw(format!(
            r#"{{"id":"up_9","key":"k/signed","new_presigned_url":"http://{put_addr}/put"}}"#
        )).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{req_addr}"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("letter-signed.pdf");
        let mut pdf = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
        pdf.extend((0..=255u8).cycle().take(4096));
        pdf.extend_from_slice(b"\n%%EOF\n");
        std::fs::write(&file, &pdf).unwrap();

        let staged = client.upload_attachment("GMAIL_CREATE_EMAIL_DRAFT", &file).await.unwrap();
        client.ensure_uploaded(&staged).await.unwrap();
        let request: serde_json::Value = serde_json::from_slice(&req_body.await.unwrap()).unwrap();
        assert_eq!(request["md5"], format!("{:x}", Md5::digest(&pdf)));
        assert_eq!(request["filename"], "letter-signed.pdf");
        assert_eq!(put_body.await.unwrap(), pdf, "uploaded bytes must equal the file");
    }

    // Re-upload of an already-known file: response carries the key but no
    // presigned URL — must succeed without attempting a PUT.
    #[tokio::test]
    async fn upload_attachment_reuses_existing_object_without_put() {
        let body = r#"{"id":"up_2","key":"existing/key/xyz"}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let tmp = tempfile::NamedTempFile::with_suffix(".txt").unwrap();
        std::fs::write(tmp.path(), b"hello").unwrap();

        let staged = client
            .upload_attachment("GMAIL_CREATE_EMAIL_DRAFT", tmp.path())
            .await
            .unwrap();
        let att = client
            .ensure_uploaded(&staged)
            .await
            .expect("existing object should be reused");
        assert_eq!(att.s3key, "existing/key/xyz");
        assert_eq!(att.mimetype, "text/plain");
    }

    #[test]
    fn mimetype_guesses_cover_common_files() {
        assert_eq!(guess_mimetype("resume.pdf"), "application/pdf");
        assert_eq!(guess_mimetype("notes.MD"), "text/markdown");
        assert_eq!(guess_mimetype("photo.JPG"), "image/jpeg");
        assert_eq!(guess_mimetype("weird.bin"), "application/octet-stream");
        assert_eq!(guess_mimetype("noext"), "application/octet-stream");
    }

    // ---- #402: HTTP 200 + successful:false must be an error, not success ----

    // delete_draft was the live failure: `deleted:` printed while the draft
    // stayed in the mailbox. The envelope error text and log_id must surface.
    #[tokio::test]
    async fn successful_false_envelope_fails_delete_draft() {
        let body = r#"{"successful":false,"error":"Invalid delete request","log_id":"log_abc123","data":{}}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let err = client
            .delete_draft("entity-x", "19f42a66139fbe45")
            .await
            .expect_err("successful:false must not report success");
        let display = format!("{err}");
        assert!(display.contains("successful:false"), "missing marker: {display}");
        assert!(display.contains("Invalid delete request"), "missing upstream error: {display}");
        assert!(display.contains("log_abc123"), "missing log_id: {display}");
        assert!(display.contains("GMAIL_DELETE_DRAFT"), "missing action: {display}");
    }

    // send_draft is the scariest variant: a false success here marks an
    // approval action Sent while no mail went out.
    #[tokio::test]
    async fn successful_false_envelope_fails_send_draft() {
        let body = r#"{"successful":false,"error":"Requested entity was not found.","data":{}}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        assert!(
            client.send_draft("entity-x", "r-nonexistent").await.is_err(),
            "send_draft must fail on successful:false"
        );
    }

    // Leniency guard: envelopes WITHOUT the `successful` key (older builds,
    // fetch shapes) must keep working — only an explicit false fails.
    #[tokio::test]
    async fn envelope_without_successful_key_still_succeeds() {
        let body = r#"{"data":{"id":"DRAFT_OK"}}"#;
        let addr = spawn_one_shot_http(200, body).await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let id = client
            .create_draft("entity-x", "to@example.com", "subj", "body", None)
            .await
            .expect("missing successful key must not fail");
        assert_eq!(id, "DRAFT_OK");
    }

    // Thread preservation source for update-draft: a threaded draft reports
    // its thread; a standalone draft (its message IS the thread head) must
    // report None, because recreating against a thread that only contained
    // the deleted draft 404s.
    #[tokio::test]
    async fn get_draft_thread_id_distinguishes_threaded_from_standalone() {
        let body = r#"{"successful":true,"data":{"drafts":[
            {"id":"D1","message":{"id":"M1","threadId":"T9"}},
            {"id":"D2","message":{"id":"M2","threadId":"M2"}}
        ]}}"#;
        let addr = spawn_repeating_http(200, body, "").await;
        let client = ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"));

        let threaded = client
            .get_draft_thread_id("entity-x", "D1")
            .await
            .expect("list should succeed");
        assert_eq!(threaded.as_deref(), Some("T9"));

        let standalone = client
            .get_draft_thread_id("entity-x", "D2")
            .await
            .expect("list should succeed");
        assert_eq!(standalone, None);
    }
}

/// Composio v3 wraps TOOL-level failures in an HTTP 200 envelope:
/// `{"successful": false, "error": "…", "log_id": "…"}`. Treating 2xx as
/// success made every void operation (delete_draft, send_draft) report
/// false success — `delete-draft` printed `deleted:` while the draft stayed
/// live in the mailbox, and an Approve could claim "sent" having sent
/// nothing (#402, observed live 2026-07-08). Fail here, centrally, so every
/// caller sees the truth.
///
/// Lenient on shape: only an explicit `"successful": false` (or a non-null
/// string `"error"` alongside it) fails; envelopes without the key (older
/// builds, mock tests) pass through untouched.
fn check_envelope(
    action: &str,
    v: serde_json::Value,
) -> Result<serde_json::Value, GmailError> {
    let unsuccessful = v.get("successful").and_then(serde_json::Value::as_bool) == Some(false);
    if !unsuccessful {
        return Ok(v);
    }
    let err_text = v
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("(no error field in envelope)");
    let log_id = v
        .get("log_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("-");
    // #1486 — Composio surfaces an upstream Gmail throttle inside a
    // `successful:false` envelope (HTTP 200), not as a 429 status. Classify it
    // for EVERY action, not just the search path: the draft/profile/send paths
    // must raise the same typed `RateLimited` (carrying a retry-after) that the
    // search path already does, instead of an opaque Composio error the caller
    // can't act on. The live symptom was `Failed to fetch user profile: 429`
    // from the draft path — Composio's own error while fetching the sender's
    // profile to set the From header — which named no retry-after at all.
    if looks_like_rate_limit(err_text) {
        let (retry_after_ms, retry_after) =
            parse_rate_limit_retry_after(err_text).unwrap_or_else(default_envelope_retry_after);
        return Err(GmailError::RateLimited {
            retry_after_ms,
            retry_after,
            log_id: log_id.to_string(),
        });
    }
    Err(GmailError::Composio {
        message: format!(
            "{action} reported successful:false — {} (composio log_id {log_id})",
            err_text.trim()
        ),
    })
}

/// Default backoff window for a rate-limit envelope that names no retry-after
/// (e.g. a bare `… 429`). Composio gives us nothing to schedule against, so we
/// pick a short window: long enough to clear a transient spike, short enough
/// that a caller acting on it isn't stalled. A provider-sent boundary always
/// wins — see [`parse_rate_limit_retry_after`].
const DEFAULT_ENVELOPE_RATE_LIMIT_MS: i64 = 60_000;

/// Does a Composio `successful:false` envelope describe an upstream rate limit
/// / quota throttle (vs. a 4xx like a bad request or revoked auth)? Broad on
/// the throttle side — the draft path's live symptom (#1486) was a bare
/// `Failed to fetch user profile: 429` with none of the "rate limit" wording
/// the search path emits — but narrow enough that auth/not-found envelopes
/// (#164, the delete/send tests) still surface as plain Composio errors.
fn looks_like_rate_limit(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("ratelimit") // rateLimitExceeded, userRateLimitExceeded
        || lower.contains("quota exceeded")
        || lower.contains("quotaexceeded")
        || lower.contains("too many requests")
        || mentions_status_429(error)
}

/// `true` when `error` contains the token `429` not embedded in a longer run
/// of digits (so `14295` / `4290` don't count). The draft path reports the
/// throttle only as a trailing `: 429`, so this is often the single signal.
fn mentions_status_429(error: &str) -> bool {
    let bytes = error.as_bytes();
    let mut from = 0;
    while let Some(rel) = error[from..].find("429") {
        let start = from + rel;
        let end = start + 3;
        let left_clear = start == 0 || !bytes[start - 1].is_ascii_digit();
        let right_clear = end == bytes.len() || !bytes[end].is_ascii_digit();
        if left_clear && right_clear {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Fallback `(retry_after_ms, raw)` for a throttle envelope that names no
/// boundary — a window of [`DEFAULT_ENVELOPE_RATE_LIMIT_MS`] from now.
fn default_envelope_retry_after() -> (i64, String) {
    let ms = wallclock_ms() + DEFAULT_ENVELOPE_RATE_LIMIT_MS;
    let raw = DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| ms.to_string());
    (ms, raw)
}

/// Extract an explicit retry-after boundary from a Composio throttle envelope.
/// Composio reports Gmail user limits in a successful JSON envelope rather than
/// a 429, and the only scheduling boundary it gives us is the token following
/// `retry after` / `retry-after` — an RFC3339 instant (absolute) or, less
/// often, a bare integer (delta-seconds from now, per RFC 9110). Returns the
/// absolute boundary in epoch-ms plus the raw token, or `None` when the
/// envelope names none (a bare `… 429`), in which case the caller falls back
/// to [`default_envelope_retry_after`].
fn parse_rate_limit_retry_after(error: &str) -> Option<(i64, String)> {
    let lower = error.to_ascii_lowercase();
    let start = ["retry after", "retry-after"]
        .iter()
        .find_map(|marker| lower.find(marker).map(|at| at + marker.len()))?;
    let token = error[start..]
        .trim_start_matches([' ', ':'])
        .split_whitespace()
        .next()?
        .trim_matches(|c: char| matches!(c, '.' | ',' | ';' | ')' | ']'));
    if let Ok(dt) = DateTime::parse_from_rfc3339(token) {
        return Some((dt.timestamp_millis(), token.to_string()));
    }
    // A bare non-negative integer is delta-seconds from now.
    match token.parse::<i64>() {
        Ok(secs) if secs >= 0 => Some((wallclock_ms().checked_add(secs.checked_mul(1_000)?)?, token.to_string())),
        _ => None,
    }
}

/// Collect the rate-limit headers from a 429 response, plus the parsed
/// `Retry-After` boundary (#1384). Returns the headers as a JSON object, or
/// `None` when the provider sent none, and `(Option<absolute ms>, raw token)`
/// for `Retry-After` — the raw text is kept even when it would not parse.
fn snapshot_rate_limit_headers(
    h: &reqwest::header::HeaderMap,
) -> (Option<String>, Option<(Option<i64>, String)>) {
    let mut map = serde_json::Map::new();
    for (name, value) in h.iter() {
        let name = name.as_str().to_ascii_lowercase();
        // RFC 9238 `RateLimit-*`, plus the `X-` and hyphenated vendor spellings.
        let core = name.strip_prefix("x-").unwrap_or(&name).replacen("rate-", "rate", 1);
        let relevant = name == "retry-after" || core.starts_with("ratelimit");
        if let (true, Ok(v)) = (relevant, value.to_str()) {
            map.insert(name, serde_json::Value::String(v.to_string()));
        }
    }
    let retry = map.get("retry-after").and_then(serde_json::Value::as_str).map(|raw| {
        let raw = raw.trim();
        // Either delta-seconds or an HTTP-date, per RFC 9110.
        let ms = raw.parse::<i64>().ok().map(|secs| wallclock_ms() + secs * 1_000).or_else(|| {
            DateTime::parse_from_rfc2822(raw).ok().map(|dt| dt.timestamp_millis())
        });
        (ms, raw.to_string())
    });
    let headers_json = (!map.is_empty()).then(|| serde_json::Value::Object(map).to_string());
    (headers_json, retry)
}

fn rate_limited_error(retry_after_ms: i64, log_id: &str) -> GmailError {
    let retry_after = DateTime::from_timestamp_millis(retry_after_ms)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| retry_after_ms.to_string());
    GmailError::RateLimited {
        retry_after_ms,
        retry_after,
        log_id: log_id.to_string(),
    }
}

fn wallclock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

/// Recursively search a JSON value for the first string-valued field whose
/// key matches any of `keys`. Used to tolerate Composio's variable response
/// shapes (sometimes nested under `data`, `data.response_data`, etc.).
fn find_string_field(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    match value {
        serde_json::Value::Object(map) => {
            for key in keys {
                if let Some(serde_json::Value::String(s)) = map.get(*key) {
                    if !s.is_empty() {
                        return Some(s.clone());
                    }
                }
            }
            for (_k, v) in map {
                if let Some(found) = find_string_field(v, keys) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_string_field(v, keys) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

async fn backoff(attempt: u32) {
    let base_ms: u64 = 300;
    let mult: u64 = 1 << attempt.min(5); // 2, 4, 8, ...
    let delay = std::time::Duration::from_millis(base_ms * mult);
    tokio::time::sleep(delay).await;
}

#[derive(Debug, Deserialize)]
struct FetchResp {
    #[serde(default)]
    data: FetchData,
}

#[derive(Debug, Default, Deserialize)]
struct FetchData {
    #[serde(default)]
    messages: Vec<FetchMessage>,
    /// Gmail's pagination cursor. Composio may serialize it under any of these keys.
    #[serde(
        default,
        alias = "next_page_token",
        alias = "nextPageToken",
        alias = "page_token",
        alias = "nextPage"
    )]
    next_page_token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FetchMessage {
    #[serde(alias = "id")]
    message_id: Option<String>,
    thread_id: Option<String>,
    from: Option<String>,
    sender: Option<String>,
    /// Full `To:` recipient list, comma-joined with display names — Composio
    /// surfaces it top-level on every GMAIL_FETCH_EMAILS /
    /// GMAIL_FETCH_MESSAGE_BY_THREAD_ID message (probed live 2026-08-17).
    to: Option<String>,
    /// Raw RFC-822 headers under `payload.headers`. `Cc:` has no top-level
    /// field, so it must be dug out of here (#629). Deserialized leniently —
    /// an absent, null, or shape-shifted `payload` degrades to `None` (empty
    /// cc) instead of hard-failing the whole fetch decode, per the #331
    /// lesson on Composio response drift.
    #[serde(default, deserialize_with = "de_lenient_payload")]
    payload: Option<FetchPayload>,
    subject: Option<String>,
    #[serde(alias = "snippet", alias = "messageText")]
    body: Option<String>,
    date: Option<String>,
    received_time: Option<String>,
    /// Composio's `GMAIL_FETCH_EMAILS` returns the message timestamp under
    /// `messageTimestamp` (RFC-3339, e.g. `2026-01-17T21:11:09Z`) — NOT under
    /// `date`/`receivedTime` — so the `date` column came back empty (#331).
    /// The `camelCase` rename already maps this field to `messageTimestamp`;
    /// the aliases also accept `internalDate`, which some Composio builds emit
    /// as **epoch-ms** — and epoch-ms is a JSON *number*. A plain
    /// `Option<String>` would hard-fail the entire response decode on a numeric
    /// `internalDate` (`invalid type: integer, expected a string`), so
    /// `de_num_or_string` accepts a string OR a number (stringifying the
    /// latter). Downstream `parse_date_ms` handles both RFC-3339 and epoch-ms.
    #[serde(
        default,
        alias = "internalDate",
        alias = "internal_date",
        deserialize_with = "de_num_or_string"
    )]
    message_timestamp: Option<String>,
    /// Attachment metadata Composio returns alongside the message (#811).
    /// Without it the drafter had no signal an attachment existed and
    /// confidently asserted its absence on attachment-only emails.
    /// Deserialized leniently for the same #331 reason as `payload`.
    #[serde(
        default,
        alias = "attachment_list",
        deserialize_with = "de_lenient_attachments"
    )]
    attachment_list: Vec<AttachmentMeta>,
    /// Gmail label ids (`DRAFT`, `SENT`, `INBOX`, ...) (#2040). Lenient for
    /// the #331 reason: an odd shape yields no labels, never a failed decode.
    #[serde(default, alias = "label_ids", deserialize_with = "de_lenient_labels")]
    label_ids: Vec<String>,
}

/// A search result with the Gmail labels attached to it (#2040). `Email` has
/// no label field, so search keeps them alongside: without them a saved draft
/// reply in a thread reads exactly like a sent one.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub email: Email,
    pub labels: Vec<String>,
}

impl SearchHit {
    /// Saved in Drafts and never sent.
    pub fn is_draft(&self) -> bool {
        self.labels.iter().any(|l| l == "DRAFT")
    }
}

fn de_lenient_labels<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(v.as_array()
        .map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect())
        .unwrap_or_default())
}

/// One entry of Composio's `attachmentList` (#811 labels, #937 download).
/// Shape probed live 2026-09-02 on `GMAIL_FETCH_MESSAGE_BY_MESSAGE_ID`
/// format=full: `{attachmentId, filename, mimeType}`. Every field is optional
/// because Composio builds have been seen returning `null`/`""` for any of
/// them; `attachment_id` is what `GMAIL_GET_ATTACHMENT` needs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentMeta {
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default, alias = "mime_type")]
    pub mime_type: Option<String>,
    #[serde(default, alias = "attachment_id", alias = "id")]
    pub attachment_id: Option<String>,
}

/// Stand-in when an attachment is known to exist but Composio gave no filename.
/// "Something is attached" is the signal that matters; the name is a bonus.
const UNNAMED_ATTACHMENT: &str = "(attachment — filename unavailable)";

impl AttachmentMeta {
    /// `resume.pdf (application/pdf)`, degrading gracefully as fields go
    /// missing — both come back as `null` or `""` on some Composio builds.
    pub fn label(&self) -> String {
        let present = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        match (present(&self.filename), present(&self.mime_type)) {
            (Some(name), Some(mime)) => format!("{name} ({mime})"),
            (Some(name), None) => name,
            (None, _) => UNNAMED_ATTACHMENT.to_string(),
        }
    }
}

/// Accept `attachmentList` in any shape: a well-formed array of objects parses,
/// anything else (absent, null, a string, entries of the wrong type) yields an
/// empty list rather than aborting the entire `FetchResp` decode.
fn de_lenient_attachments<'de, D>(d: D) -> Result<Vec<AttachmentMeta>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(lenient_attachment_list(&v))
}

/// Per-entry lenient decode of an `attachmentList` value: a non-array yields
/// nothing, malformed entries are dropped, well-formed ones survive. Losing
/// every attachment over one odd entry is the #331 failure mode.
fn lenient_attachment_list(v: &serde_json::Value) -> Vec<AttachmentMeta> {
    v.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|e| serde_json::from_value::<AttachmentMeta>(e.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Attachment metadata from a `GMAIL_FETCH_MESSAGE_BY_MESSAGE_ID` envelope
/// (#937). Looks for `attachmentList` / `attachment_list` anywhere under the
/// response (Composio nests under `data`, sometimes `data.response_data`).
pub fn attachments_from_fetch(v: &serde_json::Value) -> Vec<AttachmentMeta> {
    fn find_list(v: &serde_json::Value) -> Option<&serde_json::Value> {
        let map = v.as_object()?;
        for key in ["attachmentList", "attachment_list"] {
            if let Some(l) = map.get(key) {
                return Some(l);
            }
        }
        map.values().find_map(find_list)
    }
    find_list(v).map(lenient_attachment_list).unwrap_or_default()
}

/// Select one attachment by exact `attachment_id` or by filename
/// (case-insensitive, whitespace-trimmed — the real report's name carries a
/// trailing space before `.pdf`). Returns the list index alongside the entry
/// so callers can derive a stable tempfile slot. Errors name what IS there.
pub fn pick_attachment<'a>(
    metas: &'a [AttachmentMeta],
    attachment_id: Option<&str>,
    name: Option<&str>,
) -> Result<(usize, &'a AttachmentMeta), GmailError> {
    let listing = || -> String {
        if metas.is_empty() {
            "(message has no attachments)".to_string()
        } else {
            metas
                .iter()
                .enumerate()
                .map(|(i, m)| format!("[{i}] {}", m.label()))
                .collect::<Vec<_>>()
                .join("; ")
        }
    };
    if let Some(id) = attachment_id.map(str::trim).filter(|s| !s.is_empty()) {
        return metas
            .iter()
            .enumerate()
            .find(|(_, m)| m.attachment_id.as_deref() == Some(id))
            .ok_or_else(|| GmailError::Invalid(format!(
                "no attachment with id {id:?}; available: {}",
                listing()
            )));
    }
    if let Some(name) = name.map(str::trim).filter(|s| !s.is_empty()) {
        // `gmail search` prints `name (mime)`; an agent that pastes the whole
        // string must still land on the file, so after the verbatim name we
        // also try it with a trailing ` (…)` stripped. Verbatim wins, so a
        // filename that genuinely ends in a parenthetical is still reachable.
        let verbatim = name.to_lowercase();
        let mut candidates = vec![verbatim.clone()];
        if verbatim.ends_with(')') {
            if let Some(i) = verbatim.rfind(" (") {
                let stripped = verbatim[..i].trim().to_string();
                if !stripped.is_empty() {
                    candidates.push(stripped);
                }
            }
        }
        for wanted in &candidates {
            let hits: Vec<(usize, &AttachmentMeta)> = metas
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    m.filename
                        .as_deref()
                        .map(|f| f.trim().to_lowercase() == *wanted)
                        .unwrap_or(false)
                })
                .collect();
            match hits.len() {
                0 => continue,
                1 => return Ok(hits[0]),
                n => {
                    return Err(GmailError::Invalid(format!(
                        "attachment name {name:?} is ambiguous ({n} matches); pass --attachment-id instead: {}",
                        listing()
                    )))
                }
            }
        }
        return Err(GmailError::Invalid(format!(
            "no attachment named {name:?}; available: {}",
            listing()
        )));
    }
    Err(GmailError::Invalid(format!(
        "pass --attachment-id or --name; available: {}",
        listing()
    )))
}

/// `data.file` of a `GMAIL_GET_ATTACHMENT` envelope (#937): the attachment
/// staged behind a presigned URL. Probed live 2026-09-02.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AttachmentFile {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mimetype: String,
    pub s3url: String,
}

pub fn parse_attachment_file(v: &serde_json::Value) -> Result<AttachmentFile, GmailError> {
    fn find_file(v: &serde_json::Value) -> Option<&serde_json::Value> {
        let map = v.as_object()?;
        if map.contains_key("s3url") {
            return Some(v);
        }
        map.values().find_map(find_file)
    }
    let file = find_file(v).ok_or_else(|| {
        GmailError::Decode(format!(
            "GMAIL_GET_ATTACHMENT response has no data.file.s3url: {}",
            serde_json::to_string(v).unwrap_or_default()
        ))
    })?;
    serde_json::from_value(file.clone())
        .map_err(|e| GmailError::Decode(format!("GMAIL_GET_ATTACHMENT data.file: {e}")))
}

/// Deserialize a field that Composio may send as either a JSON string
/// (`messageTimestamp` RFC-3339) or a JSON number (`internalDate` epoch-ms),
/// yielding `Option<String>`. Absent/null → `None`; a number is stringified so
/// it still reaches `Email.date` (and the epoch-ms branch of `parse_date_ms`).
/// Without this, a numeric value aborts the whole `FetchResp` decode (#331).
fn de_num_or_string<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        S(String),
        I(i64),
        F(f64),
    }
    Ok(match Option::<NumOrStr>::deserialize(d)? {
        Some(NumOrStr::S(s)) => Some(s),
        Some(NumOrStr::I(n)) => Some(n.to_string()),
        Some(NumOrStr::F(f)) => Some((f as i64).to_string()),
        None => None,
    })
}

#[derive(Debug, Default, Deserialize)]
struct FetchPayload {
    #[serde(default)]
    headers: Vec<FetchHeader>,
}

/// Accept `payload` in any shape: a well-formed object parses, anything else
/// (string, number, array, headers items of the wrong type) yields `None`
/// rather than aborting the entire `FetchResp` decode — losing every email in
/// the page over one malformed field is exactly the #331 failure mode.
fn de_lenient_payload<'de, D>(d: D) -> Result<Option<FetchPayload>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(v).ok())
}

#[derive(Debug, Deserialize)]
struct FetchHeader {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: String,
}

impl FetchMessage {
    /// The value of the first raw header matching `name`, case-insensitively —
    /// Gmail emits `Cc`, Composio has been seen relaying `CC`.
    fn header(&self, name: &str) -> Option<String> {
        self.payload.as_ref()?.headers.iter().find_map(|h| {
            (h.name.eq_ignore_ascii_case(name) && !h.value.trim().is_empty())
                .then(|| h.value.trim().to_string())
        })
    }

    /// Human-readable attachment descriptors for the `Email` model (#811).
    ///
    /// Primary signal is Composio's `attachmentList`. When that is absent we
    /// fall back to the raw `Content-Type` header: `multipart/mixed` is the
    /// only multipart shape that implies a real attachment — `related` and
    /// `alternative` are inline-image / HTML-body shapes, and claiming an
    /// attachment there would be a false positive.
    fn attachment_labels(&self) -> Vec<String> {
        if !self.attachment_list.is_empty() {
            return self
                .attachment_list
                .iter()
                .map(AttachmentMeta::label)
                .collect();
        }
        match self.header("Content-Type") {
            Some(ct) if ct.to_ascii_lowercase().starts_with("multipart/mixed") => {
                vec![UNNAMED_ATTACHMENT.to_string()]
            }
            _ => Vec::new(),
        }
    }

    fn into_email(self, account: &str) -> Option<Email> {
        let to = self
            .to
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.header("To"))
            .unwrap_or_default();
        let cc = self.header("Cc").unwrap_or_default();
        let attachments = self.attachment_labels();
        let message_id = self.message_id?;
        Some(Email {
            message_id,
            attachments,
            thread_id: self.thread_id,
            from: self.from.or(self.sender).unwrap_or_default(),
            to,
            cc,
            subject: self.subject.unwrap_or_default(),
            body: self.body.unwrap_or_default(),
            // Prefer the real Composio field (`messageTimestamp`); fall back to
            // the legacy keys defensively. See the struct field doc for #331.
            date: self
                .message_timestamp
                .or(self.date)
                .or(self.received_time)
                .unwrap_or_default(),
            account_entity_id: Some(account.to_string()),
            platform: "gmail".into(),
            kind: "dm".into(),
        })
    }
}

/// Smaller images are almost always icons, signature logos or tracking
/// pixels, which tell the drafter nothing.
const MIN_DRAFT_IMAGE_BYTES: usize = 5 * 1024;

/// The extension to save an image attachment under, when it is a format the
/// models can open: from the file name, else from an `image/<subtype>` type.
pub(crate) fn draft_image_ext(meta: &AttachmentMeta) -> Option<String> {
    use augmentagent_channel_core::images::PromptImages;
    let mime = meta.mime_type.as_deref().unwrap_or_default().to_ascii_lowercase();
    let from_name = meta
        .filename
        .as_deref()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| PromptImages::supports(ext));
    if let Some(ext) = from_name {
        // A named image, unless the provider says it is something else.
        return (mime.is_empty() || mime.starts_with("image/") || mime == "application/octet-stream")
            .then_some(ext);
    }
    mime.strip_prefix("image/")
        .map(|subtype| subtype.split(';').next().unwrap_or_default().trim().to_string())
        .filter(|ext| PromptImages::supports(ext))
}

#[async_trait]
impl GmailApi for ComposioClient {
    async fn image_attachments(
        &self,
        entity_id: &str,
        message_id: &str,
        max: usize,
    ) -> Vec<(String, Vec<u8>)> {
        let listed = match self.list_attachments(entity_id, message_id).await {
            Ok(listed) => listed,
            Err(error) => {
                tracing::debug!("image attachments not listed: {error}");
                return Vec::new();
            }
        };
        let mut images = Vec::new();
        for meta in listed {
            if images.len() >= max {
                break;
            }
            let (Some(ext), Some(id)) = (draft_image_ext(&meta), meta.attachment_id.as_deref()) else {
                continue;
            };
            let name = meta.filename.clone().unwrap_or_else(|| format!("image.{ext}"));
            match self.fetch_attachment_bytes(entity_id, message_id, id, &name).await {
                Ok((bytes, _))
                    if bytes.len() >= MIN_DRAFT_IMAGE_BYTES
                        && bytes.len() as u64 <= augmentagent_channel_core::images::PromptImages::MAX_BYTES =>
                {
                    images.push((ext, bytes));
                }
                Ok((bytes, _)) => tracing::debug!("image attachment skipped: {} bytes", bytes.len()),
                Err(error) => tracing::debug!("image attachment not fetched: {error}"),
            }
        }
        images
    }

    async fn fetch_unread(
        &self,
        entity_id: &str,
        max_total: u32,
    ) -> Result<Vec<Email>, GmailError> {
        self.fetch_with_query(entity_id, "is:unread", max_total)
            .await
    }

    async fn fetch_unread_since(
        &self,
        entity_id: &str,
        since_ms: Option<i64>,
        max_total: u32,
    ) -> Result<Vec<Email>, GmailError> {
        let query = unread_query(since_ms);
        self.fetch_with_query(entity_id, &query, max_total).await
    }

    async fn fetch_with_query(
        &self,
        entity_id: &str,
        query: &str,
        max_total: u32,
    ) -> Result<Vec<Email>, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.search(&email, query, max_total).await;
        }
        // Composio caps response payload size (seen 413 above ~40 KB of bodies),
        // so `fetch_paged` walks 20-email pages up to `max_total`. 10-page
        // safety cap, no inter-page delay for the interactive path.
        self.fetch_paged(entity_id, query, max_total, 10, None)
            .await
    }

    async fn fetch_sent_history(
        &self,
        entity_id: &str,
        since_iso: Option<&str>,
        max_total: u32,
    ) -> Result<Vec<Email>, GmailError> {
        let mut query = String::from("in:sent");
        if let Some(d) = since_iso {
            query.push_str(" after:");
            query.push_str(d);
        }
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.search(&email, &query, max_total).await;
        }
        // Higher page cap (25 = 500/20) so the backfill can pull ~500 messages
        // in one shot; a 200ms inter-page sleep stays under the observed
        // ~5 req/s ceiling on Composio's GMAIL_FETCH_EMAILS path.
        self.fetch_paged(
            entity_id,
            &query,
            max_total,
            25,
            Some(Duration::from_millis(200)),
        )
        .await
    }

    async fn fetch_thread_messages(
        &self,
        entity_id: &str,
        thread_id: &str,
        max: u32,
    ) -> Result<Vec<Email>, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.thread_messages(&email, thread_id, max).await;
        }
        // Composio's GMAIL_FETCH_MESSAGE_BY_THREAD_ID returns every message in
        // the thread in one shot (a thread is small relative to the inbox, so
        // no pagination is needed). We trim to the last `max` here and let the
        // prompt layer apply the hard char cap.
        // No inline user_id: it is NOT a harmless duplicate of the envelope
        // user_id — the tool forwards it as the Gmail API `users/<id>/…` path
        // segment, and a Composio entity id there 403s with "Delegation
        // denied", killing thread context entirely. Verified live 2026-07-08.
        let args = serde_json::json!({
            "thread_id": thread_id,
        });
        let v = self
            .execute("GMAIL_FETCH_MESSAGE_BY_THREAD_ID", entity_id, args)
            .await?;
        let parsed: FetchResp =
            serde_json::from_value(v).map_err(|e| GmailError::Decode(e.to_string()))?;
        let mut msgs: Vec<Email> = parsed
            .data
            .messages
            .into_iter()
            .filter_map(|m| m.into_email(entity_id))
            .collect();
        // Keep only the last `max` messages, preserving chronological order.
        // `max == 0` means no trim, not "keep none": `fetch_thread_subject`
        // relies on it to see the message the thread was started under (#651).
        if max > 0 && msgs.len() > max as usize {
            let drop = msgs.len() - max as usize;
            msgs.drain(0..drop);
        }
        Ok(msgs)
    }

    async fn create_draft(
        &self,
        entity_id: &str,
        to: &str,
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
    ) -> Result<String, GmailError> {
        // Full logic (incl. the multi-recipient split for `recipient_email` /
        // `extra_recipients`, #439) lives in the inherent attachment-aware
        // variant (#417).
        self.create_draft_with_attachment(entity_id, to, subject, body, thread_id, &[], &[], &[])
            .await
    }

    async fn create_draft_with_cc(
        &self,
        entity_id: &str,
        to: &str,
        cc: &[String],
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
    ) -> Result<String, GmailError> {
        self.create_draft_with_attachment(entity_id, to, subject, body, thread_id, &[], cc, &[])
            .await
    }

    /// `GMAIL_CREATE_EMAIL_DRAFT` has no raw-MIME input, so the compose key
    /// goes in as an `extra_headers` argument. A tool shape that drops it
    /// degrades to pre-#2388 behaviour (the lookup finds nothing and the
    /// compose is drafted), never to a wrong adoption.
    async fn create_keyed_draft(
        &self,
        entity_id: &str,
        to: &str,
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
        compose_key: &str,
    ) -> Result<String, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            let spec = crate::google::DraftSpec { to, subject, body, thread_id, compose_key: Some(compose_key), ..Default::default() };
            return g.create_draft(&email, spec).await;
        }
        // A queued compose carries no attachments and no Cc, so this builds
        // the narrow argument set create_draft_with_attachment does not.
        let recipients = split_recipients(to);
        let (first, rest) = recipients.split_first().ok_or_else(|| GmailError::Invalid(format!("no recipient address in {to:?}")))?;
        let mut args = serde_json::json!({
            "recipient_email": first,
            "subject": subject,
            "body": crate::draft_body::plaintext(body),
            "is_html": false,
            "extra_headers": { COMPOSE_KEY_HEADER: compose_key },
        });
        if !rest.is_empty() {
            args["extra_recipients"] = serde_json::json!(rest);
        }
        if let Some(t) = thread_id {
            args["thread_id"] = serde_json::Value::String(t.to_string());
        }
        let v = self.execute("GMAIL_CREATE_EMAIL_DRAFT", entity_id, args).await?;
        find_string_field(&v, &["draft_id", "draftId", "id"])
            .ok_or_else(|| GmailError::Decode(format!("missing draft id in response: {v}")))
    }

    /// `GMAIL_LIST_DRAFTS` in verbose mode is the only Composio tool that
    /// returns a draft's headers, which is where the compose key lives.
    async fn find_compose_drafts(
        &self,
        entity_id: &str,
        identity: &ComposeIdentity<'_>,
    ) -> Result<Vec<DraftCandidate>, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.compose_draft_candidates(&email, identity).await;
        }
        // No inline user_id — see resolve_thread_id for why.
        let mut args = serde_json::json!({ "max_results": 100, "verbose": true });
        if let Some(q) = compose_candidate_query(identity) {
            args["query"] = serde_json::Value::String(q);
        }
        let v = self.execute("GMAIL_LIST_DRAFTS", entity_id, args).await?;
        let listed = v.pointer("/data/drafts").and_then(serde_json::Value::as_array);
        Ok(listed
            .into_iter()
            .flatten()
            .filter_map(draft_candidate)
            .filter(|c| c.could_be(identity))
            .take(MAX_DRAFT_CANDIDATES)
            .collect())
    }

    async fn send_draft(
        &self,
        entity_id: &str,
        draft_id: &str,
    ) -> Result<Option<String>, GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.send_draft(&email, draft_id).await;
        }
        let args = serde_json::json!({ "draft_id": draft_id });
        let v = self.execute("GMAIL_SEND_DRAFT", entity_id, args).await?;
        // Gmail's drafts.send returns the resulting Message resource, so `id`
        // here is the SENT message's id (not the draft's — that one is
        // consumed by the send). Key order matters: prefer the explicit
        // message-id spellings before falling back to a bare `id`.
        const SENT_ID_KEYS: &[&str] = &["message_id", "messageId", "id"];
        let sent_id = find_string_field(&v, SENT_ID_KEYS);
        if sent_id.is_none() {
            // Not fatal — the mail went out. But self-send recognition now
            // leans on the thread+time fallback, so make the gap visible.
            tracing::warn!(
                draft_id,
                "GMAIL_SEND_DRAFT returned no message id; \
                 falling back to thread-proximity self-send detection (#449)"
            );
        }
        Ok(sent_id)
    }

    async fn delete_draft(&self, entity_id: &str, draft_id: &str) -> Result<(), GmailError> {
        if let Some(route) = self.google_route(entity_id) {
            let (g, email) = route?;
            return g.delete_draft(&email, draft_id).await;
        }
        let args = serde_json::json!({ "draft_id": draft_id });
        self.execute("GMAIL_DELETE_DRAFT", entity_id, args).await?;
        Ok(())
    }

    async fn update_draft(
        &self,
        entity_id: &str,
        draft_id: &str,
        to: &str,
        subject: &str,
        body: &str,
        thread_id: Option<&str>,
    ) -> Result<String, GmailError> {
        // Google has a real `drafts.update`; Composio keeps the trait's
        // create-then-delete default. Both land in the inherent variant.
        self.update_draft_with_attachment(
            entity_id, draft_id, to, subject, body, thread_id, &[], &[], &[],
        )
        .await
    }
}
