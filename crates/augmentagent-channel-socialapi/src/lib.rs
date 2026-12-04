//! SocialAPI.ai channel client (#239).
//!
//! Thin `reqwest`-backed wrapper over the SocialAPI.ai unified social REST API
//! (`https://api.social-api.ai/v1/`). One API key (bearer token) fronts many
//! connected social accounts ("brands"); SocialAPI.ai handles the per-platform
//! OAuth and normalises posting + inbox (comments / DMs) behind one surface.
//!
//! This crate is a self-contained, tested client. Daemon wiring (a [`Trigger`]
//! that polls the inbox and yields `WorkItem`s, approval routing, etc.) lands
//! in later issues — see the epic.
//!
//! ## Auth
//!
//! [`SocialApiAuth::load`] reads `SOCIALAPI_API_KEY` from the environment,
//! falling back to the shared keyring vault (`augmentagent/socialapi/default`)
//! the same way the other channels do. The key is sent as
//! `Authorization: Bearer <api_key>` on every request.
//!
//! [`augmentagent_channel_core`]: augmentagent_channel_core

pub mod auth;
pub mod client;
pub mod conversation;
pub mod inbound;
mod media;
pub mod own_posts;
pub mod types;
pub mod window;

pub use auth::{SocialApiAuth, AuthError, CONFIG_KEY, ENV_VAR, KEYCHAIN_PLATFORM};
pub use conversation::SocialApiConversationSource;
pub use client::{SocialApiClient, ClientError, DEFAULT_BASE_URL};
pub use inbound::{
    platform_label, SocialApiDmChannel, SocialApiDmConfig, SocialApiDmPayload, SocialApiDmSource,
    DEFAULT_DM_MAX_PER_TICK, DEFAULT_DM_POLL_SECS,
};
pub use own_posts::{
    SocialApiOwnPostCommentEngagement, SocialApiOwnPostCommentPayload,
    SocialApiOwnPostCommentTrigger, SocialApiOwnPostConfig, DEFAULT_MAX_COMMENTS_PER_TICK,
    DEFAULT_OWN_POST_POLL_SECS,
};
pub use types::{
    Account, Comment, CommentCapabilities, CommentReplyRequest, ConnectResponse, Conversation,
    CreatePostRequest, CreatePostResponse, DmMessage, DmSendRequest, InboxPost, PostTarget,
};

/// Platform discriminator used in `channel_subscriptions.platform` rows and
/// `WorkItem::platform`.
pub const PLATFORM: &str = "socialapi";
