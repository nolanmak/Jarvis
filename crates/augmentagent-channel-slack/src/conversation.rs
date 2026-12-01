//! #3112 — Slack live source for the approval-card conversation view.
//!
//! Reads through the owner's own Composio user connection for the card's
//! workspace, so the owner's messages (`from_me`) come back alongside the
//! contact's. A card whose trigger sits inside a thread reads that thread
//! (`conversations.replies` on the parent); any other card reads the
//! conversation's history before the requested point.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_channel_core::conversation_view::{ConversationSource, SourceError, SourceRequest};
use augmentagent_store::conversation_context::ViewMessage;
use augmentagent_store::slack_ingest::ts_to_ms;
use augmentagent_store::Store;

use crate::api::{SlackClient, SlackError};
use crate::types::SlackMessage;
use crate::ACCOUNT_ENTITY_ID_PREFIX;

/// At most this many API pages per fetch.
const MAX_PAGES: usize = 3;

/// Subtypes that are still a person's message (everything else is a join,
/// a topic change, a pin, …).
const MESSAGE_SUBTYPES: &[&str] = &["thread_broadcast", "file_share", "me_message"];

pub struct SlackConversationSource {
    /// Connected workspaces by Slack `team_id`.
    workspaces: HashMap<String, Arc<SlackClient>>,
    store: Arc<Store>,
}

impl SlackConversationSource {
    pub fn new(workspaces: HashMap<String, Arc<SlackClient>>, store: Arc<Store>) -> Self {
        Self { workspaces, store }
    }

    /// The workspace client the card's `accountEntityId` names:
    /// `slack:team:<team_id>`, or the legacy `slack:<owner user id>`.
    fn workspace(&self, account_id: &str) -> Option<&Arc<SlackClient>> {
        let rest = account_id.strip_prefix(ACCOUNT_ENTITY_ID_PREFIX)?.strip_prefix(':')?;
        if let Some(team_id) = rest.strip_prefix("team:") {
            return self.workspaces.get(team_id);
        }
        let mut by_user = self.workspaces.values().filter(|c| c.auth().user_id == rest);
        match (by_user.next(), by_user.next()) {
            (Some(client), None) => Some(client),
            _ => None,
        }
    }

    /// The parent `ts` when the trigger is a reply inside a thread.
    fn thread_parent(&self, request: &SourceRequest) -> Option<String> {
        let trigger_ts = request
            .trigger_message_id
            .strip_prefix(&format!("{}:", request.thread_id))?;
        let ledger = self
            .store
            .slack_ledger_row(&request.trigger_message_id)
            .ok()
            .flatten()
            .filter(|r| r.channel_id == request.thread_id)
            .and_then(|r| r.thread_ts);
        let target = || {
            self.store
                .slack_send_target(&request.trigger_message_id)
                .ok()
                .flatten()
                .filter(|t| t.channel_id == request.thread_id)
                .and_then(|t| t.thread_ts)
        };
        ledger
            .or_else(target)
            .filter(|parent| !parent.is_empty() && parent != trigger_ts)
    }
}

#[async_trait]
impl ConversationSource for SlackConversationSource {
    async fn fetch(&self, request: &SourceRequest) -> Result<Vec<ViewMessage>, SourceError> {
        let account = request.account_id.as_deref().unwrap_or_default();
        let client = self
            .workspace(account)
            .ok_or_else(|| SourceError::Unavailable("workspace not connected".into()))?;
        let owner = client.auth().user_id.clone();
        let parent = self.thread_parent(request);
        let latest = (request.before_ms < i64::MAX).then(|| ms_to_ts(request.before_ms));
        let mut cursor: Option<String> = None;
        let mut out: Vec<ViewMessage> = Vec::new();
        for _ in 0..MAX_PAGES {
            let (page, next) = client
                .fetch_conversation_page(
                    &request.thread_id,
                    parent.as_deref(),
                    latest.as_deref(),
                    cursor.as_deref(),
                    request.limit.min(200) as u32,
                )
                .await
                .map_err(map_error)?;
            out.extend(page.iter().filter_map(|m| view_message(m, request, &owner)));
            // History comes newest first, so one page holds the newest
            // `limit`; a thread comes oldest first and needs its later pages.
            if parent.is_none() || next.is_none() {
                break;
            }
            cursor = next;
        }
        out.sort_by_key(|m| m.timestamp_ms);
        out.dedup_by(|a, b| a.message_id == b.message_id);
        if out.len() > request.limit {
            out.drain(..out.len() - request.limit);
        }
        Ok(out)
    }

    fn open_link(&self, request: &SourceRequest) -> Option<String> {
        let client = self.workspace(request.account_id.as_deref()?)?;
        Some(format!(
            "https://app.slack.com/client/{}/{}",
            client.auth().team_id,
            request.thread_id
        ))
    }
}

