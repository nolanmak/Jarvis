//! `DiscordApprovalBroker` — long-lived serenity client + post-only approval
//! card surface. All approval state persists in sqlite (handled by
//! `ApprovalActionHandler`); this broker holds no per-action memory.

use std::sync::Arc;

use async_trait::async_trait;
use serenity::all::{ChannelId, EditMessage, GatewayIntents, MessageId, UserId};
use tokio::sync::Notify;
use tracing::{error, info, warn};

use augmentagent_store::{Email, Store};

use crate::event_handler::Handler;
use crate::layout::{
    approval_edit_message, approval_message, approval_message_noted, flag_notice_message,
    scheduled_notice_message,
};
use crate::loops::LoopCommandParser;
use crate::voice_bridge::VoiceBridge;
use crate::{ApprovalActionHandler, ApprovalBroker, ApprovalError, JournalOps, QueryHandler};

#[derive(Clone)]
pub struct DiscordConfig {
    pub bot_token: String,
    /// Channel where approval cards get posted.
    pub channel_id: u64,
    /// Channel where wiki queries are accepted. `None` disables query replies
    /// in server channels (DMs still work if `allowed_user_id` is set).
    pub query_channel_id: Option<u64>,
    /// More channels answered exactly like the query channel (each, and each
    /// of its threads, is its own conversation). Owner commands such as
    /// `/yolo` and webhook relays stay on `query_channel_id` only.
    pub extra_query_channel_ids: Vec<u64>,
    /// User ID allowed to send wiki queries OR click approval buttons. `None`
    /// = no allowlist (any user in the channel can drive).
    pub allowed_user_id: Option<u64>,
    /// Plugs wiki querying into Discord message handling. `None` disables it.
    pub query_handler: Option<Arc<dyn QueryHandler>>,
    /// Handles Approve / Revise / Skip clicks. `None` silently ignores.
    pub action_handler: Option<Arc<dyn ApprovalActionHandler>>,
    /// Store handle so the event handler can persist (draft, feedback, revised)
    /// triples to `draft_revisions` after a Revise (#37). `None` disables
    /// persistence — the broker still works, the data just isn't captured.
    pub store: Option<Arc<Store>>,
    /// LLM-backed parser for `/loop` create-text. `None` disables the create
    /// path (list / stop / help still work). The CLI wires this with a Claude
    /// reasoner; tests can omit it.
    pub loop_parser: Option<Arc<dyn LoopCommandParser>>,
    /// Wiki root for outbound answer attachments (#440). `ATTACH:` markers in
    /// wiki-ask answers resolve against (and are confined to) this directory;
    /// `None` refuses every marker with a visible note in the reply.
    pub wiki_root: Option<std::path::PathBuf>,
    /// Bridge into the cli's ShadowNote journaling flow (#428). `None`
    /// leaves `!journal` answering with a not-configured notice.
    pub journal_ops: Option<Arc<dyn JournalOps>>,
    /// #1396 — turns the previous daemon process died on, already closed in
    /// the store (`Store::interrupt_pending_discord_turns`). The owner is told
    /// about each once the gateway is ready. One-shot commands pass none.
    pub interrupted_turns: Vec<augmentagent_store::InterruptedDiscordTurn>,
    /// Private Unix socket for the Discord voice sidecar. Voice remains off
    /// when this is unset.
    pub voice_socket_path: Option<std::path::PathBuf>,
    /// #3108 — reads the conversation behind a card for "Show conversation".
    /// `None` answers that button with a not-available notice.
    pub conversations: Option<Arc<dyn crate::conversation_card::ConversationReader>>,
}

