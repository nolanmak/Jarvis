//! Conversation view live source: #3113 WhatsApp (live + archive).
//!
//! Both kinds of WhatsApp card are `emails.platform = "whatsapp"`; the
//! account tells them apart. Archive cards (#1764, account
//! `whatsapp-history`) read the archive bundle; linked-device cards (account
//! `whatsapp:device:<phone>`) ask the sidecar.

use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_channel_core::conversation_view::{
    ConversationSource, ConversationSources, SourceError, SourceRequest,
};
use augmentagent_channel_whatsapp::conversation_view::{
    is_device_account, WhatsappConversationSource,
};
use augmentagent_store::conversation_context::ViewMessage;

use super::SourceContext;

pub const PLATFORM: &str = augmentagent_channel_whatsapp::PLATFORM;

pub fn register(sources: &mut ConversationSources, _ctx: &SourceContext) {
    let archive = match augmentagent_channel_whatsapp_history::Config::load() {
        Ok(Some(config)) => Some(Arc::new(
            augmentagent_channel_whatsapp_history::conversation_source(config.directory),
        ) as Arc<dyn ConversationSource>),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, "conversation view: WhatsApp archive unavailable");
            None
        }
    };
    let socket = augmentagent_channel_whatsapp::default_socket_path();
    let live = (augmentagent_channel_whatsapp::control_enabled() || socket.exists()).then(|| {
        Arc::new(WhatsappConversationSource::sidecar(socket)) as Arc<dyn ConversationSource>
    });
    if archive.is_none() && live.is_none() {
        return;
    }
    sources.register(PLATFORM, Arc::new(ByAccount { archive, live }));
}

/// Routes a card to the source that owns its account.
struct ByAccount {
    archive: Option<Arc<dyn ConversationSource>>,
    live: Option<Arc<dyn ConversationSource>>,
}

impl ByAccount {
    fn pick(&self, request: &SourceRequest) -> Option<&Arc<dyn ConversationSource>> {
        let account = request.account_id.as_deref();
        if account == Some(augmentagent_channel_whatsapp_history::ACCOUNT) {
            self.archive.as_ref()
        } else if is_device_account(account) {
            self.live.as_ref()
        } else {
            None
        }
    }
}

#[async_trait]
impl ConversationSource for ByAccount {
    async fn fetch(&self, request: &SourceRequest) -> Result<Vec<ViewMessage>, SourceError> {
        match self.pick(request) {
            Some(source) => source.fetch(request).await,
            None => Ok(Vec::new()),
        }
    }

    fn open_link(&self, request: &SourceRequest) -> Option<String> {
        self.pick(request)?.open_link(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tagged(&'static str);

    #[async_trait]
    impl ConversationSource for Tagged {
        async fn fetch(&self, _: &SourceRequest) -> Result<Vec<ViewMessage>, SourceError> {
            Ok(vec![ViewMessage {
                message_id: self.0.into(),
                sender: String::new(),
                body: String::new(),
                timestamp_ms: 0,
                from_me: false,
                is_trigger: false,
            }])
        }
    }

    fn request(account: Option<&str>) -> SourceRequest {
        SourceRequest {
            platform: PLATFORM.into(),
            account_id: account.map(str::to_string),
            thread_id: "t".into(),
            trigger_message_id: String::new(),
            before_ms: i64::MAX,
            limit: 10,
        }
    }

    async fn routed(by: &ByAccount, account: Option<&str>) -> Vec<String> {
        by.fetch(&request(account))
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.message_id)
            .collect()
    }

    #[tokio::test]
    async fn cards_route_by_account() {
        let by = ByAccount {
            archive: Some(Arc::new(Tagged("archive"))),
            live: Some(Arc::new(Tagged("live"))),
        };
        assert_eq!(routed(&by, Some("whatsapp-history")).await, ["archive"]);
        assert_eq!(
            routed(&by, Some("whatsapp:device:15555550111")).await,
            ["live"]
        );
        assert!(routed(&by, Some("other")).await.is_empty());
        assert!(routed(&by, None).await.is_empty());
        let archive_only = ByAccount {
            archive: Some(Arc::new(Tagged("archive"))),
            live: None,
        };
        assert!(routed(&archive_only, Some("whatsapp:device:15555550111"))
            .await
            .is_empty());
    }
}
