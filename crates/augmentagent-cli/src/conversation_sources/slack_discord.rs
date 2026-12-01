//! Conversation view live source: #3112 Slack + Discord DM.

use std::sync::Arc;

use augmentagent_channel_core::conversation_view::ConversationSources;
use augmentagent_channel_discord_dm::conversation::DiscordConversationSource;
use augmentagent_channel_slack::conversation::SlackConversationSource;

use super::SourceContext;

/// Slack through each connected workspace's user connection; Discord DMs and
/// subscribed channels through the signed-in session. A channel that is not
/// signed in registers nothing and is served from storage.
pub fn register(sources: &mut ConversationSources, ctx: &SourceContext) {
    let workspaces = crate::load_slack_clients(&ctx.store);
    if !workspaces.is_empty() {
        sources.register(
            augmentagent_channel_slack::PLATFORM,
            Arc::new(SlackConversationSource::new(workspaces, Arc::clone(&ctx.store))),
        );
    }
    if let Some(discord) = crate::load_discord_client() {
        sources.register(
            augmentagent_channel_discord_dm::PLATFORM,
            Arc::new(DiscordConversationSource::new(discord)),
        );
    }
}