pub(crate) struct BrokerState {
    ready: Arc<Notify>,
    ready_flag: std::sync::atomic::AtomicBool,
    pub(crate) query_channel_id: Option<ChannelId>,
    pub(crate) extra_query_channel_ids: Vec<ChannelId>,
    pub(crate) allowed_user_id: Option<UserId>,
    pub(crate) query_handler: Option<Arc<dyn QueryHandler>>,
    pub(crate) action_handler: Option<Arc<dyn ApprovalActionHandler>>,
    pub(crate) approval_channel_id: ChannelId,
    /// Store handle for persisting Revise triples to `draft_revisions` (#37).
    pub(crate) store: Option<Arc<Store>>,
    /// LLM parser for `/loop` create text. `None` disables the create path.
    pub(crate) loop_parser: Option<Arc<dyn LoopCommandParser>>,
    /// Wiki root that `ATTACH:` answer markers are confined to (#440).
    pub(crate) wiki_root: Option<std::path::PathBuf>,
    /// ShadowNote journaling bridge for `!journal` (#428).
    pub(crate) journal_ops: Option<Arc<dyn JournalOps>>,
    pub(crate) voice_bridge: Option<Arc<VoiceBridge>>,
    pub(crate) voice_enabled: bool,
    /// Populated once, from the first `Ready` event. Used to distinguish the
    /// bot's own messages from the user's when building conversation context.
    pub(crate) bot_user_id: std::sync::OnceLock<UserId>,
    pub(crate) autoship_delivery_started: std::sync::atomic::AtomicBool,
    /// #1396 — interrupted turns the owner has not been told about yet;
    /// drained by the first `Ready`.
    pub(crate) interrupted_turns: std::sync::Mutex<Vec<augmentagent_store::InterruptedDiscordTurn>>,
    /// #3108 — the "Show conversation" reader; `None` when not wired.
    pub(crate) conversations: Option<Arc<dyn crate::conversation_card::ConversationReader>>,
}

impl BrokerState {
    /// The query channel plus any extra conversation channels.
    pub(crate) fn conversation_channels(&self) -> Vec<ChannelId> {
        self.query_channel_id.into_iter().chain(self.extra_query_channel_ids.iter().copied()).collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        approval_channel_id: ChannelId,
        query_channel_id: Option<ChannelId>,
        allowed_user_id: Option<UserId>,
        query_handler: Option<Arc<dyn QueryHandler>>,
        action_handler: Option<Arc<dyn ApprovalActionHandler>>,
        store: Option<Arc<Store>>,
        loop_parser: Option<Arc<dyn LoopCommandParser>>,
        wiki_root: Option<std::path::PathBuf>,
        journal_ops: Option<Arc<dyn JournalOps>>,
        voice_bridge: Option<Arc<VoiceBridge>>,
        voice_enabled: bool,
    ) -> Self {
        Self {
            ready: Arc::new(Notify::new()),
            ready_flag: std::sync::atomic::AtomicBool::new(false),
            query_channel_id,
            extra_query_channel_ids: Vec::new(),
            allowed_user_id,
            query_handler,
            action_handler,
            approval_channel_id,
            store,
            loop_parser,
            wiki_root,
            journal_ops,
            voice_bridge,
            voice_enabled,
            bot_user_id: std::sync::OnceLock::new(),
            autoship_delivery_started: std::sync::atomic::AtomicBool::new(false),
            interrupted_turns: std::sync::Mutex::new(Vec::new()),
            conversations: None,
        }
    }

    pub(crate) fn mark_ready(&self) {
        self.ready_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.ready.notify_waiters();
    }

    async fn await_ready(&self) {
        if self.ready_flag.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.ready.notified().await;
    }
}

pub struct DiscordApprovalBroker {
    http: Arc<serenity::http::Http>,
    bot_user_id: Option<UserId>,
    channel_id: ChannelId,
    owner_id: Option<UserId>,
    /// #1289 — read when another surface decided an action, to redraw the
    /// Discord card from the action's current state. `None`: no redraw.
    store: Option<Arc<Store>>,
}

impl DiscordApprovalBroker {
    /// HTTP-only operator dispatch; the running daemon handles controls.
    pub fn post_only(token:&str,channel_id:u64,owner_id:u64,store:Arc<Store>)->Self {
        Self {http:Arc::new(serenity::http::Http::new(token)),bot_user_id:None,channel_id:ChannelId::new(channel_id),
            owner_id:Some(UserId::new(owner_id)),store:Some(store)}
    }
    /// Available only after authenticated gateway READY, never in post-only mode.
    pub fn phone_connection(&self) -> Option<(Arc<serenity::http::Http>, u64)> {
        Some((self.http.clone(), self.bot_user_id?.get()))
    }

