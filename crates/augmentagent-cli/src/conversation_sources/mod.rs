//! Live conversation sources for the approval-card conversation view
//! (#3105/#3106). Each platform registers its [`ConversationSource`] in its
//! own file so channels land independently; a platform that registers
//! nothing is served from storage alone.
//!
//! [`ConversationSource`]: augmentagent_channel_core::conversation_view::ConversationSource

use std::sync::Arc;

use augmentagent_channel_core::conversation_view::ConversationSources;
use augmentagent_store::Store;

mod gmail;
mod imessage;
mod instagram;
mod linkedin_socialapi;
mod others;
mod slack_discord;
mod whatsapp;

/// What a source may build itself from at daemon start.
pub struct SourceContext {
    pub store: Arc<Store>,
}

/// Every live source this daemon can serve, by platform.
pub fn build(ctx: &SourceContext) -> ConversationSources {
    let mut sources = ConversationSources::default();
    gmail::register(&mut sources, ctx);
    imessage::register(&mut sources, ctx);
    instagram::register(&mut sources, ctx);
    slack_discord::register(&mut sources, ctx);
    whatsapp::register(&mut sources, ctx);
    linkedin_socialapi::register(&mut sources, ctx);
    others::register(&mut sources, ctx);
    tracing::info!(platforms = ?sources.platforms(), "conversation view: live sources");
    sources
}
