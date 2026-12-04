//! Conversation view live source for SocialAPI.ai DM threads (#3114).
//!
//! One `emails.platform` value (`socialapi`) carries every network the
//! provider fronts (Instagram business, Facebook Messenger, ...); the
//! conversation id alone names the thread, so one source serves them all.
//! The provider states each message's direction, which is the owner's
//! `from_me`. One request per read (the newest page, which is all
//! [`SocialApiClient::list_messages`] returns); older messages come from
//! storage. Own-post comment cards share the platform but their thread is a
//! post, not a DM conversation, so they are left to the stored view.

use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_channel_core::conversation_view::{
    ConversationSource, ConversationViewMessage, SourceError, SourceRequest,
};
use augmentagent_channel_core::trigger::kind as work_item_kind;
use augmentagent_store::rusqlite::OptionalExtension;
use augmentagent_store::Store;
use tracing::warn;

use crate::client::{ClientError, SocialApiClient};
use crate::types::DmMessage;
use crate::PLATFORM;

pub struct SocialApiConversationSource {
    client: Arc<SocialApiClient>,
    store: Arc<Store>,
}

impl SocialApiConversationSource {
    pub fn new(client: Arc<SocialApiClient>, store: Arc<Store>) -> Self {
        Self { client, store }
    }

    /// The trigger row's kind: only a DM card has a conversation to read.
    fn trigger_kind(&self, message_id: &str) -> Option<String> {
        self.store
            .with_conn(|c| {
                c.query_row(
                    "SELECT kind FROM emails WHERE messageId = ?1 AND platform = ?2",
                    [message_id, PLATFORM],
                    |r| r.get(0),
                )
                .optional()
            })
            .unwrap_or_else(|e| {
                warn!("conversation view: socialapi trigger lookup failed: {e}");
                None
            })
    }
}

fn source_error(error: &anyhow::Error) -> SourceError {
    match error.downcast_ref::<ClientError>() {
        Some(ClientError::Api { status, .. }) => match status.as_u16() {
            401 | 403 => SourceError::AuthExpired,
            429 => SourceError::RateLimited,
            code => SourceError::Unavailable(format!("HTTP {code}")),
        },
        Some(ClientError::Http(e)) if e.is_timeout() => {
            SourceError::Unavailable("timed out".into())
        }
        Some(ClientError::Http(_)) => SourceError::Unavailable("network error".into()),
        Some(ClientError::Decode(_)) => {
            SourceError::Other("unexpected response from SocialAPI".into())
        }
        None => SourceError::Other(error.to_string()),
    }
}

fn view_message(m: DmMessage) -> Option<ConversationViewMessage> {
    let timestamp_ms = chrono::DateTime::parse_from_rfc3339(m.created_at.trim())
        .ok()?
        .timestamp_millis();
    let text = m.text.trim();
    let attachment = m
        .attachment_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    let body = match (text.is_empty(), attachment) {
        (true, false) => return None,
        (true, true) => "[attachment]".to_string(),
        (false, true) => format!("{text} [attachment]"),
        (false, false) => text.to_string(),
    };
    let from_me = m.is_outgoing();
    let sender = [m.sender_name.trim(), m.sender_id.trim()]
        .into_iter()
        .find(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| if from_me { "me".into() } else { String::new() });
    Some(ConversationViewMessage {
        message_id: m.id,
        sender,
        body,
        timestamp_ms,
        from_me,
        is_trigger: false,
    })
}

#[async_trait]
impl ConversationSource for SocialApiConversationSource {
    async fn fetch(
        &self,
        request: &SourceRequest,
    ) -> Result<Vec<ConversationViewMessage>, SourceError> {
        if self.trigger_kind(&request.trigger_message_id).as_deref() != Some(work_item_kind::DM) {
            return Ok(Vec::new());
        }
        let id = request.thread_id.as_str();
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
        {
            return Err(SourceError::Other("not a SocialAPI conversation id".into()));
        }
        let messages = self
            .client
            .list_messages(id)
            .await
            .map_err(|e| source_error(&e))?;
        Ok(messages
            .into_iter()
            // Exact scope: a message naming another conversation is dropped.
            .filter(|m| m.conversation_id.is_empty() || m.conversation_id == id)
            .filter_map(view_message)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SocialApiAuth;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn seeded(kind: &str) -> (Arc<Store>, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = Arc::new(Store::open(file.path()).unwrap());
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO emails(messageId, threadId, fromEmail, subject, firstSeenAt, platform, kind, accountEntityId)
                     VALUES('m2', 'conv_1', 'Dana <socialapi:instagram:dana>', 's', 0, 'socialapi', ?1, 'acc_1')",
                    [kind],
                )
            })
            .unwrap();
        (store, file)
    }

    fn source(server: &MockServer, store: Arc<Store>) -> SocialApiConversationSource {
        let client =
            SocialApiClient::with_base_url(SocialApiAuth::new("sk_test_key"), server.uri());
        SocialApiConversationSource::new(Arc::new(client), store)
    }

    fn request() -> SourceRequest {
        SourceRequest {
            platform: "socialapi".into(),
            account_id: Some("acc_1".into()),
            thread_id: "conv_1".into(),
            trigger_message_id: "m2".into(),
            before_ms: i64::MAX,
            limit: 51,
        }
    }

    #[tokio::test]
    async fn reads_the_conversation_with_owner_messages() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/inbox/conversations/conv_1/messages"))
            .and(header("authorization", "Bearer sk_test_key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id":"m3","conversation_id":"conv_1","direction":"incoming","text":"",
                 "attachment_url":"https://cdn.example/reel","sender_name":"dana","created_at":"2026-11-30T10:03:00Z"},
                {"id":"m2","conversation_id":"conv_1","direction":"incoming","text":"still on for friday?",
                 "sender_name":"dana","created_at":"2026-11-30T10:02:00Z"},
                {"id":"m1","conversation_id":"conv_1","direction":"outgoing","text":"see you then",
                 "sender_name":"","created_at":"2026-11-30T10:01:00Z"},
                {"id":"x9","conversation_id":"conv_other","direction":"incoming","text":"elsewhere",
                 "created_at":"2026-11-30T10:00:00Z"}
            ]})))
            .expect(1)
            .mount(&server)
            .await;
        let (store, _file) = seeded("dm");
        let rows = source(&server, store).fetch(&request()).await.unwrap();
        let got: Vec<_> = rows
            .iter()
            .map(|m| {
                (
                    m.message_id.as_str(),
                    m.sender.as_str(),
                    m.body.as_str(),
                    m.from_me,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("m3", "dana", "[attachment]", false),
                ("m2", "dana", "still on for friday?", false),
                ("m1", "me", "see you then", true),
            ]
        );
        assert_eq!(rows[2].timestamp_ms, 1_796_032_860_000);
    }

    #[tokio::test]
    async fn errors_map_without_retry() {
        for (status, want) in [
            (401, SourceError::AuthExpired),
            (429, SourceError::RateLimited),
            (503, SourceError::Unavailable("HTTP 503".into())),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let (store, _file) = seeded("dm");
            assert_eq!(source(&server, store).fetch(&request()).await, Err(want));
        }
    }

    #[tokio::test]
    async fn comment_cards_and_bad_ids_make_no_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let (store, _file) = seeded(work_item_kind::OWN_POST_COMMENT);
        assert_eq!(
            source(&server, store).fetch(&request()).await,
            Ok(Vec::new())
        );

        let (store, _file) = seeded("dm");
        let mut bad = request();
        bad.thread_id = "conv_1/../../accounts".into();
        assert!(source(&server, store).fetch(&bad).await.is_err());
    }
}