    /// Start the serenity client in a background task. Blocks the current task
    /// until the gateway is `Ready`, after which `post_approval` calls may be
    /// issued.
    pub async fn start(config: DiscordConfig) -> Result<Self, ApprovalError> {
        let approval_channel = ChannelId::new(config.channel_id);
        let voice_bridge = if let Some(path) = &config.voice_socket_path {
            match VoiceBridge::connect(path).await {
                Ok(bridge) => Some(bridge),
                Err(error) => {
                    warn!("Discord voice sidecar unavailable: {error}");
                    None
                }
            }
        } else { None };
        let mut state = BrokerState::new(
            approval_channel,
            config.query_channel_id.map(ChannelId::new),
            config.allowed_user_id.map(UserId::new),
            config.query_handler.clone(),
            config.action_handler.clone(),
            config.store.clone(),
            config.loop_parser.clone(),
            config.wiki_root.clone(),
            config.journal_ops.clone(),
            voice_bridge,
            config.voice_socket_path.is_some(),
        );
        state.extra_query_channel_ids = config.extra_query_channel_ids.iter().copied()
            .filter(|id| *id != 0).map(ChannelId::new).collect();
        state.conversations = config.conversations.clone();
        let state = Arc::new(state);

        *state.interrupted_turns.lock().expect("interrupted turns poisoned") =
            config.interrupted_turns.clone();

        if state.allowed_user_id.is_none() {
            warn!(
                "DISCORD_ALLOWED_USER_ID is not set: the Discord bot has NO owner allowlist and is \
                 running fail-closed (#303) — all query DMs, button clicks, and modal submits will \
                 be refused until it is configured. Set DISCORD_ALLOWED_USER_ID to your Discord \
                 user ID to authorize the owner."
            );
        }

        let mut intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_MESSAGES;
        if config.query_handler.is_some() {
            intents |= GatewayIntents::MESSAGE_CONTENT | GatewayIntents::DIRECT_MESSAGES;
        }
        if config.voice_socket_path.is_some() {
            intents |= GatewayIntents::GUILD_VOICE_STATES;
        }

        let handler = Handler {
            state: Arc::clone(&state),
        };

        let mut client = serenity::Client::builder(&config.bot_token, intents)
            .event_handler(handler)
            .await?;

        let http = Arc::clone(&client.http);
        if let (Some(bridge), Some(query)) = (&state.voice_bridge, &config.query_handler) {
            bridge.set_turn_handler(Arc::clone(query), Arc::clone(&http)).await;
            let tools = crate::voice_tool::VoiceToolService::start(bridge).await
                .map_err(|error| ApprovalError::Discord(format!("voice tool socket: {error}")))?;
            query.attach_voice_tools(tools);
        }

        tokio::spawn(async move {
            if let Err(e) = client.start().await {
                error!("discord client exited: {e}");
            }
        });

        state.await_ready().await;
        info!(
            query_enabled = config.query_handler.is_some(),
            action_enabled = config.action_handler.is_some(),
            "discord approval broker online"
        );

        // `state` is moved into the Handler and dropped from the broker
        // after client.start. That's intentional: the broker is post-only.
        let bot_user_id = state.bot_user_id.get().copied();
        drop(state);

        Ok(Self {
            http,
            bot_user_id,
            channel_id: approval_channel,
            owner_id: config.allowed_user_id.map(UserId::new),
            store: config.store.clone(),
        })
    }
}

impl DiscordApprovalBroker {
    /// #3232 — mirror a notice into the app's Inbox thread, so everything Discord
    /// shows the owner is also in the app. Best-effort and independent of the
    /// Discord post: a failure on either side never blocks the other.
    fn mirror_to_inbox(&self, text: &str) {
        if let Some(store) = &self.store {
            if let Err(error) = store.web_post_inbox(text) {
                warn!("inbox mirror failed: {error}");
            }
        }
    }
}

/// The Inbox text of a flag notice, or of a digest (which arrives as a
/// `digest_item` flag notice through `ApprovalBroker::post_digest`).
fn flag_inbox_text(email: &Email, reason: &str) -> String {
    if email.kind == "digest_item" {
        return format!("📰 **{}**\n\n{}", email.from, reason);
    }
    format!("🚩 **Important**: from `{}`\n**{}**\n*Reason: {}*", email.from, email.subject, reason)
}

fn owner_alert_inbox_text(notice: &augmentagent_store::alert_schedule::AlertNotice) -> String {
    let alert = &notice.alert;
    let mut text = format!(
        "⏰ **{}** ({} urgency)\nFrom {}: {}",
        alert.action,
        alert.urgency.as_str(),
        alert.sender,
        alert.reason
    );
    if !alert.source_url.is_empty() {
        text.push_str(&format!("\n{}", alert.source_url));
    }
    text
}

