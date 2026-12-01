//! Conversation view source over the linked device (#3113).
//!
//! Asks the sidecar for one chat's recent history (`fetch_history`) so an
//! approval card can show the owner's own messages next to the contact's.
//! The sidecar has no `before` cursor: one call fetches the newest
//! [`HISTORY_WINDOW`] messages and older pages come from the stored rows.

use std::path::PathBuf;

use async_trait::async_trait;
use augmentagent_channel_core::conversation_view::{
    ConversationSource, SourceError, SourceRequest,
};
use augmentagent_store::conversation_context::ViewMessage;
use tokio::sync::mpsc;

use crate::api::{WaClient, WaError};
use crate::types::WaMessage;

/// Messages asked of the sidecar per view, whatever page is requested.
pub const HISTORY_WINDOW: u32 = 200;

/// Where history comes from; the sidecar in production, a fake in tests.
#[async_trait]
pub trait ChatHistory: Send + Sync {
    async fn history(&self, chat_jid: &str, limit: u32) -> Result<Vec<WaMessage>, WaError>;
}

/// Opens a short-lived connection to the sidecar socket per fetch, so the
/// view never shares (or holds open) the channel's own event stream.
pub struct SidecarHistory {
    socket: PathBuf,
}

impl SidecarHistory {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }
}

#[async_trait]
impl ChatHistory for SidecarHistory {
    async fn history(&self, chat_jid: &str, limit: u32) -> Result<Vec<WaMessage>, WaError> {
        // Events pushed on this connection are not ours to act on. Drain them
        // so a busy event stream can never stall the reply we wait for; the
        // drain ends when the connection does.
        let (events, mut drain) = mpsc::channel(16);
        tokio::spawn(async move { while drain.recv().await.is_some() {} });
        let client = WaClient::connect(&self.socket, events).await?;
        client.fetch_chat_history(chat_jid, limit).await
    }
}

/// Live WhatsApp history for cards on a linked device
/// (`emails.accountEntityId = whatsapp:device:<phone>`).
pub struct WhatsappConversationSource<H> {
    history: H,
}

impl<H: ChatHistory> WhatsappConversationSource<H> {
    pub fn new(history: H) -> Self {
        Self { history }
    }
}

impl WhatsappConversationSource<SidecarHistory> {
    pub fn sidecar(socket: impl Into<PathBuf>) -> Self {
        Self::new(SidecarHistory::new(socket))
    }
}

/// Cards from the linked device carry this account prefix.
pub fn is_device_account(account_id: Option<&str>) -> bool {
    account_id.is_some_and(|a| {
        a.strip_prefix(crate::ACCOUNT_ENTITY_ID_PREFIX)
            .and_then(|rest| rest.strip_prefix(":device:"))
            .is_some()
    })
}

#[async_trait]
impl<H: ChatHistory> ConversationSource for WhatsappConversationSource<H> {
    async fn fetch(&self, request: &SourceRequest) -> Result<Vec<ViewMessage>, SourceError> {
        if !is_device_account(request.account_id.as_deref()) || request.thread_id.is_empty() {
            return Ok(Vec::new());
        }
        let messages = match self
            .history
            .history(&request.thread_id, HISTORY_WINDOW)
            .await
        {
            Ok(messages) => messages,
            // The sidecar keeps no history to give: nothing failed, the
            // stored rows are the whole view.
            Err(e) if history_not_stored(&e) => return Ok(Vec::new()),
            Err(e) => return Err(source_error(e)),
        };
        let mut rows: Vec<ViewMessage> = messages
            .into_iter()
            .filter(|m| m.chat.bare() == request.thread_id)
            .filter_map(view_message)
            .filter(|m| m.timestamp_ms < request.before_ms)
            .collect();
        rows.sort_by_key(|m| m.timestamp_ms);
        let start = rows.len().saturating_sub(request.limit);
        Ok(rows.split_off(start))
    }
}

