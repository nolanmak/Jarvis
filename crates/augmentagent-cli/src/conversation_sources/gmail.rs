//! Conversation view live source: #3109 Gmail.

use std::sync::Arc;

use augmentagent_channel_core::conversation_view::ConversationSources;
use augmentagent_channel_email::conversation::GmailConversationSource;
use augmentagent_channel_email::gmail::{ComposioClient, GmailApi};

use super::SourceContext;

/// Every Gmail card reads its thread live, Composio and Google-connected
/// mailboxes alike (the client routes each entity). Nothing is registered
/// while no mailbox is connected.
pub fn register(sources: &mut ConversationSources, ctx: &SourceContext) {
    match ctx.store.get_active_gmail_accounts() {
        Ok(accounts) if !accounts.is_empty() => {}
        Ok(_) => return,
        Err(e) => {
            tracing::warn!("conversation view: Gmail accounts unreadable, stored only: {e}");
            return;
        }
    }
    let gmail = ComposioClient::new(std::env::var("COMPOSIO_API_KEY").unwrap_or_default())
        .with_rate_limit_store(Arc::clone(&ctx.store))
        .with_call_origin("interactive");
    let gmail: Arc<dyn GmailApi> = Arc::new(gmail);
    sources.register(
        augmentagent_channel_email::inbound::PLATFORM,
        Arc::new(GmailConversationSource::new(gmail, Arc::clone(&ctx.store))),
    );
}
