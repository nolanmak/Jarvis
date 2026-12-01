//! #3112 — Discord DM / subscribed-channel live source for the
//! approval-card conversation view.
//!
//! Reads the card's channel through the owner's own session, newest first
//! with `before=`, so the owner's messages (`from_me`) come back alongside
//! the contact's.

use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_channel_core::conversation_view::{ConversationSource, SourceError, SourceRequest};
use augmentagent_store::conversation_context::{parse_source_timestamp_ms, ViewMessage};

use crate::api::{DiscordClient, DiscordError};
use crate::types::Message;
use crate::ACCOUNT_ENTITY_ID_PREFIX;

/// At most this many API pages (100 messages each) per fetch.
const MAX_PAGES: usize = 3;
const PAGE_SIZE: usize = 100;
/// Discord's epoch (2015-01-01T00:00:00Z) in Unix milliseconds.
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

pub struct DiscordConversationSource {
    client: Arc<DiscordClient>,
}

impl DiscordConversationSource {
    pub fn new(client: Arc<DiscordClient>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl ConversationSource for DiscordConversationSource {
    async fn fetch(&self, request: &SourceRequest) -> Result<Vec<ViewMessage>, SourceError> {
        let owner = self.client.user_id().to_string();
        // Exact scope: the card must belong to the signed-in account.
        if request.account_id.as_deref() != Some(&format!("{ACCOUNT_ENTITY_ID_PREFIX}:{owner}")) {
            return Err(SourceError::Unavailable("account not signed in".into()));
        }
        let mut before = snowflake_before(request.before_ms);
        let mut out = Vec::new();
        for _ in 0..MAX_PAGES {
            let want = request.limit.saturating_sub(out.len()).min(PAGE_SIZE);
            if want == 0 {
                break;
            }
            let page = self
                .client
                .fetch_messages_before(&request.thread_id, before.as_deref(), want as u32)
                .await
                .map_err(map_error)?;
            let short = page.len() < want;
            // Newest first: the last one is the next page's cursor.
            before = page.last().map(|m| m.id.clone());
            out.extend(page.iter().filter_map(|m| view_message(m, request, &owner)));
            if short || before.is_none() {
                break;
            }
        }
        out.sort_by_key(|m| m.timestamp_ms);
        if out.len() > request.limit {
            out.drain(..out.len() - request.limit);
        }
        Ok(out)
    }
}

fn view_message(m: &Message, request: &SourceRequest, owner: &str) -> Option<ViewMessage> {
    // 0 = a plain message, 19 = a reply; the rest are joins, pins, calls, …
    if !matches!(m.message_type, 0 | 19) || m.channel_id != request.thread_id {
        return None;
    }
    let ts = parse_source_timestamp_ms(&m.timestamp)?;
    if ts >= request.before_ms {
        return None;
    }
    let mut body = m.content.trim().to_string();
    for a in &m.attachments {
        if !body.is_empty() {
            body.push('\n');
        }
        if a.is_image_like() {
            body.push_str("[photo]");
        } else {
            body.push_str(&format!("[attachment: {}]", a.filename));
        }
    }
    if body.is_empty() {
        body = "[non-text message]".into();
    }
    Some(ViewMessage {
        is_trigger: m.id == request.trigger_message_id,
        from_me: m.author.id == owner,
        sender: format!("{} <discord:{}>", m.author.display_label(), m.author.id),
        body,
        timestamp_ms: ts,
        message_id: m.id.clone(),
    })
}

/// The smallest snowflake at `before_ms`: every message older than that
/// instant has a smaller id, so `before=` it is "strictly older".
fn snowflake_before(before_ms: i64) -> Option<String> {
    if before_ms == i64::MAX {
        return None;
    }
    let since_epoch = before_ms.saturating_sub(DISCORD_EPOCH_MS).max(0) as u64;
    Some((since_epoch << 22).to_string())
}

fn map_error(e: DiscordError) -> SourceError {
    match e {
        DiscordError::AuthExpired => SourceError::AuthExpired,
        DiscordError::RateLimited { .. } => SourceError::RateLimited,
        DiscordError::Server { status: 403, .. } => {
            SourceError::Unavailable("no access to this channel".into())
        }
        DiscordError::Http(h) if h.is_timeout() || h.is_connect() => {
            SourceError::Unavailable(format!("network: {h}"))
        }
        other => SourceError::Other(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::DiscordAuth;
    use serde_json::json;

    const OWNER: &str = "900";

    fn client(url: String) -> Arc<DiscordClient> {
        Arc::new(DiscordClient::with_base_url(
            DiscordAuth {
                user_id: OWNER.into(),
                token: "test-token".into(),
                super_properties_b64: "e30=".into(),
                user_agent: "test-agent".into(),
            },
            url,
        ))
    }

    fn request(before_ms: i64, limit: usize) -> SourceRequest {
        SourceRequest {
            platform: "discord".into(),
            account_id: Some(format!("discord:{OWNER}")),
            thread_id: "C1".into(),
            trigger_message_id: "30".into(),
            before_ms,
            limit,
        }
    }

    fn msg(id: &str, author: &str, content: &str, at: &str) -> serde_json::Value {
        json!({"id": id, "channel_id": "C1", "type": 0, "content": content, "timestamp": at,
               "author": {"id": author, "username": format!("user{author}")}})
    }

    #[tokio::test]
    async fn dm_history_oldest_first_with_owner_marked() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("GET", "/channels/C1/messages?limit=50")
            .with_body(
                json!([
                    msg("30", "7", "Friday?", "2026-08-14T09:30:00+00:00"),
                    {"id": "25", "channel_id": "C1", "type": 7, "content": "", "timestamp": "2026-08-13T13:00:00+00:00",
                     "author": {"id": "7", "username": "u"}},
                    msg("20", OWNER, "Sure", "2026-08-13T12:00:00+00:00"),
                    {"id": "10", "channel_id": "C1", "type": 0, "content": "", "timestamp": "2026-08-12T17:02:00+00:00",
                     "author": {"id": "7", "username": "u"},
                     "attachments": [{"id": "a", "filename": "pic.png", "url": "https://x", "size": 1}]}
                ])
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let got = DiscordConversationSource::new(client(server.url()))
            .fetch(&request(i64::MAX, 50))
            .await
            .unwrap();
        m.assert_async().await;
        let ids: Vec<_> = got.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(ids, ["10", "20", "30"], "system message dropped, oldest first");
        assert_eq!(got.iter().map(|m| m.from_me).collect::<Vec<_>>(), [false, true, false]);
        assert_eq!(got[0].body, "[photo]");
        assert!(got[2].is_trigger);
    }

    #[tokio::test]
    async fn paging_sends_before_and_follows_the_oldest_id() {
        let before_ms = parse_source_timestamp_ms("2026-08-14T00:00:00Z").unwrap();
        let snowflake = snowflake_before(before_ms).unwrap();
        let mut server = mockito::Server::new_async().await;
        let page: Vec<_> = (0..100)
            .map(|i| msg(&format!("{}", 1000 - i), "7", "x", "2026-08-13T00:00:00+00:00"))
            .collect();
        let first = server
            .mock("GET", format!("/channels/C1/messages?limit=100&before={snowflake}").as_str())
            .with_body(json!(page).to_string())
            .expect(1)
            .create_async()
            .await;
        let second = server
            .mock("GET", "/channels/C1/messages?limit=20&before=901")
            .with_body(json!([msg("900", OWNER, "old", "2026-08-12T00:00:00+00:00")]).to_string())
            .expect(1)
            .create_async()
            .await;
        let got = DiscordConversationSource::new(client(server.url()))
            .fetch(&request(before_ms, 120))
            .await
            .unwrap();
        first.assert_async().await;
        second.assert_async().await;
        assert_eq!(got.len(), 101);
        assert!(got[0].from_me && got[0].body == "old");
    }

    #[tokio::test]
    async fn failures_map_to_source_errors() {
        for (status, want) in [(401, SourceError::AuthExpired), (403, SourceError::Unavailable("no access to this channel".into()))] {
            let mut server = mockito::Server::new_async().await;
            let m = server
                .mock("GET", "/channels/C1/messages?limit=50")
                .with_status(status)
                .expect(1)
                .create_async()
                .await;
            let err = DiscordConversationSource::new(client(server.url()))
                .fetch(&request(i64::MAX, 50))
                .await
                .unwrap_err();
            m.assert_async().await;
            assert_eq!(err, want);
        }
    }

    #[tokio::test]
    async fn another_account_is_never_read() {
        let source = DiscordConversationSource::new(client("http://127.0.0.1:9".into()));
        let mut req = request(i64::MAX, 50);
        req.account_id = Some("discord:someone-else".into());
        assert!(matches!(source.fetch(&req).await, Err(SourceError::Unavailable(_))));
    }

    #[test]
    fn snowflake_bound_is_strictly_before() {
        // Discord's documented example: 175928847299117063 was minted at
        // 1462015105796 ms; the bound at that instant sits below it.
        let at = snowflake_before(1_462_015_105_796).unwrap().parse::<u64>().unwrap();
        assert!(at <= 175_928_847_299_117_063 && at > 175_928_847_299_117_063 - (1 << 22));
        assert_eq!(snowflake_before(i64::MAX), None);
    }
}
