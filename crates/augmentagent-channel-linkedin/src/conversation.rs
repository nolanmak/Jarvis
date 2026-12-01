//! Conversation view live source for LinkedIn DMs (#3114).
//!
//! Reads one exact conversation through the archive reader: its membership
//! ([`ArchiveReader::conversation`], which also names the senders) and its
//! newest message pages ([`ArchiveReader::messages`]), the owner's own
//! messages flagged `from_me` against the owner's profile urn. At most
//! [`MAX_REQUESTS`] requests per read. Every request goes into the same
//! request ledger the archive importer writes, as a live read, and an
//! account the importer has deferred (Retry-After or a rejected session) is
//! not read at all. Nothing is retried; the view falls back to the stored
//! window with a reason.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_channel_core::conversation_view::{
    ConversationSource, ConversationViewMessage, SourceError, SourceRequest,
};
use augmentagent_store::Store;
use serde_json::Value;
use tracing::warn;

use crate::archive::{ArchiveError, ArchiveReader, Message};
use crate::{archive_store, backfill_pace};

/// Requests per view read: one membership read plus two message pages.
pub const MAX_REQUESTS: usize = 3;

pub struct LinkedInConversationSource {
    reader: ArchiveReader,
    store: Option<Arc<Store>>,
}

impl LinkedInConversationSource {
    /// `store` holds the importer's request ledger and deferrals; without it
    /// the source reads unpaced (tests only).
    pub fn new(reader: ArchiveReader, store: Option<Arc<Store>>) -> Self {
        Self { reader, store }
    }

    fn owns(&self, account_id: Option<&str>) -> bool {
        let mailbox = self.reader.mailbox();
        account_id.is_some_and(|a| a == mailbox || a.strip_prefix("linkedin:") == Some(mailbox))
    }

    /// Admit one request: refused while the importer has the account
    /// deferred, else written to the ledger as a live read.
    fn admit(&self) -> Result<(), SourceError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let account = self.reader.mailbox();
        let now = now_ms();
        match archive_store::account_retry_at(store, account) {
            Ok(retry_at) if retry_at > now => return Err(SourceError::RateLimited),
            Ok(_) => {}
            Err(e) => warn!("conversation view: linkedin deferral check failed: {e:#}"),
        }
        if let Err(e) = backfill_pace::record_request(store, account, now, false) {
            warn!("conversation view: linkedin request ledger write failed: {e:#}");
        }
        Ok(())
    }
}

fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn source_error(error: &ArchiveError) -> SourceError {
    match error {
        ArchiveError::Auth | ArchiveError::Redirect => SourceError::AuthExpired,
        ArchiveError::RateLimited(_) => SourceError::RateLimited,
        ArchiveError::Timeout => SourceError::Unavailable("timed out".into()),
        ArchiveError::Transport => SourceError::Unavailable("network error".into()),
        ArchiveError::Status(status) => SourceError::Unavailable(format!("HTTP {status}")),
        other => SourceError::Other(other.to_string()),
    }
}

/// A short placeholder for a bodyless message, from its render content.
/// `None` when there is nothing to show (a bare system event).
fn placeholder(content: &Value) -> Option<&'static str> {
    let empty = match content {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    };
    if empty {
        return None;
    }
    let raw = content.to_string();
    let has = |key: &str| raw.contains(&format!("\"{key}\""));
    Some(if has("vectorImage") || has("image") {
        "[photo]"
    } else if has("video") {
        "[video]"
    } else if has("audio") {
        "[voice message]"
    } else if has("file") {
        "[file]"
    } else if has("externalMedia") {
        "[GIF]"
    } else if has("forwardedMessageContent") {
        "[forwarded message]"
    } else if has("videoMeeting") {
        "[video call]"
    } else if has("hostUrnData") || has("feedUpdate") {
        "[shared a post]"
    } else {
        "[attachment]"
    })
}

fn view_message(m: Message, names: &HashMap<String, String>) -> Option<ConversationViewMessage> {
    let body = match m.body.trim() {
        "" => placeholder(&m.content)?.to_string(),
        text => text.to_string(),
    };
    let sender = names
        .get(&m.sender)
        .filter(|n| !n.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            if m.from_me {
                "me".into()
            } else {
                m.sender.clone()
            }
        });
    Some(ConversationViewMessage {
        message_id: m.urn,
        sender,
        body,
        timestamp_ms: m.delivered_at_ms,
        from_me: m.from_me,
        is_trigger: false,
    })
}