#[async_trait]
impl ApprovalBroker for DiscordApprovalBroker {
    async fn post_imessage_owner_health(&self,id:i64,status:&str)->Result<(),ApprovalError> {
        self.mirror_to_inbox(&format!("📱 **iMessage delivery needs attention**\n\n{}", crate::imessage_owner::health_description(id,status)));
        self.channel_id.send_message(&*self.http,crate::imessage_owner::health_message(id,status)).await?;
        Ok(())
    }
    async fn post_owner_alert(&self, notice:&augmentagent_store::alert_schedule::AlertNotice)
        -> Result<String,ApprovalError> {
        self.mirror_to_inbox(&owner_alert_inbox_text(notice));
        let owner=self.owner_id.ok_or_else(||ApprovalError::Discord("DISCORD_ALLOWED_USER_ID is required for owner alerts".into()))?;
        let channel=self.channel_id.to_channel(&*self.http).await.map_err(|e|ApprovalError::Discord(e.to_string()))?;
        let guild=match channel {serenity::all::Channel::Guild(c)=>c.guild_id.to_string(),_=>"@me".into()};
        let status=self.store.as_ref().and_then(|s|s.owner_alert_text_status(&notice.alert.id).ok().flatten());
        let message=crate::owner_alerts::message(notice,owner,chrono::Utc::now().timestamp_millis(),status.as_deref());
        let posted=self.channel_id.send_message(&*self.http,message).await
            .map_err(|e|ApprovalError::Discord(e.to_string()))?;
        Ok(format!("https://discord.com/channels/{}/{}/{}",guild,self.channel_id,posted.id))
    }
    /// #2873 — after a web decision, redraw the card the way a click on it does.
    async fn refresh_owner_alert(&self,message_url:&str,alert:&augmentagent_store::owner_alerts::OwnerAlert)
        ->Result<(),ApprovalError> {
        let Some((channel,message))=crate::owner_alerts::card_ids(message_url) else {
            return Err(ApprovalError::Discord(format!("not an owner alert card link: {message_url}")));
        };
        let channel=serenity::all::ChannelId::new(channel);
        let posted=channel.message(&*self.http,serenity::all::MessageId::new(message)).await
            .map_err(|e|ApprovalError::Discord(e.to_string()))?;
        let update=crate::owner_alerts::status_update(alert,chrono::Utc::now().timestamp_millis(),&posted.embeds);
        channel.edit_message(&*self.http,posted.id,update).await
            .map_err(|e|ApprovalError::Discord(e.to_string()))?;
        Ok(())
    }
    async fn note_compose_activity(&self, action_id: &str, email: &Email) -> Result<(), ApprovalError> {
        match crate::note_compose_card(&self.http, self.channel_id, action_id).await {
            Ok(true) => Ok(()),
            Ok(false) => self.post_flag_notice(email, &format!("You texted this person since composing; Approve still sends the composed text (ref {}).", &action_id[..8.min(action_id.len())])).await,
            Err(error) => Err(ApprovalError::Discord(error.to_string())),
        }
    }

    async fn post_approval(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
    ) -> Result<(), ApprovalError> {
        // First post for this action — redraft count is always 0 here. Revise
        // / quick-refine re-renders go through the event handler, which reads
        // the persisted count.
        let message = approval_message(action_id, email, draft, 0);
        // Match the one-shot compose poster if a response was lost in transit.
        let message = if email.platform == "imessage" && email.kind == "compose" {
            let key: String = action_id.chars().filter(|c| *c != '-').take(20).collect();
            message.nonce(serenity::all::Nonce::String(format!("imsg-{key}"))).enforce_nonce(true)
        } else { message };
        self.channel_id
            .send_message(&*self.http, message)
            .await
            .map_err(|e| ApprovalError::Discord(e.to_string()))?;
        Ok(())
    }

    async fn post_approval_noted(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
        note: &str,
    ) -> Result<(), ApprovalError> {
        let message = approval_message_noted(action_id, email, draft, 0, note);
        self.channel_id
            .send_message(&*self.http, message)
            .await
            .map_err(|e| ApprovalError::Discord(e.to_string()))?;
        Ok(())
    }

    fn can_post_autonomy_notice(&self) -> bool {
        true
    }

    async fn post_autonomy_notice(
        &self,
        notice: &crate::autonomy::AutonomyNotice,
    ) -> Result<String, ApprovalError> {
        self.mirror_to_inbox(&notice.text());
        let message = crate::autonomy::autonomy_notice_message(notice);
        let sent = self
            .channel_id
            .send_message(&*self.http, message)
            .await
            .map_err(|e| ApprovalError::Discord(e.to_string()))?;
        Ok(sent.id.get().to_string())
    }

