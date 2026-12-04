//! #3109 — Gmail live source for the approval-card conversation view.
//!
//! One `users.threads.get` (through [`GmailApi::fetch_thread_messages`], which
//! routes Composio and Google-connected mailboxes alike) returns the whole
//! thread, sent mail included, so the owner's own replies show next to the
//! message the draft answers. A message is the owner's when its sender is
//! one of the owner's connected mailbox addresses.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_channel_core::conversation_view::{ConversationSource, SourceError, SourceRequest};
use augmentagent_store::conversation_context::ViewMessage;
use augmentagent_store::Store;

use crate::gmail::{extract_bare_email, GmailApi, GmailError};
use crate::outbound::parse_rfc2822_or_ms;
use crate::sigextract::strip_quoted_reply;

pub struct GmailConversationSource {
    gmail: Arc<dyn GmailApi>,
    store: Arc<Store>,
}

impl GmailConversationSource {
    pub fn new(gmail: Arc<dyn GmailApi>, store: Arc<Store>) -> Self {
        Self { gmail, store }
    }

    /// The address of the mailbox `entity_id` names: the `gmail_accounts`
    /// row's, else the address a `google:<address>` entity carries.
    fn account_address(&self, entity_id: &str) -> Option<String> {
        let from_row = self
            .store
            .get_active_gmail_accounts()
            .ok()
            .and_then(|rows| rows.into_iter().find(|a| a.entity_id == entity_id))
            .map(|a| a.email)
            .filter(|e| !e.trim().is_empty());
        from_row
            .or_else(|| crate::google::email_of(entity_id).map(str::to_string))
            .map(|e| e.trim().to_ascii_lowercase())
    }

    /// Every address the owner sends from: all connected mailboxes, so a
    /// reply sent from another of the owner's accounts still reads as theirs.
    fn owner_addresses(&self, entity_id: &str) -> HashSet<String> {
        let mut out: HashSet<String> = self
            .store
            .get_active_gmail_accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| a.email.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        if let Some(own) = self.account_address(entity_id) {
            out.insert(own);
        }
        out
    }
}

#[async_trait]
impl ConversationSource for GmailConversationSource {
    async fn fetch(&self, request: &SourceRequest) -> Result<Vec<ViewMessage>, SourceError> {
        let entity_id = request
            .account_id
            .as_deref()
            .filter(|a| !a.is_empty())
            .ok_or_else(|| SourceError::Unavailable("no mailbox on this card".into()))?;
        // The poller's persisted cooldown: a throttled mailbox is not asked again.
        if let Ok(Some(_)) = self.store.gmail_fetch_cooldown_until(entity_id, now_ms()) {
            return Err(SourceError::RateLimited);
        }
        let thread = self
            .gmail
            .fetch_thread_messages(entity_id, &request.thread_id, 0)
            .await
            .map_err(map_error)?;
        let owner = self.owner_addresses(entity_id);
        let mut out: Vec<ViewMessage> = thread
            .into_iter()
            // Exact scope: a message of another thread or mailbox is dropped.
            .filter(|m| m.thread_id.as_deref().is_none_or(|t| t == request.thread_id))
            .filter(|m| m.account_entity_id.as_deref().is_none_or(|a| a == entity_id))
            .filter_map(|m| {
                let ts = parse_rfc2822_or_ms(&m.date);
                if ts <= 0 || ts >= request.before_ms {
                    return None;
                }
                let sender = extract_bare_email(&m.from).to_ascii_lowercase();
                Some(ViewMessage {
                    is_trigger: m.message_id == request.trigger_message_id,
                    from_me: owner.contains(&sender),
                    sender: m.from.clone(),
                    body: plain_body(&m.body, &m.attachments),
                    timestamp_ms: ts,
                    message_id: m.message_id,
                })
            })
            .collect();
        out.sort_by_key(|m| m.timestamp_ms);
        if out.len() > request.limit {
            out.drain(..out.len() - request.limit);
        }
        Ok(out)
    }

    fn open_link(&self, request: &SourceRequest) -> Option<String> {
        let address = self.account_address(request.account_id.as_deref()?)?;
        Some(gmail_thread_link(&address, &request.thread_id))
    }
}

/// "Open in Gmail" for one thread, in the right signed-in account.
pub fn gmail_thread_link(address: &str, thread_id: &str) -> String {
    format!("https://mail.google.com/mail/u/?authuser={address}#all/{thread_id}")
}