#[async_trait]
impl ConversationSource for LinkedInConversationSource {
    async fn fetch(
        &self,
        request: &SourceRequest,
    ) -> Result<Vec<ConversationViewMessage>, SourceError> {
        if !self.owns(request.account_id.as_deref()) {
            return Err(SourceError::Unavailable(
                "the conversation belongs to another LinkedIn account".into(),
            ));
        }
        self.admit()?;
        let conversation = self
            .reader
            .conversation(&request.thread_id)
            .await
            .map_err(|e| source_error(&e))?;
        if !conversation
            .participants
            .iter()
            .any(|p| p.urn == self.reader.mailbox())
        {
            return Err(SourceError::Unavailable(
                "the owner is not in this conversation".into(),
            ));
        }
        let names: HashMap<String, String> = conversation
            .participants
            .into_iter()
            .map(|p| (p.urn, p.name))
            .collect();
        let mut out: Vec<ConversationViewMessage> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 1..MAX_REQUESTS {
            if let Err(e) = self.admit() {
                return if out.is_empty() { Err(e) } else { Ok(out) };
            }
            let page = match self
                .reader
                .messages(&request.thread_id, cursor.as_deref())
                .await
            {
                Ok(page) => page,
                // A failed older page keeps the newer one already read.
                Err(e) if !out.is_empty() => {
                    warn!("conversation view: linkedin older page failed: {e}");
                    return Ok(out);
                }
                Err(e) => return Err(source_error(&e)),
            };
            out.extend(
                page.items
                    .into_iter()
                    .filter_map(|m| view_message(m, &names)),
            );
            let enough = out
                .iter()
                .filter(|m| m.timestamp_ms < request.before_ms)
                .count()
                >= request.limit;
            match page.next {
                Some(next) if !enough => cursor = Some(next),
                _ => break,
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LinkedInAuth;
    use serde_json::json;
    use std::collections::BTreeMap;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const OWNER: &str = "urn:li:fsd_profile:OWNER";
    const THREAD: &str = "urn:li:msg_conversation:(urn:li:fsd_profile:OWNER,2-abc)";

    fn auth() -> LinkedInAuth {
        LinkedInAuth {
            member_urn: OWNER.into(),
            cookies: BTreeMap::from([
                ("li_at".into(), "SYNTHETIC".into()),
                ("JSESSIONID".into(), "\"ajax:test\"".into()),
            ]),
            user_agent: "test".into(),
            harvested_at_ms: 0,
        }
    }

    fn request(before_ms: i64, limit: usize) -> SourceRequest {
        SourceRequest {
            platform: "linkedin".into(),
            account_id: Some(format!("linkedin:{OWNER}")),
            thread_id: THREAD.into(),
            trigger_message_id: "msg:2".into(),
            before_ms,
            limit,
        }
    }

    fn temp_store() -> (Arc<Store>, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        (Arc::new(Store::open(file.path()).unwrap()), file)
    }

    async fn mount_conversation(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/voyagerMessagingGraphQL/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{
                "messengerConversationsById": {
                    "entityUrn": THREAD, "groupChat": false, "lastActivityAt": 300,
                    "conversationParticipants": [
                        {"hostIdentityUrn": OWNER, "participantType":{"member":{"firstName":{"text":"Owner"}}}},
                        {"hostIdentityUrn": "urn:li:fsd_profile:PEER", "participantType":{"member":{
                            "firstName":{"text":"Pat"},"lastName":{"text":"Peer"}}}}]}}})))
            .mount(server)
            .await;
    }

    fn page(elements: Value, next: Option<&str>) -> ResponseTemplate {
        ResponseTemplate::new(200)
            .set_body_json(json!({"elements": elements, "metadata": {"nextCursor": next}}))
    }

    fn message(id: &str, at: i64, sender: &str, body: Value) -> Value {
        json!({"backendUrn": id, "deliveredAt": at,
               "senderUrn": format!("urn:li:msg_messagingParticipant:{sender}"), "body": body})
    }

    #[tokio::test]
    async fn reads_the_thread_with_owner_messages_named() {
        let server = MockServer::start().await;
        mount_conversation(&server).await;
        Mock::given(method("GET"))
            .and(path("/voyagerMessagingDashMessengerMessages"))
            .respond_with(page(json!([
                message("msg:2", 200, "urn:li:fsd_profile:PEER", json!({"text":"are you free?"})),
                message("msg:1", 100, OWNER, json!({"text":"hello"})),
                {"backendUrn":"msg:3","deliveredAt":300,"senderUrn":"urn:li:msg_messagingParticipant:urn:li:fsd_profile:PEER",
                 "renderContent":[{"vectorImage":{"rootUrl":"x"}}]},
                {"backendUrn":"msg:0","deliveredAt":50,"senderUrn":"urn:li:msg_messagingParticipant:urn:li:fsd_profile:PEER"}
            ]), None))
            .expect(1)
            .mount(&server)
            .await;
        let (store, _file) = temp_store();
        let reader = ArchiveReader::for_test(auth(), server.uri()).unwrap();
        let source = LinkedInConversationSource::new(reader, Some(store.clone()));
        let rows = source.fetch(&request(i64::MAX, 50)).await.unwrap();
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
                ("msg:1", "Owner", "hello", true),
                ("msg:2", "Pat Peer", "are you free?", false),
                ("msg:3", "Pat Peer", "[photo]", false),
            ],
            "oldest first, owner flagged, bare system event dropped"
        );
        let ledger: i64 = store
            .with_conn(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM linkedin_archive_requests WHERE backfill=0",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(
            ledger, 2,
            "each request is a live read in the importer's ledger"
        );
    }

    #[tokio::test]
    async fn pages_older_until_before_is_covered() {
        let server = MockServer::start().await;
        mount_conversation(&server).await;
        Mock::given(method("GET"))
            .and(path("/voyagerMessagingDashMessengerMessages"))
            .and(query_param("nextCursor", "older"))
            .respond_with(page(
                json!([message("msg:1", 100, OWNER, json!({"text":"first"}))]),
                Some("oldest"),
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/voyagerMessagingDashMessengerMessages"))
            .respond_with(page(
                json!([message(
                    "msg:5",
                    500,
                    "urn:li:fsd_profile:PEER",
                    json!({"text":"latest"})
                )]),
                Some("older"),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let reader = ArchiveReader::for_test(auth(), server.uri()).unwrap();
        let source = LinkedInConversationSource::new(reader, None);
        let rows = source.fetch(&request(400, 5)).await.unwrap();
        assert_eq!(rows.len(), 2, "two message pages, then the request cap");
        assert!(rows.iter().any(|m| m.message_id == "msg:1" && m.from_me));
    }

    #[tokio::test]
    async fn rate_limit_and_auth_map_without_retry() {
        for (status, want) in [
            (429, SourceError::RateLimited),
            (401, SourceError::AuthExpired),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let reader = ArchiveReader::for_test(auth(), server.uri()).unwrap();
            let source = LinkedInConversationSource::new(reader, None);
            assert_eq!(source.fetch(&request(i64::MAX, 10)).await, Err(want));
        }
    }

    #[tokio::test]
    async fn deferred_account_and_other_accounts_make_no_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let (store, _file) = temp_store();
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO linkedin_archive_accounts(account,retry_at_ms) VALUES(?1,?2)",
                    augmentagent_store::rusqlite::params![OWNER, i64::MAX],
                )
            })
            .unwrap();
        let reader = ArchiveReader::for_test(auth(), server.uri()).unwrap();
        let source = LinkedInConversationSource::new(reader, Some(store));
        assert_eq!(
            source.fetch(&request(i64::MAX, 10)).await,
            Err(SourceError::RateLimited)
        );

        let reader = ArchiveReader::for_test(auth(), server.uri()).unwrap();
        let source = LinkedInConversationSource::new(reader, None);
        let mut other = request(i64::MAX, 10);
        other.account_id = Some("linkedin:urn:li:fsd_profile:SOMEONE".into());
        assert!(matches!(
            source.fetch(&other).await,
            Err(SourceError::Unavailable(_))
        ));
    }

    #[test]
    fn placeholders_name_media() {
        assert_eq!(placeholder(&Value::Null), None);
        assert_eq!(placeholder(&json!([])), None);
        assert_eq!(placeholder(&json!([{"audio":{}}])), Some("[voice message]"));
        assert_eq!(
            placeholder(&json!([{"file":{"name":"a.pdf"}}])),
            Some("[file]")
        );
        assert_eq!(
            placeholder(&json!([{"somethingNew":{}}])),
            Some("[attachment]")
        );
    }
}