/// Same id and sender shape as [`WaMessage::into_email`], so a message the
/// channel already stored merges with its live copy.
fn view_message(m: WaMessage) -> Option<ViewMessage> {
    if m.metadata.is_revoke {
        return None;
    }
    let body = if m.text.trim().is_empty() {
        let kind = m.metadata.media.as_ref()?.kind.to_ascii_lowercase();
        match kind.as_str() {
            "image" | "photo" | "sticker" => "[photo]",
            "video" => "[video]",
            "audio" | "voice" | "ptt" => "[audio]",
            _ => "[attachment]",
        }
        .to_string()
    } else {
        m.text.clone()
    };
    let sender = if m.from_me {
        "me".to_string()
    } else {
        let display = if m.push_name.trim().is_empty() {
            m.chat.user().to_string()
        } else {
            m.push_name.clone()
        };
        format!("{display} <whatsapp:{}>", m.sender.bare())
    };
    Some(ViewMessage {
        message_id: m.stable_id(),
        sender,
        body,
        timestamp_ms: m.timestamp.saturating_mul(1000),
        from_me: m.from_me,
        is_trigger: false,
    })
}

/// The sidecar answers `Unavailable` only when it stores no chat history.
fn history_not_stored(e: &WaError) -> bool {
    matches!(e, WaError::Sidecar { kind, .. } if kind == "Unavailable")
}

