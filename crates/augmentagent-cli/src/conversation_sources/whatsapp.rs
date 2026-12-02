//! Conversation view live source: #3113 WhatsApp (live + archive).

use augmentagent_channel_core::conversation_view::ConversationSources;

use super::SourceContext;

/// Stored history only until this platform's live source lands.
pub fn register(_sources: &mut ConversationSources, _ctx: &SourceContext) {}
