//! Conversation view: #3115 Telegram, Reddit, X.
//!
//! None of these has a live source; each is served from storage. See
//! `docs/specs/conversation-view.md` for the per-platform reason.
//!
//! - Telegram: the Bot API has no history endpoint. The owner's side still
//!   shows: a reply Jarvis sent on the chat is a `sent` action on the thread,
//!   which the stored view returns as an owner (`from_me`) message.
//! - Reddit: the channel only polls and logs the unread inbox; it never
//!   creates an approval card, so there is no conversation to open.
//! - X: the channel is not part of `serve` (operator commands only), so it
//!   creates no cards either.

use augmentagent_channel_core::conversation_view::ConversationSources;

use super::SourceContext;

pub fn register(_sources: &mut ConversationSources, _ctx: &SourceContext) {}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use augmentagent_channel_core::conversation_view::{ConversationViewer, ViewSource};
    use augmentagent_store::{ActionStatus, Store};

    use super::*;

    /// Telegram is stored-only, and a reply Jarvis sent still shows as the
    /// owner's message next to the chat's inbound one.
    #[tokio::test]
    async fn telegram_sent_reply_shows_as_owner_message() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = Arc::new(Store::open(file.path()).unwrap());
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO emails(messageId, threadId, fromEmail, subject, body, receivedAt,
                                        accountEntityId, firstSeenAt, platform, kind)
                     VALUES('tg:12345:7', '12345', 'Pat', '', 'are we still on?', '1700000000',
                            'telegram:bot:99', 1700000000000, 'telegram', 'dm')",
                    [],
                )
            })
            .unwrap();
        let action = store
            .log_action(
                "tg:12345:7",
                Some("12345"),
                "Pat",
                "",
                Some("are we still on?"),
                Some("yes, see you at 6"),
                ActionStatus::Sent,
            )
            .unwrap();

        let mut sources = ConversationSources::default();
        register(
            &mut sources,
            &SourceContext {
                store: store.clone(),
            },
        );
        assert!(
            sources.platforms().is_empty(),
            "no live source for telegram, reddit or x"
        );

        let view = ConversationViewer::new(store, sources)
            .read(&action, None, None)
            .await
            .unwrap();
        assert_eq!(view.source, ViewSource::Stored);
        let got: Vec<_> = view
            .messages
            .iter()
            .map(|m| (m.body.as_str(), m.from_me))
            .collect();
        assert_eq!(
            got,
            [("are we still on?", false), ("yes, see you at 6", true)]
        );
    }
}