/// The message without the quoted history it repeats; attachments as labels.
fn plain_body(raw: &str, attachments: &[String]) -> String {
    let stripped = strip_quoted_reply(raw);
    let mut body = match stripped.trim() {
        "" => raw.trim().to_string(),
        s => s.to_string(),
    };
    for label in attachments {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&format!("[attachment: {label}]"));
    }
    body
}

fn map_error(e: GmailError) -> SourceError {
    match e {
        GmailError::RateLimited { .. } => SourceError::RateLimited,
        GmailError::Http(e) if e.is_timeout() || e.is_connect() => {
            SourceError::Unavailable(format!("network: {e}"))
        }
        GmailError::Http(e) => SourceError::Other(e.to_string()),
        GmailError::Composio { message }
        | GmailError::Google { message }
        | GmailError::Invalid(message) => classify(&message),
        GmailError::Decode(m) => SourceError::Other(format!("decode: {m}")),
    }
}

fn classify(message: &str) -> SourceError {
    let lower = message.to_ascii_lowercase();
    if ["revoked", "expired", "invalid_grant", "unauthorized", "401", "reconnect"]
        .iter()
        .any(|k| lower.contains(k))
    {
        SourceError::AuthExpired
    } else if lower.contains("429") || lower.contains("rate limit") {
        SourceError::RateLimited
    } else if lower.contains("direct client is unavailable") {
        SourceError::Unavailable(message.to_string())
    } else {
        SourceError::Other(message.to_string())
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::Email;
    use std::sync::Mutex;

    struct FakeGmail {
        thread: Vec<Email>,
        error: Mutex<Option<GmailError>>,
        calls: Mutex<Vec<(String, String, u32)>>,
    }

    #[async_trait]
    impl GmailApi for FakeGmail {
        async fn fetch_unread(&self, _: &str, _: u32) -> Result<Vec<Email>, GmailError> {
            Ok(Vec::new())
        }
        async fn fetch_with_query(&self, _: &str, _: &str, _: u32) -> Result<Vec<Email>, GmailError> {
            Ok(Vec::new())
        }
        async fn fetch_thread_messages(
            &self,
            entity_id: &str,
            thread_id: &str,
            max: u32,
        ) -> Result<Vec<Email>, GmailError> {
            self.calls.lock().unwrap().push((entity_id.into(), thread_id.into(), max));
            if let Some(e) = self.error.lock().unwrap().take() {
                return Err(e);
            }
            Ok(self.thread.clone())
        }
        async fn create_draft(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> Result<String, GmailError> {
            unreachable!()
        }
        async fn send_draft(&self, _: &str, _: &str) -> Result<Option<String>, GmailError> {
            unreachable!()
        }
        async fn delete_draft(&self, _: &str, _: &str) -> Result<(), GmailError> {
            unreachable!()
        }
    }

    fn mail(id: &str, from: &str, body: &str, date: &str) -> Email {
        Email {
            message_id: id.into(),
            thread_id: Some("T1".into()),
            from: from.into(),
            to: String::new(),
            cc: String::new(),
            attachments: Vec::new(),
            subject: "Venue".into(),
            body: body.into(),
            date: date.into(),
            account_entity_id: Some("ent-1".into()),
            platform: "gmail".into(),
            kind: "dm".into(),
        }
    }

    fn store_with_account() -> (Arc<Store>, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = Store::open(file.path()).unwrap();
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO gmail_accounts (id, connectionId, email, entityId, active, createdAt) \
                     VALUES ('a1', 'c1', 'Owner@Example.com', 'ent-1', 1, 0)",
                    [],
                )
            })
            .unwrap();
        (Arc::new(store), file)
    }

    fn request(before_ms: i64, limit: usize) -> SourceRequest {
        SourceRequest {
            platform: "gmail".into(),
            account_id: Some("ent-1".into()),
            thread_id: "T1".into(),
            trigger_message_id: "M3".into(),
            before_ms,
            limit,
        }
    }

    fn fake(thread: Vec<Email>) -> Arc<FakeGmail> {
        Arc::new(FakeGmail { thread, error: Mutex::new(None), calls: Mutex::new(Vec::new()) })
    }

    // Served newest first: the source orders by time itself.
    fn thread() -> Vec<Email> {
        vec![
            mail("M3", "Bob <bob@example.net>", "Friday works?\n\nOn Tue, Bob wrote:\n> old", "2026-08-14T09:30:00Z"),
            mail("M2", "Owner <owner@example.com>", "Yes, we can host.", "2026-08-13T12:00:00Z"),
            mail("M1", "Bob <bob@example.net>", "Can we use the venue?", "2026-08-12T17:02:00Z"),
        ]
    }

    #[tokio::test]
    async fn whole_thread_oldest_first_with_owner_marked() {
        let (store, _f) = store_with_account();
        let gmail = fake(thread());
        let source = GmailConversationSource::new(gmail.clone(), store);
        let got = source.fetch(&request(i64::MAX, 50)).await.unwrap();
        let ids: Vec<_> = got.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(ids, ["M1", "M2", "M3"]);
        assert_eq!(got.iter().map(|m| m.from_me).collect::<Vec<_>>(), [false, true, false]);
        assert!(got[2].is_trigger && !got[0].is_trigger);
        assert_eq!(got[2].body, "Friday works?", "quoted history is stripped");
        // The whole thread, on exactly this mailbox and thread.
        assert_eq!(gmail.calls.lock().unwrap().as_slice(), [("ent-1".into(), "T1".into(), 0)]);
    }

    #[tokio::test]
    async fn pages_strictly_before_and_keeps_the_newest() {
        let (store, _f) = store_with_account();
        let source = GmailConversationSource::new(fake(thread()), store);
        let m3 = parse_rfc2822_or_ms("2026-08-14T09:30:00Z");
        let got = source.fetch(&request(m3, 1)).await.unwrap();
        let ids: Vec<_> = got.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(ids, ["M2"], "newest message older than `before`, limit 1");
    }

    #[tokio::test]
    async fn drops_messages_of_another_thread_or_mailbox() {
        let (store, _f) = store_with_account();
        let mut other_thread = mail("X1", "a@example.net", "x", "2026-08-12T00:00:00Z");
        other_thread.thread_id = Some("T2".into());
        let mut other_box = mail("X2", "a@example.net", "x", "2026-08-12T00:00:00Z");
        other_box.account_entity_id = Some("ent-2".into());
        let source = GmailConversationSource::new(fake(vec![other_thread, other_box]), store);
        assert!(source.fetch(&request(i64::MAX, 50)).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn provider_failures_map_to_source_errors_without_retry() {
        let (store, _f) = store_with_account();
        let cases = [
            (
                GmailError::RateLimited { retry_after_ms: 1, retry_after: "1s".into(), log_id: "l".into() },
                SourceError::RateLimited,
            ),
            (
                GmailError::Invalid(
                    "Google access for a@b was revoked or expired (invalid_grant); reconnect it".into(),
                ),
                SourceError::AuthExpired,
            ),
            (
                GmailError::Composio { message: "GMAIL_FETCH → 401 Unauthorized: x".into() },
                SourceError::AuthExpired,
            ),
        ];
        for (err, want) in cases {
            let gmail = fake(thread());
            *gmail.error.lock().unwrap() = Some(err);
            let source = GmailConversationSource::new(gmail.clone(), store.clone());
            assert_eq!(source.fetch(&request(i64::MAX, 50)).await.unwrap_err(), want);
            assert_eq!(gmail.calls.lock().unwrap().len(), 1, "one call, no retry loop");
        }
    }

    #[tokio::test]
    async fn no_mailbox_on_the_card_is_unavailable_without_a_call() {
        let (store, _f) = store_with_account();
        let gmail = fake(thread());
        let source = GmailConversationSource::new(gmail.clone(), store);
        let mut req = request(i64::MAX, 50);
        req.account_id = None;
        assert!(matches!(source.fetch(&req).await, Err(SourceError::Unavailable(_))));
        assert!(gmail.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn open_link_names_the_cards_mailbox_and_thread() {
        let (store, _f) = store_with_account();
        let source = GmailConversationSource::new(fake(Vec::new()), store);
        assert_eq!(
            source.open_link(&request(0, 1)).as_deref(),
            Some("https://mail.google.com/mail/u/?authuser=owner@example.com#all/T1")
        );
        let mut google = request(0, 1);
        google.account_id = Some("google:me@example.org".into());
        assert_eq!(
            source.open_link(&google).as_deref(),
            Some("https://mail.google.com/mail/u/?authuser=me@example.org#all/T1")
        );
    }

    #[test]
    fn attachments_become_labels() {
        assert_eq!(
            plain_body("See attached", &["deck.pdf (application/pdf)".into()]),
            "See attached\n[attachment: deck.pdf (application/pdf)]"
        );
    }
}