    async fn post_trust_notice(
        &self,
        notice: &crate::autonomy::TrustNotice,
    ) -> Result<(), ApprovalError> {
        self.mirror_to_inbox(&notice.text());
        let message = crate::autonomy::trust_notice_message(notice);
        self.channel_id
            .send_message(&*self.http, message)
            .await
            .map_err(|e| ApprovalError::Discord(e.to_string()))?;
        Ok(())
    }

    async fn post_flag_notice(
        &self,
        email: &Email,
        reason: &str,
    ) -> Result<(), ApprovalError> {
        self.mirror_to_inbox(&flag_inbox_text(email, reason));
        let message = flag_notice_message(email, reason);
        self.channel_id
            .send_message(&*self.http, message)
            .await
            .map_err(|e| ApprovalError::Discord(e.to_string()))?;
        Ok(())
    }

    async fn post_scheduled_notice(
        &self,
        action_id: &str,
        email: &Email,
        sends_at_local: &str,
        sends_at_ms: i64,
        to_display: &str,
    ) -> Result<Option<(u64, u64)>, ApprovalError> {
        // Same approval channel as the cards — the notice IS the card's
        // replacement in the carousel (#501). The returned ids are persisted
        // by the caller so the engine can retire the notice at fire time.
        let message = scheduled_notice_message(
            action_id,
            email,
            sends_at_local,
            sends_at_ms,
            to_display,
        );
        let sent = self
            .channel_id
            .send_message(&*self.http, message)
            .await
            .map_err(|e| ApprovalError::Discord(e.to_string()))?;
        Ok(Some((sent.channel_id.get(), sent.id.get())))
    }

    async fn post_approval_card(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
        redraft_count: u32,
    ) -> Result<Option<(u64, u64)>, ApprovalError> {
        // Back-to-queue repost (#501): honor the persisted redraft count so
        // a refined-to-cap card doesn't get its quick-refine row back, and
        // return the ids so the caller can roll the post back on a lost CAS.
        let message = approval_message(action_id, email, draft, i64::from(redraft_count));
        let sent = self
            .channel_id
            .send_message(&*self.http, message)
            .await
            .map_err(|e| ApprovalError::Discord(e.to_string()))?;
        Ok(Some((sent.channel_id.get(), sent.id.get())))
    }

    async fn delete_message(
        &self,
        channel_id: u64,
        message_id: u64,
    ) -> Result<(), ApprovalError> {
        ChannelId::new(channel_id)
            .delete_message(&*self.http, MessageId::new(message_id))
            .await
            .map_err(|e| ApprovalError::Discord(e.to_string()))
    }
}

/// #1289 — a decision taken on another surface (Slack) redraws the Discord
/// card in place: a still-pending action (a revise elsewhere) gets the
/// current draft; a decided one loses its buttons and says what happened,
/// with the #1199 recovery pointer for a superseded draft. The card is found
/// the same way the startup sweep finds it (its button IDs in the last 100
/// channel messages), so no Discord message ID has to be stored. A card
/// Discord itself resolved is already gone and is simply not found.
#[async_trait]
impl crate::sync::ApprovalCardSurface for DiscordApprovalBroker {
    fn surface_name(&self) -> &'static str {
        "discord"
    }

    async fn redraw_cards(&self, action_id: &str, origin: &str) {
        let Some(store) = self.store.as_deref() else {
            return;
        };
        let row = match store.get_action_with_email(action_id) {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(e) => {
                warn!(action_id, "discord redraw: could not load the action: {e}");
                return;
            }
        };
        let status = row.action.status.as_str();
        let edit =
            match crate::outcome::card_status_line(status, row.action.error_message.as_deref()) {
                None => {
                    let count = store.redraft_count(action_id).unwrap_or(0);
                    let draft = crate::append_envelope_markers(
                        row.action.draft_body.clone().unwrap_or_default(),
                        Some(store),
                        action_id,
                        &row.email.from,
                        None,
                    );
                    approval_edit_message(action_id, &row.email, &draft, count)
                }
                Some(line) => EditMessage::new()
                    .content(format!("{line} _(decided on {origin})_"))
                    .components(vec![]),
            };
        match crate::edit_card_for_action(&self.http, self.channel_id, action_id, edit).await {
            Ok(true) => info!(action_id, origin, "discord card redrawn"),
            Ok(false) => {}
            Err(e) => warn!(action_id, "discord redraw failed: {e:#}"),
        }
    }
}