fn source_error(e: WaError) -> SourceError {
    match e {
        WaError::NotConnected { .. } => {
            SourceError::Unavailable("WhatsApp sidecar is not running".into())
        }
        WaError::Timeout => SourceError::Unavailable("WhatsApp sidecar timed out".into()),
        WaError::ChannelClosed => {
            SourceError::Unavailable("WhatsApp sidecar closed the connection".into())
        }
        WaError::Sidecar { kind, message } => match kind.as_str() {
            "NotPaired" => SourceError::AuthExpired,
            "NotConnected" => SourceError::Unavailable(message),
            _ => SourceError::Other(format!("{kind}: {message}")),
        },
        other => SourceError::Other(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Jid, WaMediaDescriptor, WaMessageMetadata};
    use std::sync::Mutex;

    const CHAT: &str = "15555550100@s.whatsapp.net";
    const OWNER: &str = "15555550111@s.whatsapp.net";
    const ACCOUNT: &str = "whatsapp:device:15555550111";

    fn msg(id: &str, chat: &str, from_me: bool, text: &str, ts: i64) -> WaMessage {
        WaMessage {
            id: id.into(),
            chat: Jid::new(chat),
            sender: Jid::new(if from_me { OWNER } else { chat }),
            push_name: if from_me {
                String::new()
            } else {
                "Robin".into()
            },
            text: text.into(),
            timestamp: ts,
            from_me,
            metadata: WaMessageMetadata::default(),
        }
    }

    struct Fake {
        reply: Mutex<Option<Result<Vec<WaMessage>, WaError>>>,
        calls: Mutex<Vec<(String, u32)>>,
    }

    impl Fake {
        fn new(reply: Result<Vec<WaMessage>, WaError>) -> Self {
            Self {
                reply: Mutex::new(Some(reply)),
                calls: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl ChatHistory for &Fake {
        async fn history(&self, chat_jid: &str, limit: u32) -> Result<Vec<WaMessage>, WaError> {
            self.calls.lock().unwrap().push((chat_jid.into(), limit));
            self.reply
                .lock()
                .unwrap()
                .take()
                .expect("one call per fetch")
        }
    }

    fn request(before_ms: i64, limit: usize) -> SourceRequest {
        SourceRequest {
            platform: "whatsapp".into(),
            account_id: Some(ACCOUNT.into()),
            thread_id: CHAT.into(),
            trigger_message_id: String::new(),
            before_ms,
            limit,
        }
    }

    fn history() -> Vec<WaMessage> {
        let mut photo = msg("m3", CHAT, false, "", 1_800_000_030);
        photo.metadata.media = Some(WaMediaDescriptor {
            kind: "image".into(),
            mime_type: "image/jpeg".into(),
            file_name: "private.jpg".into(),
            size: 1,
            duration_secs: 0,
            voice_note: false,
        });
        let mut revoked = msg("m5", CHAT, false, "", 1_800_000_050);
        revoked.metadata.is_revoke = true;
        vec![
            msg("m4", CHAT, true, "on my way", 1_800_000_040),
            msg("m1", CHAT, false, "lunch?", 1_800_000_010),
            msg("m2", CHAT, true, "sure", 1_800_000_020),
            photo,
            revoked,
            msg(
                "x1",
                "15555550999@s.whatsapp.net",
                false,
                "other chat",
                1_800_000_015,
            ),
        ]
    }

    #[tokio::test]
    async fn full_chat_oldest_first_with_owner_side() {
        let fake = Fake::new(Ok(history()));
        let got = WhatsappConversationSource::new(&fake)
            .fetch(&request(i64::MAX, 50))
            .await
            .unwrap();
        let ids: Vec<_> = got.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "wa:15555550100@s.whatsapp.net:m1",
                "wa:15555550100@s.whatsapp.net:m2",
                "wa:15555550100@s.whatsapp.net:m3",
                "wa:15555550100@s.whatsapp.net:m4"
            ]
        );
        assert_eq!(
            got.iter().map(|m| m.from_me).collect::<Vec<_>>(),
            [false, true, false, true]
        );
        assert_eq!(got[0].sender, "Robin <whatsapp:15555550100@s.whatsapp.net>");
        assert_eq!(got[1].sender, "me");
        assert_eq!(got[2].body, "[photo]");
        assert_eq!(got[0].timestamp_ms, 1_800_000_010_000);
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [(CHAT.to_string(), HISTORY_WINDOW)]
        );
    }

    #[tokio::test]
    async fn ids_and_senders_match_the_stored_rows() {
        let stored = msg("m1", CHAT, false, "lunch?", 1_800_000_010).into_email("15555550111");
        let fake = Fake::new(Ok(history()));
        let got = WhatsappConversationSource::new(&fake)
            .fetch(&request(i64::MAX, 50))
            .await
            .unwrap();
        assert_eq!(got[0].message_id, stored.message_id);
        assert_eq!(got[0].sender, stored.from);
    }

    #[tokio::test]
    async fn pages_by_before_keeping_the_newest() {
        let fake = Fake::new(Ok(history()));
        let got = WhatsappConversationSource::new(&fake)
            .fetch(&request(1_800_000_040_000, 2))
            .await
            .unwrap();
        let bodies: Vec<_> = got.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["sure", "[photo]"]);
    }

    #[tokio::test]
    async fn other_accounts_are_out_of_scope_and_never_call_the_sidecar() {
        let fake = Fake::new(Ok(history()));
        let src = WhatsappConversationSource::new(&fake);
        for account in [None, Some("whatsapp-history"), Some("whatsapp:other")] {
            let mut req = request(i64::MAX, 50);
            req.account_id = account.map(str::to_string);
            assert!(src.fetch(&req).await.unwrap().is_empty(), "{account:?}");
        }
        assert!(fake.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sidecar_failures_map_to_source_errors() {
        let cases = [
            (
                WaError::NotConnected {
                    path: "/nowhere".into(),
                    source: std::io::Error::from(std::io::ErrorKind::NotFound),
                },
                "unavailable",
            ),
            (WaError::Timeout, "unavailable"),
            (
                WaError::Sidecar {
                    kind: "NotConnected".into(),
                    message: "not connected".into(),
                },
                "unavailable",
            ),
            (
                WaError::Sidecar {
                    kind: "NotPaired".into(),
                    message: "pair first".into(),
                },
                "auth",
            ),
        ];
        for (error, want) in cases {
            let fake = Fake::new(Err(error));
            let got = WhatsappConversationSource::new(&fake)
                .fetch(&request(i64::MAX, 50))
                .await
                .unwrap_err();
            match want {
                "auth" => assert_eq!(got, SourceError::AuthExpired),
                _ => assert!(matches!(got, SourceError::Unavailable(_)), "{got:?}"),
            }
            assert_eq!(fake.calls.lock().unwrap().len(), 1, "never retried");
        }
    }

    #[tokio::test]
    async fn a_sidecar_without_stored_history_is_an_empty_answer_not_a_failure() {
        let fake = Fake::new(Err(WaError::Sidecar {
            kind: "Unavailable".into(),
            message: "chat history is not stored by this sidecar".into(),
        }));
        let got = WhatsappConversationSource::new(&fake)
            .fetch(&request(i64::MAX, 50))
            .await
            .unwrap();
        assert!(got.is_empty());
    }

    #[tokio::test]
    async fn no_sidecar_socket_is_unavailable() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = WhatsappConversationSource::sidecar(dir.path().join("wa.sock"));
        let got = src.fetch(&request(i64::MAX, 50)).await.unwrap_err();
        assert!(matches!(got, SourceError::Unavailable(_)), "{got:?}");
    }
}
