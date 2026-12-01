//! Conversation view live source: #3110 iMessage.
//!
//! The whole chat comes from the OKF conversation bundle the iMessage ingest
//! reads (`AUGMENTAGENT_IMESSAGE_REPO_DIR`), SMS/RCS threads included. The
//! owner-command surface (#1731) only relays existing cards, so every
//! iMessage card is `emails.platform = "imessage"`.

use std::sync::Arc;

use augmentagent_channel_core::conversation_view::ConversationSources;
use augmentagent_channel_imessage::conversation_view::{BundleConversationSource, BundleFlavor};
use augmentagent_channel_imessage::ImessageConfig;

use super::SourceContext;

pub const PLATFORM: &str = "imessage";

pub fn register(sources: &mut ConversationSources, _ctx: &SourceContext) {
    let Some(config) = ImessageConfig::load() else {
        return;
    };
    sources.register(
        PLATFORM,
        Arc::new(BundleConversationSource::new(
            config.repo_dir,
            BundleFlavor::IMESSAGE,
        )),
    );
}