#[cfg(test)]
mod inbox_mirror_tests {
    //! #3232 — every Discord-only notice is mirrored into the app's Inbox
    //! thread, before and regardless of the Discord post.
    use super::*;
    use augmentagent_store::alert_schedule::AlertNotice;
    use augmentagent_store::owner_alerts::{AlertState, OwnerAlert, Urgency};
    use augmentagent_store::web_chat::INBOX_THREAD_ID;

    /// A broker whose Discord HTTP goes to a closed local port, so every
    /// Discord call fails fast: the inbox must not depend on it.
    fn offline_broker(store: Arc<Store>) -> DiscordApprovalBroker {
        let http = serenity::http::HttpBuilder::new("Bot fixture-token")
            .proxy("http://127.0.0.1:9")
            .ratelimiter_disabled(true)
            .build();
        DiscordApprovalBroker {
            http: Arc::new(http),
            bot_user_id: None,
            channel_id: ChannelId::new(1),
            owner_id: Some(UserId::new(2)),
            store: Some(store),
        }
    }

    /// The Inbox thread's messages, read the way the dashboard reads them.
    fn inbox_texts(db: &std::path::Path) -> Vec<String> {
        let conn = augmentagent_store::rusqlite::Connection::open(db).unwrap();
        let mut q = conn
            .prepare("SELECT text FROM web_chat_messages WHERE thread_id = ?1 ORDER BY seq")
            .unwrap();
        q.query_map([INBOX_THREAD_ID], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    fn email() -> Email {
        Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: "m1".into(),
            thread_id: None,
            from: "Dana <dana@example.com>".into(),
            subject: "Lease renewal".into(),
            body: String::new(),
            date: String::new(),
            account_entity_id: None,
            platform: "gmail".into(),
            kind: "dm".into(),
        }
    }

    #[tokio::test]
    async fn every_notice_kind_reaches_the_inbox_even_when_discord_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let store = Arc::new(Store::open(&db).unwrap());
        let broker = offline_broker(store.clone());

        assert!(broker.post_flag_notice(&email(), "asks to sign by Friday").await.is_err());
        assert!(broker.post_digest("#general in Code & Coffee", "Three threads about the launch.").await.is_err());
        assert!(broker
            .post_trust_notice(&crate::autonomy::TrustNotice { newly_pending: vec![("dana".into(), "h".into())], alerts: vec![] })
            .await
            .is_err());
        assert!(broker.post_imessage_owner_health(7, "unhealthy").await.is_err());
        let alert = OwnerAlert {
            id: "a1".into(),
            source_url: "https://mail.google.com/mail/?authuser=o%40e.com#all/t1".into(),
            sender: "Bank".into(),
            action: "Call the bank about the hold".into(),
            reason: "card frozen".into(),
            urgency: Urgency::High,
            due_at_ms: None,
            timezone: "America/New_York".into(),
            meeting_id: None,
            expires_at_ms: 0,
            text_after_ms: 0,
            state: AlertState::Open,
            created_at_ms: 0,
            updated_at_ms: 0,
            snoozed_until_ms: None,
        };
        let notice = AlertNotice { id: 1, alert, details: None, triggers: 1, attempt: 1 };
        assert!(broker.post_owner_alert(&notice).await.is_err());

        let texts = inbox_texts(&db);
        assert_eq!(texts.len(), 5, "{texts:#?}");
        assert!(texts[0].contains("Lease renewal") && texts[0].contains("dana@example.com") && texts[0].contains("asks to sign by Friday"), "{}", texts[0]);
        assert!(texts[1].contains("#general in Code & Coffee") && texts[1].contains("Three threads"), "{}", texts[1]);
        assert!(texts[2].contains("Trusted contacts changed") && texts[2].contains("dana"), "{}", texts[2]);
        assert!(texts[3].contains("iMessage"), "{}", texts[3]);
        assert!(texts[4].contains("Call the bank about the hold") && texts[4].contains("Bank")
            && texts[4].contains("https://mail.google.com/mail/?authuser=o%40e.com#all/t1"), "{}", texts[4]);
    }

    #[tokio::test]
    async fn a_broker_without_a_store_still_posts_to_discord_only() {
        let mut broker = offline_broker(Arc::new(Store::open(tempfile::tempdir().unwrap().path().join("x.db")).unwrap()));
        broker.store = None;
        assert!(broker.post_flag_notice(&email(), "r").await.is_err(), "Discord is still attempted");
    }
}