fn view_message(m: &SlackMessage, request: &SourceRequest, owner: &str) -> Option<ViewMessage> {
    if m.subtype
        .as_deref()
        .is_some_and(|s| !MESSAGE_SUBTYPES.contains(&s))
    {
        return None;
    }
    let ts = ts_to_ms(&m.ts)?;
    if ts >= request.before_ms {
        return None;
    }
    let author = m.user.clone().or_else(|| m.bot_id.clone()).unwrap_or_default();
    let label = m
        .username
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| author.clone());
    let message_id = format!("{}:{}", request.thread_id, m.ts);
    let body = match m.text.trim() {
        "" if m.subtype.as_deref() == Some("file_share") => "[file]".to_string(),
        "" => "[non-text message]".to_string(),
        text => text.to_string(),
    };
    Some(ViewMessage {
        is_trigger: message_id == request.trigger_message_id,
        from_me: !owner.is_empty() && m.user.as_deref() == Some(owner),
        sender: format!("{label} <slack:{author}>"),
        body,
        timestamp_ms: ts,
        message_id,
    })
}

/// Milliseconds → a Slack `ts` (`secs.micros`).
fn ms_to_ts(ms: i64) -> String {
    format!("{}.{:03}000", ms.div_euclid(1000), ms.rem_euclid(1000))
}

