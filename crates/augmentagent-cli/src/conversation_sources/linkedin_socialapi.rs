//! Conversation view live sources: #3114 LinkedIn + SocialAPI.
//!
//! Each registers only when its credentials load, built the way `serve`
//! builds the channel's own client; otherwise the platform is served from
//! storage alone.

use std::path::PathBuf;
use std::sync::Arc;

use augmentagent_channel_core::conversation_view::ConversationSources;
use augmentagent_channel_linkedin::archive::ArchiveReader;
use augmentagent_channel_linkedin::{LinkedInAuth, LinkedInConversationSource};
use augmentagent_channel_socialapi::{SocialApiAuth, SocialApiClient, SocialApiConversationSource};
use tracing::info;

use super::SourceContext;

pub fn register(sources: &mut ConversationSources, ctx: &SourceContext) {
    let repo_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match LinkedInAuth::load_with_migration(&repo_root)
        .map_err(|e| e.to_string())
        .and_then(|auth| ArchiveReader::new(auth).map_err(|e| e.to_string()))
    {
        Ok(reader) => sources.register(
            augmentagent_channel_linkedin::inbound::PLATFORM,
            Arc::new(LinkedInConversationSource::new(
                reader,
                Some(ctx.store.clone()),
            )),
        ),
        Err(e) => info!("conversation view: linkedin not loaded ({e}); stored history only"),
    }
    // One platform value carries every network SocialAPI fronts; the
    // network is in the sender tag, not `emails.platform`.
    match SocialApiAuth::load_with_store(&ctx.store) {
        Ok(auth) => sources.register(
            augmentagent_channel_socialapi::PLATFORM,
            Arc::new(SocialApiConversationSource::new(
                Arc::new(SocialApiClient::new(auth)),
                ctx.store.clone(),
            )),
        ),
        Err(e) => info!("conversation view: socialapi not loaded ({e}); stored history only"),
    }
}
