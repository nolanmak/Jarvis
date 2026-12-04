//! Conversation view live source: #3111 Instagram DMs.
//!
//! The source itself is `augmentagent_channel_instagram::InstagramConversationSource`
//! (thread read through the poller's client, failure classification and
//! governor halts). Nothing registers here because the native Instagram DM
//! channel is not part of `serve`, and the CLI does not depend on its crate,
//! so no `instagram` row ever gets an approval card. Instagram DMs that do
//! reach cards arrive through SocialAPI (`socialapi` platform), which has
//! its own live source. When the native channel joins `serve`, register the
//! source here with the same client and governor it uses.

use augmentagent_channel_core::conversation_view::ConversationSources;

use super::SourceContext;

pub fn register(_sources: &mut ConversationSources, _ctx: &SourceContext) {}