fn map_error(e: SlackError) -> SourceError {
    let text = e.to_string();
    let lower = text.to_ascii_lowercase();
    if ["invalid_auth", "not_authed", "token_revoked", "token_expired", "account_inactive", "401", "unauthorized"]
        .iter()
        .any(|k| lower.contains(k))
    {
        SourceError::AuthExpired
    } else if lower.contains("ratelimited") || lower.contains("rate limit") || lower.contains("429") {
        SourceError::RateLimited
    } else if let SlackError::Http(h) = &e {
        if h.is_timeout() || h.is_connect() {
            SourceError::Unavailable(format!("network: {h}"))
        } else {
            SourceError::Other(text)
        }
    } else {
        SourceError::Other(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::SlackAuth;
    use mockito::Matcher;
    use serde_json::json;

    fn auth() -> SlackAuth {
        SlackAuth {
            entity_id: "eid".into(),
            connection_id: "cid".into(),
            team_id: "T1".into(),
            team_name: "Test".into(),
            user_id: "UOWNER".into(),
            composio_api_key: "ckak_test".into(),
        }
    }

    fn store() -> (Arc<Store>, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        (Arc::new(Store::open(file.path()).unwrap()), file)
    }

    fn source(url: String, store: Arc<Store>) -> SlackConversationSource {
        let mut ws = HashMap::new();
        ws.insert("T1".to_string(), Arc::new(SlackClient::with_base_url(auth(), url)));
        SlackConversationSource::new(ws, store)
    }

    fn request(trigger: &str, before_ms: i64, limit: usize) -> SourceRequest {
        SourceRequest {
            platform: "slack".into(),
            account_id: Some("slack:team:T1".into()),
            thread_id: "D1".into(),
            trigger_message_id: trigger.into(),
            before_ms,
            limit,
        }
    }

    fn ok(messages: serde_json::Value, next: &str) -> String {
        json!({"successful": true, "data": {"messages": messages,
            "response_metadata": {"next_cursor": next}}})
        .to_string()
    }

    #[tokio::test]
    async fn dm_history_oldest_first_with_owner_marked() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("POST", "/api/v3/tools/execute/SLACK_FETCH_CONVERSATION_HISTORY")
            .match_body(Matcher::PartialJson(json!({"user_id": "eid",
                "arguments": {"channel": "D1", "limit": 50}})))
            .with_body(ok(json!([
                {"type": "message", "user": "U2", "text": "you around?", "ts": "1700000300.000100"},
                {"type": "message", "subtype": "channel_join", "user": "U2", "ts": "1700000250.000000"},
                {"type": "message", "user": "UOWNER", "text": "yes", "ts": "1700000200.000000"},
                {"type": "message", "user": "U2", "text": "hi", "ts": "1700000100.000000"}
            ]), ""))
            .expect(1)
            .create_async()
            .await;
        let (store, _f) = store();
        let got = source(server.url(), store)
            .fetch(&request("D1:1700000300.000100", i64::MAX, 50))
            .await
            .unwrap();
        m.assert_async().await;
        let ids: Vec<_> = got.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(ids, ["D1:1700000100.000000", "D1:1700000200.000000", "D1:1700000300.000100"]);
        assert_eq!(got.iter().map(|m| m.from_me).collect::<Vec<_>>(), [false, true, false]);
        assert!(got[2].is_trigger);
        assert_eq!(got[2].sender, "U2 <slack:U2>");
    }

    #[tokio::test]
    async fn paging_asks_slack_for_messages_before_the_point() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("POST", "/api/v3/tools/execute/SLACK_FETCH_CONVERSATION_HISTORY")
            .match_body(Matcher::PartialJson(json!({"arguments": {
                "latest": "1700000200.000000", "inclusive": false, "limit": 1}})))
            .with_body(ok(json!([
                {"type": "message", "user": "U2", "text": "hi", "ts": "1700000100.000000"}
            ]), ""))
            .expect(1)
            .create_async()
            .await;
        let (store, _f) = store();
        let got = source(server.url(), store)
            .fetch(&request("D1:1700000300.000100", 1_700_000_200_000, 1))
            .await
            .unwrap();
        m.assert_async().await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].body, "hi");
    }

    #[tokio::test]
    async fn a_threaded_trigger_reads_the_thread_across_pages() {
        let mut server = mockito::Server::new_async().await;
        let first = server
            .mock("POST", "/api/v3/tools/execute/SLACK_FETCH_MESSAGE_THREAD_FROM_A_CONVERSATION")
            .match_body(Matcher::PartialJson(json!({"arguments": {"channel": "D1", "ts": "1700000000.000000"}})))
            .match_request(|r| !r.utf8_lossy_body().unwrap_or_default().contains("cursor"))
            .with_body(ok(json!([
                {"type": "message", "user": "U2", "text": "parent", "ts": "1700000000.000000"},
                {"type": "message", "user": "UOWNER", "text": "mine", "ts": "1700000010.000000"}
            ]), "c2"))
            .expect(1)
            .create_async()
            .await;
        let second = server
            .mock("POST", "/api/v3/tools/execute/SLACK_FETCH_MESSAGE_THREAD_FROM_A_CONVERSATION")
            .match_body(Matcher::PartialJson(json!({"arguments": {"cursor": "c2"}})))
            .with_body(ok(json!([
                {"type": "message", "user": "U2", "text": "reply", "ts": "1700000020.000000",
                 "thread_ts": "1700000000.000000"}
            ]), ""))
            .expect(1)
            .create_async()
            .await;
        let (store, _f) = store();
        store
            .record_slack_send_target(&crate::contact::ingested_reply_target(
                "D1:1700000020.000000",
                "T1",
                "D1",
                "DM with U2",
                "1700000020.000000",
                Some("1700000000.000000"),
            ))
            .unwrap();
        let got = source(server.url(), store)
            .fetch(&request("D1:1700000020.000000", i64::MAX, 50))
            .await
            .unwrap();
        first.assert_async().await;
        second.assert_async().await;
        let bodies: Vec<_> = got.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["parent", "mine", "reply"]);
        assert!(got[1].from_me && got[2].is_trigger);
    }

    #[tokio::test]
    async fn auth_and_rate_limit_failures_map_without_retry() {
        for (status, body, want) in [
            (200, json!({"successful": false, "error": "invalid_auth"}).to_string(), SourceError::AuthExpired),
            (429, "slow down".to_string(), SourceError::RateLimited),
        ] {
            let mut server = mockito::Server::new_async().await;
            let m = server
                .mock("POST", "/api/v3/tools/execute/SLACK_FETCH_CONVERSATION_HISTORY")
                .with_status(status)
                .with_body(body)
                .expect(1)
                .create_async()
                .await;
            let (store, _f) = store();
            let err = source(server.url(), store)
                .fetch(&request("D1:1.0", i64::MAX, 50))
                .await
                .unwrap_err();
            m.assert_async().await;
            assert_eq!(err, want);
        }
    }

    #[tokio::test]
    async fn another_workspace_is_never_read() {
        let (store, _f) = store();
        let source = source("http://127.0.0.1:9".into(), store);
        let mut req = request("D1:1.0", i64::MAX, 50);
        req.account_id = Some("slack:team:T9".into());
        assert!(matches!(source.fetch(&req).await, Err(SourceError::Unavailable(_))));
        // The legacy owner-user form still resolves to its workspace.
        assert!(source.workspace("slack:UOWNER").is_some());
        assert!(source.workspace("slack:USOMEONE").is_none());
    }

    #[test]
    fn open_link_names_the_workspace_and_conversation() {
        let (store, _f) = store();
        let source = source("http://127.0.0.1:9".into(), store);
        assert_eq!(
            source.open_link(&request("D1:1.0", 0, 1)).as_deref(),
            Some("https://app.slack.com/client/T1/D1")
        );
    }

    #[test]
    fn ms_to_ts_is_exact() {
        assert_eq!(ms_to_ts(1_700_000_200_123), "1700000200.123000");
        assert_eq!(ts_to_ms(&ms_to_ts(1_700_000_200_123)), Some(1_700_000_200_123));
    }
}
