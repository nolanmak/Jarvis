//! Serenity event handler.
//!
//! Routes button clicks + modal submits to the injected `ApprovalActionHandler`
//! (which owns sqlite + Gmail + reasoner access). Approvals are resolved via
//! the database, so old cards remain valid indefinitely.
//!
//! Also routes qualifying messages in the query channel (or DMs) to the
//! `QueryHandler` for wiki-ask answers.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serenity::all::{
    ActionRowComponent, Attachment, ButtonKind, Channel, ChannelId, ChannelType, CommandDataOptionValue,
    CommandInteraction, CommandOptionType, Context, CreateAttachment, CreateCommand,
    CreateCommandOption,
    CreateInteractionResponse, CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
    CreateMessage, EditInteractionResponse, EditMessage, EventHandler, GetMessages, Http, Interaction, Message, MessageId,
    MessageReference, Ready, UserId, VoiceServerUpdateEvent, VoiceState,
};
use tracing::{debug, info, warn};

// #939 — shared PDF/DOCX → text pipeline (pdftotext, then Mistral OCR for
// scanned PDFs). Lives in a leaf crate so this crate stays below channel-core.
use augmentagent_docs::inbound::{self, InboundKind};
use augmentagent_docs::{extract_text, DocKind, OcrClient};

use crate::broker::BrokerState;
use crate::custom_id::{CustomId, Verb};
use crate::layout::{
    approval_message, extract_feedback, extract_fill_values, fill_ask_modal, fill_feedback,
    recompose_button_row, revise_failure_notice, revise_modal, revise_result_prefix, schedule_modal,
    split_needs_input, SCHEDULE_CUSTOM_VALUE,
};
use crate::ApprovalActionOutcome;
// #1289 — outcome copy shared with the Slack approval surface.
use crate::outcome::{describe, offers_recompose, redraft_produced_no_card};
#[cfg(test)]
use crate::outcome::resolved_message;
use crate::voice_bridge::VoiceBinding;

const DISCORD_MSG_LIMIT: usize = 1900;
static NEXT_VOICE_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_voice_generation() -> u64 {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    NEXT_VOICE_GENERATION.fetch_max(millis.saturating_mul(1000), Ordering::SeqCst);
    NEXT_VOICE_GENERATION.fetch_add(1, Ordering::SeqCst)
}

fn voice_command() -> CreateCommand {
    CreateCommand::new("voice")
        .description("Connect this conversation to your current voice channel")
        .add_option(CreateCommandOption::new(CommandOptionType::SubCommand, "start", "Join your voice channel")
            .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "agent", "Claude or Codex")
                .add_string_choice("Claude", "claude")
                .add_string_choice("Codex", "codex"))
            .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "stt", "Speech recognition provider")
                .add_string_choice("Deepgram", "deepgram").add_string_choice("ElevenLabs", "elevenlabs"))
            .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "tts", "Spoken reply provider")
                .add_string_choice("Deepgram", "deepgram").add_string_choice("ElevenLabs", "elevenlabs")))
        .add_option(CreateCommandOption::new(CommandOptionType::SubCommand, "provider", "Switch speech vendors in this conversation")
            .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "stt", "Speech recognition provider")
                .add_string_choice("Deepgram", "deepgram").add_string_choice("ElevenLabs", "elevenlabs"))
            .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "tts", "Spoken reply provider")
                .add_string_choice("Deepgram", "deepgram").add_string_choice("ElevenLabs", "elevenlabs")))
        .add_option(CreateCommandOption::new(CommandOptionType::SubCommand, "status", "Show voice binding and native session"))
        .add_option(CreateCommandOption::new(CommandOptionType::SubCommand, "stop", "Leave voice and keep text context"))
        .add_option(CreateCommandOption::new(CommandOptionType::SubCommand, "interrupt", "Stop the current spoken reply"))
}

/// Fail-closed owner-allowlist check (#303). Returns `true` only when an
/// allowlist is configured (`DISCORD_ALLOWED_USER_ID`) *and* the actor matches
/// it. When `allowed_user_id` is `None` this returns `false`, so every gated
/// action is refused rather than served to an arbitrary Discord user — the
/// opposite of the previous `if let Some(allowed) = …` guards, which skipped
/// the check entirely (fail-open) when no allowlist was configured.
fn is_authorized(allowed_user_id: Option<UserId>, actor: UserId) -> bool {
    matches!(allowed_user_id, Some(allowed) if allowed == actor)
}

fn is_query_thread(kind: ChannelType, parent: Option<ChannelId>, query: ChannelId) -> bool {
    matches!(kind, ChannelType::NewsThread | ChannelType::PublicThread | ChannelType::PrivateThread)
        && parent == Some(query)
}

async fn is_query_conversation(ctx: &Context, msg: &Message, queries: &[ChannelId]) -> bool {
    is_query_channel(ctx, msg.guild_id, msg.channel_id, queries).await
}

/// `channel_id` is one of `queries` or a thread directly under one.
async fn is_query_channel(
    ctx: &Context,
    guild_id: Option<serenity::all::GuildId>,
    channel_id: ChannelId,
    queries: &[ChannelId],
) -> bool {
    if queries.is_empty() { return false; }
    if queries.contains(&channel_id) { return true; }
    let Some(guild_id) = guild_id else { return false; };
    let cached = ctx.cache.guild(guild_id).and_then(|guild| {
        guild.threads.iter().find(|thread| thread.id == channel_id).map(|t| (t.kind, t.parent_id))
    });
    let (kind, parent) = match cached {
        Some(found) => found,
        None => match channel_id.to_channel(&ctx.http).await {
            Ok(Channel::Guild(channel)) => (channel.kind, channel.parent_id),
            _ => return false,
        },
    };
    queries.iter().any(|query| is_query_thread(kind, parent, *query))
}

pub struct Handler {
    pub state: Arc<BrokerState>,
}

impl Handler {
    async fn voice_command_reply(&self, ctx: &Context, command: &CommandInteraction) -> String {
        if !is_authorized(self.state.allowed_user_id, command.user.id) {
            return "Only the configured owner can control Discord voice.".into();
        }
        if !self.state.voice_enabled {
            return "Discord voice is disabled on this bot.".into();
        }
        let Some(guild_id) = command.guild_id else {
            return "Voice requires a server channel; group calls and DMs are unsupported.".into();
        };
        if !is_query_channel(ctx, Some(guild_id), command.channel_id, &self.state.conversation_channels()).await {
            return "Run `/voice` from the configured conversation channel or one of its threads.".into();
        }
        let Some(bridge) = &self.state.voice_bridge else {
            return "Voice sidecar is unavailable. Check its service and Unix socket, then retry.".into();
        };
        let Some(option) = command.data.options.first() else {
            return "Use `/voice start`, `provider`, `status`, `stop`, or `interrupt`.".into();
        };
        let guild = guild_id.get().to_string();
        let conversation = format!("{}:{}", guild_id.get(), command.channel_id.get());
        let speech_option = |name: &str| -> Option<String> {
            let CommandDataOptionValue::SubCommand(options) = &option.value else { return None; };
            options.iter().find_map(|item| {
                if item.name != name { return None; }
                match &item.value {
                    CommandDataOptionValue::String(value) if matches!(value.as_str(), "deepgram" | "elevenlabs") => Some(value.clone()),
                    _ => None,
                }
            })
        };
        match option.name.as_str() {
            "start" => {
                if !bridge.is_connected() {
                    return format!("Voice sidecar is {}. Check its service and retry after it reconnects.", bridge.transport_status());
                }
                let requested_agent = match &option.value {
                    CommandDataOptionValue::SubCommand(options) => options.iter().find_map(|item| {
                        if item.name == "agent" {
                            if let CommandDataOptionValue::String(value) = &item.value {
                                return Some(value.as_str());
                            }
                        }
                        None
                    }),
                    _ => None,
                };
                let Some(store) = &self.state.store else {
                    return "Voice conversation storage is unavailable.".into();
                };
                let owner_voice = ctx.cache.guild(guild_id)
                    .and_then(|guild| guild.voice_states.get(&command.user.id).and_then(|state| state.channel_id));
                let Some(voice_channel) = owner_voice else {
                    return "Join an existing server voice channel, then run `/voice start` here.".into();
                };
                match voice_channel.to_channel(&ctx.http).await {
                    Ok(Channel::Guild(channel)) if channel.kind == ChannelType::Voice => {},
                    _ => return "Join a regular server voice channel; Stage channels are unsupported.".into(),
                }
                let channel = command.channel_id.get().to_string();
                let mut bound = match store.discord_conversation(&guild, &channel) {
                    Ok(bound) => bound,
                    Err(error) => return format!("Could not read voice conversation: {error}"),
                };
                if let Some(existing) = &bound {
                    if existing.uncertain {
                        return "The native conversation has an uncertain turn. Inspect it before starting voice.".into();
                    }
                    if requested_agent.is_some_and(|agent| agent != existing.provider) {
                        return format!("This conversation is already bound to {} session {}; starting another agent would break continuity.",
                            existing.provider, existing.native_session_id);
                    }
                } else {
                    let Some(handler) = &self.state.query_handler else {
                        return "Native agent routing is unavailable.".into();
                    };
                    if let Some(agent) = requested_agent {
                        if !matches!(agent, "claude" | "codex") {
                            return "Choose Claude or Codex for a new voice conversation.".into();
                        }
                        let _ = handler.model_command_in_guild(Some(guild_id.get()),
                            command.channel_id.get(), &format!("/model set {agent}")).await;
                        if handler.selected_model(command.channel_id.get()).await.ok().flatten().as_deref() != Some(agent) {
                            return format!("Could not select {agent} for this conversation; use `/model set {agent}` first.");
                        }
                    }
                    let history = fetch_conversation_context(ctx, command.channel_id,
                        MessageId::new(command.id.get()), self.state.bot_user_id.get().copied(),
                        self.state.allowed_user_id).await;
                    let audit = crate::AuditCtx {
                        session_id: format!("{}:voice-start-{}", channel, command.id.get()),
                        guild_id: Some(guild_id.get()), http: Some(Arc::clone(&ctx.http)),
                        channel_id: Some(command.channel_id), owner_authorized: true,
                    };
                    if let Err(error) = handler.answer_turn(&audit, &history,
                        "Start a voice conversation with me. Respond with a brief greeting.").await {
                        return format!("Could not initialize native voice conversation: {error}");
                    }
                    bound = match store.discord_conversation(&guild, &channel) {
                        Ok(Some(bound)) => Some(bound),
                        Ok(None) => return "The native agent did not report a session ID; voice was not started.".into(),
                        Err(error) => return format!("Could not read native session: {error}"),
                    };
                }
                let bound = bound.expect("native session was created or already bound");
                let Some(bot_id) = self.state.bot_user_id.get() else {
                    return "Discord bot is still connecting; retry shortly.".into();
                };
                let binding = VoiceBinding {
                    guild_id: guild.clone(), conversation_id: conversation.clone(),
                    text_channel_id: channel.clone(),
                    voice_channel_id: voice_channel.get().to_string(),
                    owner_id: command.user.id.get().to_string(),
                    bot_user_id: bot_id.get().to_string(),
                    generation: next_voice_generation(),
                    stt_provider: speech_option("stt"),
                    tts_provider: speech_option("tts"),
                };
                match bridge.start(binding).await {
                    Ok(()) => format!("Joining <#{}> for this conversation. Native {} session {} is bound; listening will begin when the voice connection is ready.",
                        voice_channel.get(), bound.provider, bound.native_session_id),
                    Err(error) => format!("Could not start Discord voice: {error}"),
                }
            }
            "provider" => {
                let Some(mut binding) = bridge.binding(&guild) else {
                    return "Start voice in this conversation before switching providers.".into();
                };
                if binding.conversation_id != conversation {
                    return format!("Voice is bound to {} in this server.", binding.conversation_id);
                }
                let stt = speech_option("stt");
                let tts = speech_option("tts");
                if stt.is_none() && tts.is_none() {
                    return "Choose STT, TTS, or both providers to switch.".into();
                }
                if let Some(stt) = stt { binding.stt_provider = Some(stt); }
                if let Some(tts) = tts { binding.tts_provider = Some(tts); }
                if let Err(error) = bridge.stop(&guild, &conversation).await {
                    return format!("Could not stop voice before switching providers: {error}");
                }
                binding.generation = next_voice_generation();
                match bridge.start(binding.clone()).await {
                    Ok(()) => format!("Switching speech providers in the same conversation: STT {}, TTS {}. Rejoining <#{}>.",
                        binding.stt_provider.as_deref().unwrap_or("default"),
                        binding.tts_provider.as_deref().unwrap_or("default"), binding.voice_channel_id),
                    Err(error) => format!("Voice stopped, but the new providers could not start: {error}. The text session remains available."),
                }
            }
            "status" => {
                let Some(binding) = bridge.binding(&guild) else {
                    return format!("Voice is {}; the text conversation remains available.",
                        if bridge.transport_status() == "reconnecting" { "reconnecting" } else { "stopped" });
                };
                if binding.conversation_id != conversation {
                    return format!("Voice is bound to {} in this server.", binding.conversation_id);
                }
                let session = self.state.store.as_ref()
                    .and_then(|store| store.discord_conversation(&guild, &command.channel_id.get().to_string()).ok().flatten());
                let audio_state = bridge.status(&guild, &conversation).await
                    .unwrap_or_else(|_| "disconnected".into());
                match session {
                    Some(session) => format!("Voice binding: <#{}> ↔ <#{}>. Native {} session {}. Audio state: {}. Speech: STT {}, TTS {}.",
                        command.channel_id.get(), binding.voice_channel_id, session.provider, session.native_session_id, audio_state,
                        binding.stt_provider.as_deref().unwrap_or("default"),
                        binding.tts_provider.as_deref().unwrap_or("default")),
                    None => "Voice binding is active, but its native session could not be read.".into(),
                }
            }
            "stop" => match bridge.stop(&guild, &conversation).await {
                Ok(()) => "Voice stopped. Continue typing here in the same native session.".into(),
                Err(error) => format!("Could not stop Discord voice: {error}"),
            },
            "interrupt" => match bridge.interrupt(&guild, &conversation).await {
                Ok(()) => "Current spoken reply interrupted.".into(),
                Err(error) => format!("Could not interrupt Discord voice: {error}"),
            },
            _ => "Use `/voice start`, `provider`, `status`, `stop`, or `interrupt`.".into(),
        }
    }
}

/// #1396 — posted for a turn a daemon restart interrupted. It is not re-run,
/// because its tools may already have acted.
pub const INTERRUPTED_TURN_NOTICE: &str = "Jarvis restarted while working on this, so it stopped \
     part-way and was not run again (it may already have done some of the work). Send it again \
     if you still need it.";

/// #1774 — the owner-facing text for a failed query turn. When a host signal
/// (deploy restart) stopped the provider, the turn runner has already closed
/// the turn as interrupted in the store; the owner gets the #1396 restart
/// notice, not a "provider unavailable" error — the provider said nothing.
pub fn failed_turn_reply(error: &impl std::fmt::Display, interrupted: bool) -> String {
    if interrupted {
        INTERRUPTED_TURN_NOTICE.to_string()
    } else {
        format!("wiki query failed: {error}")
    }
}

/// #2413 — the host serving a hosted bank-link URL. A hosted link authorizes
/// a bank connection for whoever opens it, so a generated reply carrying one
/// is never posted. Mirrors
/// `augmentagent_channel_core::outbound_scrub::HOSTED_LINK_HOST` but kept
/// local so the approval crate doesn't take a dependency on channel-core (the
/// dep edge runs the other way); the test pins the two together.
const HOSTED_LINK_HOST: &str = "secure.plaid.com";

/// What we log and show for a reply [`HOSTED_LINK_HOST`] made unsendable. The
/// matched URL never reaches a log line, the notice, or the channel.
const HOSTED_LINK_CLASSIFICATION: &str = "hosted_link_url";

/// Name the condition that makes `answer` unsendable whole, if any. The whole
/// reply goes rather than the line carrying the link: an answer with that line
/// removed is still an answer written around handing the link over.
fn unsendable_reply_classification(answer: &str) -> Option<&'static str> {
    carries_hosted_link(answer).then_some(HOSTED_LINK_CLASSIFICATION)
}

/// Does `text` carry a URL served by [`HOSTED_LINK_HOST`]?
///
/// The *parsed host* is what matches, not a substring of the text (#2641): a
/// mixed-case host and an explicit port address the same hosted link, while
/// the same name sitting in a path, a query, a userinfo field or a longer host
/// addresses something else entirely. Scanning lowercased text lets a shouted
/// scheme parse too; only the host is read, so nothing else cares.
fn carries_hosted_link(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    lowered
        .split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '(' | ')' | '[' | ']'))
        .filter_map(|token| {
            let start = token.find("http")?;
            let raw = token[start..].trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?'));
            reqwest::Url::parse(raw).ok()
        })
        .any(|url| url.host_str() == Some(HOSTED_LINK_HOST))
}

/// #2413 — the owner-facing text for a withheld reply. It names the
/// classification and nothing of what matched.
fn withheld_reply_notice(classification: &str) -> String {
    format!(
        "This answer was withheld before posting: it carried a {classification} that must not \
         be published to a channel. Ask again without it."
    )
}

/// Where to post the notice for an interrupted turn: its channel, and the
/// message to reply to when the turn is a text turn (`<channel>:<message>`).
/// Any other turn ID (speech) gets a channel-level notice. `None` only when
/// the channel itself is not a Discord ID.
pub fn interrupted_turn_target(
    turn: &augmentagent_store::InterruptedDiscordTurn,
) -> Option<(ChannelId, Option<MessageId>)> {
    let channel = turn.channel_id.parse::<u64>().ok().filter(|id| *id != 0)?;
    let message = turn
        .turn_id
        .strip_prefix(&format!("{}:", turn.channel_id))
        .and_then(|rest| rest.parse::<u64>().ok())
        .filter(|id| *id != 0)
        .map(MessageId::new);
    Some((ChannelId::new(channel), message))
}

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        info!("discord broker ready as {}", ready.user.name);
        if let Some(store)=self.state.store.as_ref() {
            ctx.data.write().await.insert::<OwnerMirrorKey>(Arc::new(crate::imessage_owner::OwnerSurface::new(store.clone())));
        }
        // Stash the bot's own user id so `message()` can tell the bot's prior
        // replies apart from the user's questions when building conversation
        // context for follow-ups.
        let bot_user_id = ready.user.id;
        let _ = self.state.bot_user_id.set(bot_user_id);
        if self.state.query_handler.is_some() && self.state.allowed_user_id.is_some()
            && !self.state.autoship_delivery_started.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let state = Arc::downgrade(&self.state);
            let transport = crate::autoship::DiscordTransport(Arc::clone(&ctx.http));
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    let Some(state) = state.upgrade() else { break; };
                    let handler = state.query_handler.clone();
                    let owner = state.allowed_user_id;
                    let bot = state.bot_user_id.get().copied();
                    drop(state);
                    let (Some(handler), Some(owner), Some(bot)) = (handler, owner, bot) else { break; };
                    if crate::autoship::drain_queued(handler.as_ref(), &transport, bot.get(), owner.get()).await.is_err() {
                        warn!("could not read queued autoship acknowledgements");
                    }
                }
            });
        }
        if let Some(bridge) = &self.state.voice_bridge {
            bridge.set_shard(ctx.shard.clone()).await;
        }
        self.state.mark_ready();

        if self.state.voice_enabled {
            if let Some(query) = self.state.query_channel_id {
                let http = Arc::clone(&ctx.http);
                tokio::spawn(async move {
                    match query.to_channel(&http).await {
                        Ok(Channel::Guild(channel)) => {
                            if let Err(error) = channel.guild_id.create_command(&http, voice_command()).await {
                                warn!("could not register Discord voice command: {error}");
                            }
                        }
                        _ => warn!("could not find Discord guild for voice command registration"),
                    }
                });
            }
        }

        // #2798 — `/crm` in the private Jarvis server and in the servers of
        // the extra conversation channels (where its output is shared-view).
        if self.state.wiki_root.is_some() && self.state.allowed_user_id.is_some() {
            let channels = self.state.conversation_channels();
            let http = Arc::clone(&ctx.http);
            tokio::spawn(async move {
                let mut guilds = Vec::new();
                for channel in channels {
                    if let Ok(Channel::Guild(c)) = channel.to_channel(&http).await {
                        if !guilds.contains(&c.guild_id) {
                            guilds.push(c.guild_id);
                        }
                    }
                }
                for guild in guilds {
                    if let Err(error) = guild.create_command(&http, crate::crm_cmd::crm_command()).await {
                        warn!("could not register Discord /crm command: {error}");
                    }
                }
            });
        }

        // #1396 — tell the owner about turns the previous process died on.
        // They are already closed in the store; drained so a re-identify
        // does not repeat the notice.
        let interrupted = std::mem::take(
            &mut *self.state.interrupted_turns.lock().expect("interrupted turns poisoned"),
        );
        if !interrupted.is_empty() {
            let http = Arc::clone(&ctx.http);
            tokio::spawn(async move {
                for turn in interrupted {
                    let Some((channel, message)) = interrupted_turn_target(&turn) else {
                        warn!(turn_id = %turn.turn_id, "interrupted Discord turn has no channel to notify");
                        continue;
                    };
                    let mut builder = CreateMessage::new().content(INTERRUPTED_TURN_NOTICE);
                    if let Some(message) = message {
                        builder = builder.reference_message(MessageReference::from((channel, message)));
                    }
                    if let Err(error) = channel.send_message(&*http, builder).await {
                        warn!(turn_id = %turn.turn_id, "could not post interrupted-turn notice: {error}");
                    }
                }
            });
        }

        // One-shot scrollback sweep: delete approval cards whose actions are
        // already resolved. Catches cards left from previous runs or from
        // sends that crashed before the active-path cleanup ran.
        if let Some(handler) = self.state.action_handler.clone() {
            let channel_id = self.state.approval_channel_id;
            let ctx_clone = ctx.clone();
            tokio::spawn(async move {
                sweep_resolved_cards(&ctx_clone, channel_id, bot_user_id, handler).await;
            });
        }
    }

    async fn voice_state_update(&self, _ctx: Context, _old: Option<VoiceState>, new: VoiceState) {
        let Some(bridge) = &self.state.voice_bridge else { return; };
        let Some(guild_id) = new.guild_id else { return; };
        let guild = guild_id.get().to_string();
        let user = new.user_id.get().to_string();
        let channel = new.channel_id.map(|id| id.get().to_string());
        if let Some(binding) = bridge.binding(&guild) {
            if user == binding.owner_id && channel.as_deref() != Some(&binding.voice_channel_id) {
                if let Err(error) = bridge.stop(&guild, &binding.conversation_id).await {
                    warn!("could not detach Discord voice after owner departure: {error}");
                }
                return;
            }
        }
        if let Err(error) = bridge.forward_voice_state(
            &guild, &user, channel.as_deref(), &new.session_id,
        ).await {
            warn!("could not forward Discord voice state to sidecar: {error}");
        }
    }

    async fn voice_server_update(&self, _ctx: Context, event: VoiceServerUpdateEvent) {
        let Some(bridge) = &self.state.voice_bridge else { return; };
        let Some(guild_id) = event.guild_id else { return; };
        let guild = guild_id.get().to_string();
        if let Some(endpoint) = event.endpoint {
            if let Err(error) = bridge.forward_voice_server(&guild, &endpoint, &event.token).await {
                warn!("could not forward Discord voice server update to sidecar: {error}");
            }
        } else if let Some(binding) = bridge.binding(&guild) {
            if let Err(error) = bridge.stop(&guild, &binding.conversation_id).await {
                warn!("could not detach Discord voice after endpoint loss: {error}");
            }
        }
    }

    async fn message_update(&self,ctx:Context,_old:Option<Message>,new:Option<Message>,event:serenity::all::MessageUpdateEvent) {
        let Some(store)=self.state.store.as_ref() else {return};
        let surface=crate::imessage_owner::OwnerSurface::new(store.clone());
        if !surface.active() {return}
        let message=match new {
            Some(message)=>message,
            None=>match event.channel_id.message(&ctx.http,event.id).await {Ok(m)=>m,Err(_)=>return},
        };
        if self.state.bot_user_id.get()!=Some(&message.author.id) {return}
        let (parent,peer)=match message.channel_id.to_channel(&ctx.http).await {
            Ok(Channel::Guild(c))=>(c.parent_id.map(|p|p.get()),None),
            Ok(Channel::Private(c))=>(None,Some(c.recipient.id.get())),
            _=>(None,None),
        };
        if let Err(error)=surface.mirror_discord(&message,parent,peer) {warn!("owner mirror update failed: {error}");}
    }

    async fn message(&self, ctx: Context, msg: Message) {
        // #2398 — a question the owner relayed through a trusted webhook.
        // Decided first, from the webhook id alone, because the message is
        // bot-authored and never carries the owner's id. `Some` only for a
        // listed webhook posting in the query channel itself.
        let relay = crate::relay::relayed_query(&crate::relay::trusted_ids(), crate::relay::Facts {
            webhook_id: msg.webhook_id.map(|id| id.get()),
            application_id: msg.application_id.map(|id| id.get()),
            channel_id: msg.channel_id.get(),
            is_dm: msg.guild_id.is_none(),
            query_channel_id: self.state.query_channel_id.map(|id| id.get()),
            bot_user_id: self.state.bot_user_id.get().map(|id| id.get()),
            owner_configured: self.state.allowed_user_id.is_some(),
        });
        if msg.author.bot && relay.is_none() {
            if self.state.bot_user_id.get()==Some(&msg.author.id) {
                if let Some(store)=self.state.store.as_ref() {
                    let surface=crate::imessage_owner::OwnerSurface::new(store.clone());
                    if surface.active() {
                        let (parent,peer)=match msg.channel_id.to_channel(&ctx.http).await {
                            Ok(Channel::Guild(c))=>(c.parent_id.map(|p|p.get()),None),
                            Ok(Channel::Private(c))=>(None,Some(c.recipient.id.get())),
                            _=>(None,None),
                        };
                        if let Err(error)=surface.mirror_discord(&msg,parent,peer) {
                            warn!("owner iMessage mirror failed: {error}");
                        }
                    }
                }
            }
            return;
        }
        let Some(handler) = &self.state.query_handler else {
            return;
        };

        if relay.is_none() && !is_authorized(self.state.allowed_user_id, msg.author.id) {
            debug!(
                "ignoring message from unauthorized user {} (allowlist configured: {})",
                msg.author.id.get(),
                self.state.allowed_user_id.is_some()
            );
            return;
        }

        let is_dm = msg.guild_id.is_none();
        let in_query_channel = is_query_conversation(&ctx, &msg, &self.state.conversation_channels()).await;
        if !is_dm && !in_query_channel {
            return;
        }

        let user_text = msg.content.trim().to_string();
        // #2398 — a relayed message is a question and nothing else. Text that
        // would be an owner command is refused here, before any dispatcher,
        // and every dispatcher below is also skipped for it.
        if let Some(webhook_id) = relay {
            info!(via_relay = true, webhook_id, channel_id = %msg.channel_id, msg_id = %msg.id,
                "discord query relayed through trusted webhook");
            if crate::relay::is_command_like(&user_text) {
                info!(via_relay = true, webhook_id, "relayed command refused");
                let builder = CreateMessage::new().content(crate::relay::NO_COMMANDS)
                    .reference_message(MessageReference::from((msg.channel_id, msg.id)));
                if msg.channel_id.send_message(&ctx.http, builder).await.is_err() {
                    warn!("failed to post relay command refusal");
                }
                return;
            }
        }
        let relayed = relay.is_some();
        // #2219 — the yolo-thread gate. In a yolo thread only `/yolo`,
        // `/search` and plain text (a yolo turn) are handled; no other owner
        // command runs there. An unreadable registry pauses every thread under
        // the query channel; DMs and the query channel itself can never be
        // yolo threads and are unaffected.
        let is_query_root = self.state.query_channel_id == Some(msg.channel_id);
        let thread_mark = augmentagent_store::yolo_threads::mark(msg.channel_id.get());
        let yolo_thread = thread_mark == augmentagent_store::yolo_threads::ThreadMark::Yes;
        // Extra conversation channels are roots too: never yolo threads.
        let is_conversation_root = is_query_root || self.state.extra_query_channel_ids.contains(&msg.channel_id);
        if thread_mark == augmentagent_store::yolo_threads::ThreadMark::Unknown && !is_dm && !is_conversation_root {
            let builder = CreateMessage::new()
                .content(format!("Yolo thread registry is unreadable ({}); threads are paused until it is fixed.",
                    augmentagent_store::yolo_threads::config_path().display()))
                .reference_message(MessageReference::from((msg.channel_id, msg.id)));
            if msg.channel_id.send_message(&ctx.http, builder).await.is_err() {
                warn!("failed to post yolo registry notice");
            }
            return;
        }
        let autoship_context = crate::autoship::Context {
            bot: self.state.bot_user_id.get().map(|id| id.get()).unwrap_or(0),
            owner: self.state.allowed_user_id.map(|id| id.get()),
            author: msg.author.id.get(), channel: msg.channel_id.get(), message: msg.id.get(),
            guild: msg.guild_id.map(|id| id.get()),
        };
        if !yolo_thread && !relayed {
        match crate::autoship::dispatch(handler.as_ref(), &crate::autoship::DiscordTransport(Arc::clone(&ctx.http)),
            &autoship_context, &user_text).await {
            Ok(false) => {},
            Ok(true) => return,
            Err(_) => { warn!("autoship command or delivery failed; message withheld from ordinary chat"); return; }
        }
        }
        // #1496: consume phone setup before attachments, history, native turn
        // claims or model inference, even if the phone adapter is unavailable.
        let phone_context = crate::phone::PhoneCommandContext {
            guild_id: msg.guild_id.map(|id| id.get()),
            bot_user_id: self.state.bot_user_id.get().map(|id| id.get()).unwrap_or(0),
            channel_id: msg.channel_id.get(),
            author_id: msg.author.id.get(),
            message_id: msg.id.get(),
        };
        let phone_reply = if yolo_thread || relayed { None } else {
            crate::phone::dispatch(handler.as_ref(), &phone_context, &user_text).await
        };
        if let Some(reply) = phone_reply {
            let builder = CreateMessage::new().content(reply)
                .reference_message(MessageReference::from((msg.channel_id, msg.id)));
            if msg.channel_id.send_message(&ctx.http, builder).await.is_err() {
                warn!("failed to post phone command reply");
            }
            return;
        }
        // Model selection is an owner control, never part of the model prompt.
        // This runs after the existing fail-closed allowlist and before any
        // attachment download or history collection.
        let model_reply = if yolo_thread || relayed { None } else {
            crate::phone::model_command(handler.as_ref(), &phone_context, &user_text).await
        };
        if let Some(reply) = model_reply {
            let builder = CreateMessage::new().content(reply)
                .reference_message(MessageReference::from((msg.channel_id, msg.id)));
            if let Err(error) = msg.channel_id.send_message(&ctx.http, builder).await {
                warn!("failed to post model command reply: {error}");
            }
            return;
        }
        // #2208 — other owner text commands (`/search`). Same position and
        // rules as the model command above: owner only, never model input.
        let command_ctx = crate::owner_text::OwnerCommandCtx {
            guild_id: msg.guild_id.map(|guild| guild.get()),
            channel_id: msg.channel_id.get(),
            message_id: msg.id.get(),
            is_dm,
            is_query_channel: is_query_root,
            query_channel_id: self.state.query_channel_id.map(|channel| channel.get()),
        };
        let owner_command = if relayed { None } else { handler.owner_text_command(command_ctx, &user_text).await };
        if let Some(outcome) = owner_command {
            let reply = match outcome {
                crate::owner_text::OwnerCommandOutcome::Reply(reply) => reply,
                crate::owner_text::OwnerCommandOutcome::OpenYoloThread { intro } => {
                    open_yolo_thread(&ctx.http, &msg, &intro).await
                }
            };
            let builder = CreateMessage::new().content(reply)
                .reference_message(MessageReference::from((msg.channel_id, msg.id)));
            if let Err(error) = msg.channel_id.send_message(&ctx.http, builder).await {
                warn!("failed to post owner command reply: {error}");
            }
            return;
        }
        // Anything else that looks like a command does not run in a yolo
        // thread. Bare words that are commands elsewhere (`model …`,
        // `loop …`) are plain text here.
        if yolo_thread && user_text.split_whitespace().next().is_some_and(|first| first.starts_with('/') || first.starts_with('!')) {
            let builder = CreateMessage::new().content(crate::owner_text::NOT_IN_YOLO_THREAD)
                .reference_message(MessageReference::from((msg.channel_id, msg.id)));
            if msg.channel_id.send_message(&ctx.http, builder).await.is_err() {
                warn!("failed to post yolo thread command refusal");
            }
            return;
        }
        let AttachmentPartition {
            images,
            text_files,
            docs,
            mut rejected,
        } = partition_attachments(&msg.attachments);
        let compute_enabled = !yolo_thread && self.state.allowed_user_id.is_some() && msg.guild_id.is_none()
            && matches!(std::env::var("AUGMENTAGENT_COMPUTE_ENABLED").as_deref(), Ok("true" | "1"));
        let compute_files: Vec<_> = if compute_enabled {
            msg.attachments.iter().filter(|a| crate::compute_inputs::eligible(
                &a.filename, a.content_type.as_deref(), u64::from(a.size))).cloned().collect()
        } else { Vec::new() };
        rejected.retain(|rejection| !compute_files.iter().any(|a| a.filename == rejection.filename));
        if user_text.is_empty()
            && images.is_empty()
            && text_files.is_empty()
            && docs.is_empty()
            && compute_files.is_empty()
        {
            // Rejected-only path: tell the user what was dropped, don't ping
            // the reasoner. Otherwise the message is truly empty — return.
            if let Some(footer) = format_rejection_footer(&rejected) {
                let builder = CreateMessage::new()
                    .content(footer)
                    .reference_message(MessageReference::from((msg.channel_id, msg.id)));
                if let Err(e) = msg.channel_id.send_message(&ctx.http, builder).await {
                    warn!("failed to post rejection footer: {e}");
                }
            }
            return;
        }

        // `!journal` — ShadowNote journaling write-back (#428).
        // Handled inline, never routed to wiki-ask. The slow
        // path (compose LLM call + KMS + AppSync) runs off the event loop.
        if let Some(cmd) = crate::journal_cmd::parse_journal_command(&user_text).filter(|_| !relayed) {
            use crate::journal_cmd::{JournalCmd, JOURNAL_NOT_CONFIGURED, JOURNAL_USAGE};
            let ops = self.state.journal_ops.clone();
            let ctx_for_history = ctx.clone();
            let http = ctx.http.clone();
            let channel_id = msg.channel_id;
            let msg_id = msg.id;
            let bot_user_id = self.state.bot_user_id.get().copied();
            let allowed_user_id = self.state.allowed_user_id;
            tokio::spawn(async move {
                let reply = match (ops, cmd) {
                    (_, JournalCmd::Usage) => JOURNAL_USAGE.to_string(),
                    (None, _) => JOURNAL_NOT_CONFIGURED.to_string(),
                    (Some(ops), JournalCmd::Text(text)) => ops
                        .save_text(None, &text)
                        .await
                        .unwrap_or_else(|user_facing_err| user_facing_err),
                    (Some(ops), JournalCmd::Done { title }) => {
                        let history = fetch_conversation_context(
                            &ctx_for_history,
                            channel_id,
                            msg_id,
                            bot_user_id,
                            allowed_user_id,
                        )
                        .await;
                        if history.trim().is_empty() {
                            "I couldn't read any recent conversation to compose from — \
                             write the entry directly with `!journal <text>`."
                                .to_string()
                        } else {
                            ops.compose_and_save(&history, title)
                                .await
                                .unwrap_or_else(|user_facing_err| user_facing_err)
                        }
                    }
                };
                send_chunks_reply_chain(
                    &http,
                    channel_id,
                    msg_id,
                    chunk_for_discord(&reply),
                    Vec::new(),
                    "journal command reply",
                )
                .await;
            });
            return;
        }

        // `!loops` — list / stop running `claude` CLI processes (#176).
        // Distinct from `/loop` below (which is the in-process scheduler).
        // Matched first because the visual similarity to `/loop` makes
        // ordering load-bearing. Owner gating: the allowlist check at the
        // top of this handler already returned for non-allowed users; the
        // refusal in `process_loops::handle` covers the no-allowlist case
        // (without an allowlist, *anyone* DMing the bot could kill host
        // processes — refuse the command entirely in that mode).
        if !relayed && (user_text == "!loops" || user_text.starts_with("!loops ")) {
            let allowlist_active = self.state.allowed_user_id.is_some();
            let text = user_text.clone();
            let http = ctx.http.clone();
            let channel_id = msg.channel_id;
            let msg_id = msg.id;
            tokio::spawn(async move {
                let reply = crate::process_loops::handle(&text, allowlist_active).await;
                for chunk in chunk_for_discord(&reply) {
                    let builder = CreateMessage::new()
                        .content(chunk)
                        .reference_message(MessageReference::from((channel_id, msg_id)));
                    if let Err(e) = channel_id.send_message(&*http, builder).await {
                        warn!("failed to post !loops reply: {e}");
                        break;
                    }
                }
            });
            return;
        }

        // `loop` / `/loop` — user-defined scheduled tasks (#104). Handled
        // inline; never routed to the wiki query handler.
        // Leading `/` is optional — `match_loop_prefix` accepts either form
        // as long as it's word-bounded (so `loops are nice` isn't matched).
        if !yolo_thread && !relayed && crate::loops::match_loop_prefix(&user_text).is_some() {
            let owner = msg.author.id.get().to_string();
            let channel_ref = msg.channel_id.get().to_string();
            let subcommand = crate::loops::match_loop_prefix(&user_text)
                .unwrap_or("")
                .trim()
                .split_whitespace()
                .next()
                .unwrap_or("");
            let model = if matches!(subcommand, "" | "help" | "list" | "stop") {
                Ok(None)
            } else {
                handler.selected_model(msg.channel_id.get()).await
            };
            let reply = match model {
                Ok(model) => crate::loops::handle_loop_command_with_model(
                    self.state.store.as_deref(),
                    self.state.loop_parser.as_deref(),
                    &owner,
                    &channel_ref,
                    &user_text,
                    model.as_deref(),
                ).await,
                Err(error) => format!("⚠️ couldn't read model selection: {error}"),
            };
            send_chunks_reply_chain(
                &ctx.http,
                msg.channel_id,
                msg.id,
                chunk_for_discord(&reply),
                Vec::new(),
                "loop command reply",
            )
            .await;
            return;
        }

        let handler = Arc::clone(handler);
        let ctx_for_history = ctx.clone();
        let http = ctx.http.clone();
        let channel_id = msg.channel_id;
        let msg_id = msg.id;
        let guild_id = msg.guild_id.map(|guild| guild.get());
        let bot_user_id = self.state.bot_user_id.get().copied();
        let allowed_user_id = self.state.allowed_user_id;
        let wiki_root = self.state.wiki_root.clone();
        let voice_bridge = self.state.voice_bridge.clone();
        let store = self.state.store.clone();

        info!(%channel_id, %msg_id, "discord query received");
        tokio::spawn(async move {
            // #2914 — this turn's `aa-img-<msg_id>-*` files (images and their
            // `.name` sidecars) go when the turn ends, however it ends.
            let image_cleanup = crate::owner_images::TurnImageCleanup::new(
                crate::owner_images::IMAGE_TMP_DIR,
                msg_id.get(),
            );
            // Fetch recent messages in this channel/DM so follow-up questions
            // see the prior exchange. Bounded by age + char cap inside the fn.
            // #2219 — everything this turn does runs under the yolo flag when
            // the message is in a yolo thread; the isolation checks key on it.
            let history = crate::interaction::yolo_turn(yolo_thread, fetch_conversation_context(
                &ctx_for_history,
                channel_id,
                msg_id,
                bot_user_id,
                allowed_user_id,
            ))
            .await;

            // Download attachments to /tmp so the reasoner's Read tool can open
            // them. Partial success is fine — we proceed with whatever landed
            // and warn about the rest. PDF/DOCX attachments are converted to
            // text via pdftotext/pandoc and join downloaded_txts so the prompt
            // path treats them uniformly.
            // #2219 — a yolo turn takes no attachments: PDF and DOCX
            // attachments are registered under the wiki, which normal turns
            // read, and the model is text-only.
            let had_attachments = !images.is_empty() || !text_files.is_empty() || !docs.is_empty();
            // #2398 — nor does a relayed query: documents are registered
            // under the wiki, which is a change the owner did not make.
            let (images, text_files, docs) = if yolo_thread || relayed {
                (Vec::new(), Vec::new(), Vec::new())
            } else {
                (images, text_files, docs)
            };
            let downloaded_imgs = download_images(&images, msg_id.get()).await;
            let mut downloaded_txts = download_text_files(&text_files, msg_id.get()).await;
            let signable_root = signable_root(wiki_root.as_deref(), allowed_user_id);
            let extracted_docs = extract_doc_attachments(&docs, msg_id.get(), signable_root).await;
            // #2914/#995 — the owner's own files (images, text files and
            // document originals, not the extractions) are archived to S3 and
            // indexed (a silent no-op without a bucket); yolo and relayed
            // turns have none here.
            let archived = if allowed_user_id.is_some() && !relayed && !yolo_thread {
                let today = chrono::Utc::now().with_timezone(&crate::timeparse::owner_zone()).date_naive();
                let conversation = channel_id.get().to_string();
                let source = crate::owner_images::TurnSource {
                    surface: "discord",
                    conversation: &conversation,
                    turn: msg_id.get(),
                    date: today,
                };
                let files = owner_files(&downloaded_imgs, &downloaded_txts, &extracted_docs);
                crate::owner_images::archive_owner_files(&source, &files).await
            } else {
                Vec::new()
            };
            downloaded_txts.extend(extracted_docs.text.iter().cloned());
            let mut current = build_owner_prompt(&user_text, &downloaded_imgs, &downloaded_txts, &archived);
            if yolo_thread && had_attachments {
                current.push_str("\n[attachments are not available in a yolo thread]");
            }
            if let Some(webhook_id) = relay {
                if had_attachments {
                    current.push_str("\n[attachments on a relayed message are not read]");
                }
                current = format!("{}{current}", crate::relay::prompt_note(webhook_id));
            }
            for notice in &extracted_docs.notices {
                current.push('\n');
                current.push_str(notice);
            }
            let compute_inputs = match crate::compute_inputs::download(&compute_files).await {
                Ok(inputs) => inputs,
                Err(_) => {
                    current.push_str("\nRaw compute attachments could not be imported. Do not claim to have computed results from unavailable inputs.");
                    None
                }
            };
            let selected = compute_inputs.as_ref().map(|inputs| inputs.files.clone()).unwrap_or_default();
            if !selected.is_empty() {
                current.push_str(&format!("\nRaw files selected for computeInputs (alias to original attachment name): {}", serde_json::to_string(&compute_inputs.as_ref().expect("nonempty selection").labels).unwrap_or_default()));
            }

            // #125: Liveness signal. Discord's typing indicator auto-expires
            // after ~10s, so we kick one off immediately and re-broadcast on a
            // ~9s tick until the reasoner returns. Failures here are cosmetic
            // (network blip, missing perm) — log and keep going so a typing
            // glitch never blocks the actual reply.
            //
            // #132 / #201 — Build the per-request audit context so the
            // reasoner can record tool calls into the NDJSON audit log and
            // post side-channel notifications back to THIS channel on
            // high-risk tool calls (Write/Edit/Bash/...).
            let audit_ctx = crate::AuditCtx {
                session_id: format!("{}:{}", channel_id, msg_id),
                guild_id,
                http: Some(http.clone()),
                channel_id: Some(channel_id),
                owner_authorized: allowed_user_id.is_some(),
            };
            let result = run_with_typing(
                &http,
                channel_id,
                crate::interaction::yolo_turn(yolo_thread, crate::interaction::owner_history(
                    allowed_user_id.is_some() && (is_dm || in_query_channel),
                    crate::compute_inputs::SELECTED.scope(selected, crate::phone::answer_turn(handler.as_ref(), &phone_context, &audit_ctx, &history, &current)))),
            ).await;
            // Every message posted for a yolo turn starts with this line.
            // A reply to a relayed query says so on its first line.
            let yolo_tag = if yolo_thread {
                Some(handler.yolo_tag())
            } else {
                relayed.then(|| crate::relay::REPLY_TAG.to_string())
            };
            info!(%channel_id, %msg_id, success = result.is_ok(), "discord query completed");

            // Best-effort cleanup. Tempfiles aren't load-bearing for the reply
            // we're about to post, so we tolerate failures.
            drop(image_cleanup);
            for path in downloaded_txts.iter().map(|f| &f.path) {
                if let Err(e) = tokio::fs::remove_file(path).await {
                    warn!("failed to remove tempfile {}: {e}", path.display());
                }
            }

            let footer = format_rejection_footer(&rejected);

            match result {
                Ok(answer) => {
                    // #2413 — refuse the answer whole before any of it is
                    // prepared, posted or spoken.
                    if let Some(classification) = unsendable_reply_classification(&answer) {
                        warn!(%channel_id, %msg_id, classification, "withheld generated reply");
                        let mut notice = withheld_reply_notice(classification);
                        if let Some(tag) = &yolo_tag {
                            notice = format!("{tag}\n{notice}");
                        }
                        let builder = CreateMessage::new()
                            .content(notice)
                            .reference_message(MessageReference::from((channel_id, msg_id)));
                        if let Err(post_err) = channel_id.send_message(&*http, builder).await {
                            warn!("failed to post withheld-reply notice: {post_err}");
                        }
                        return;
                    }
                    // #440 — pull `ATTACH:` markers out of the answer and
                    // deliver the referenced wiki files on the first chunk.
                    let (mut answer, attachments) =
                        crate::attachments::prepare_answer_delivery(&answer, wiki_root.as_deref())
                            .await;
                    if let Some(f) = &footer {
                        // Append before chunking so a long answer's footer
                        // still ends up in the final Discord message.
                        answer.push_str("\n\n");
                        answer.push_str(f);
                    }
                    let chunks = chunk_for_discord(&answer);
                    let chunks = match &yolo_tag {
                        Some(tag) => crate::owner_text::tag_chunks(tag, chunks, DISCORD_MSG_LIMIT),
                        None => chunks,
                    };
                    send_chunks_reply_chain(
                        &http,
                        channel_id,
                        msg_id,
                        chunks,
                        attachments,
                        "wiki answer chunk",
                    )
                    .await;
                    let final_spoken = handler.take_final_spoken(&audit_ctx.session_id);
                    // #2218 — an answer in a yolo thread is never spoken.
                    let yolo_thread = augmentagent_store::yolo_threads::closed_to_normal_turns(
                        augmentagent_store::yolo_threads::mark(channel_id.get()), true);
                    if !final_spoken && !yolo_thread && !answer.trim().is_empty() && answer.len() <= 12_000 {
                        if let (Some(bridge), Some(guild)) = (&voice_bridge, guild_id) {
                            let guild = guild.to_string();
                            let conversation = format!("{guild}:{}", channel_id.get());
                            if bridge.binding(&guild).as_ref().is_some_and(|binding|
                                binding.conversation_id == conversation) {
                                if let Err(error) = bridge.speak(&guild, &conversation,
                                    &format!("{}:final", audit_ctx.session_id), &answer).await {
                                    warn!("could not speak Discord text reply: {error}");
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    // #1626 — the owner sees this text in Discord; keep it in
                    // the daemon log too so a failed turn can be diagnosed
                    // without correlating Discord and the store by hand.
                    warn!(%channel_id, %msg_id, error = %e, "discord query failed");
                    let interrupted = store.as_deref().is_some_and(|store| {
                        store
                            .discord_turn_interrupted(&channel_id.to_string(), &audit_ctx.session_id)
                            .unwrap_or_else(|error| {
                                warn!("could not read interrupted-turn state: {error}");
                                false
                            })
                    });
                    let mut err_msg = failed_turn_reply(&e, interrupted);
                    if let Some(tag) = &yolo_tag {
                        err_msg = format!("{tag}\nfailed: {err_msg}");
                    }
                    if let Some(f) = &footer {
                        err_msg.push_str("\n\n");
                        err_msg.push_str(f);
                    }
                    let builder = CreateMessage::new()
                        .content(err_msg)
                        .reference_message(MessageReference::from((channel_id, msg_id)));
                    if let Err(post_err) = channel_id.send_message(&*http, builder).await {
                        warn!("failed to post wiki error: {post_err}");
                    }
                }
            }
        });
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(command) if command.data.name == "voice" => {
                let defer = CreateInteractionResponse::Defer(
                    CreateInteractionResponseMessage::new().ephemeral(true),
                );
                if let Err(error) = command.create_response(&ctx.http, defer).await {
                    warn!("could not acknowledge Discord voice command: {error}");
                    return;
                }
                let reply = self.voice_command_reply(&ctx, &command).await;
                match command.edit_response(&ctx.http,EditInteractionResponse::new().content(reply)).await {
                    Ok(posted)=>mirror_interaction_output(&ctx,posted,command.user.id,command.guild_id).await,
                    Err(error)=>warn!("could not post Discord voice command result: {error}"),
                }
            }
            Interaction::Command(command) if command.data.name == "crm" => {
                let surface = crate::crm_cmd::CrmSurface {
                    is_owner: is_authorized(self.state.allowed_user_id, command.user.id),
                    is_direct_message: command.guild_id.is_none()
                        && command.channel.as_ref().is_some_and(|c| c.kind == ChannelType::Private),
                    channel_id: command.channel_id.get(),
                    parent_id: command.channel.as_ref().and_then(|c| c.parent_id).map(|p| p.get()),
                    private_channel_id: self.state.query_channel_id.map(|c| c.get()),
                };
                let audience = crate::crm_cmd::crm_audience(surface);
                let private = audience == augmentagent_wiki::crm_contacts::Audience::Owner;
                let defer = CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new().ephemeral(!private));
                if let Err(error) = command.create_response(&ctx.http, defer).await {
                    warn!("could not acknowledge Discord /crm command: {error}");
                    return;
                }
                let reply = if !surface.is_owner {
                    "Only the configured owner can use /crm.".to_string()
                } else {
                    match (self.state.wiki_root.clone(), crate::crm_cmd::parse_crm(&command)) {
                        (None, _) => "The CRM needs a wiki directory (--wiki-dir).".to_string(),
                        (_, None) => "Use `/crm who`, `drifting`, `tag` or `stats`.".to_string(),
                        (Some(root), Some(sub)) => {
                            let today = chrono::Local::now().date_naive();
                            // A tag edit holds the same per-page lock as wiki ingest.
                            let lock = crate::crm_cmd::write_target(&root, &sub);
                            let run = move || async move {
                                tokio::task::spawn_blocking(move || crate::crm_cmd::run_crm(&root, &sub, audience, today))
                                    .await
                                    .map_err(|e| anyhow::anyhow!(e))
                            };
                            let out = match lock {
                                Some(path) => augmentagent_wiki::with_page_lock(&path, run).await,
                                None => run().await,
                            };
                            out.unwrap_or_else(|e| format!("The CRM command failed: {e}"))
                        }
                    }
                };
                if let Err(error) = command.edit_response(&ctx.http, EditInteractionResponse::new().content(reply)).await {
                    warn!("could not post Discord /crm result: {error}");
                }
            }
            Interaction::Component(comp) => {
                if comp.data.custom_id.starts_with("oa:") {
                    if !is_authorized(self.state.allowed_user_id, comp.user.id) {
                        ack_ephemeral(&ctx,&comp,"Only the configured owner can change this alert.").await;
                        return;
                    }
                    let response=match self.state.store.as_ref() {
                        Some(store)=>crate::interaction::local_decision(store,
                            &crate::interaction::DecisionContext { surface:"discord".into(),actor:comp.user.id.to_string(),conversation:comp.channel_id.to_string(),interaction_id:comp.id.to_string(),revision:None },
                            comp.data.custom_id.rsplit(':').next().unwrap_or(&comp.data.custom_id),
                            comp.data.custom_id.split(':').nth(1).unwrap_or("unknown"),"owner_alert","Owner alert control",
                            || crate::owner_alerts::control(store,&comp.data.custom_id,chrono::Utc::now().timestamp_millis()))
                            .unwrap_or_else(|e|format!("Alert outcome unconfirmed: {e}; check its state before repeating")),
                        None=>"Alert store unavailable".into(),
                    };
                    ack_ephemeral(&ctx,&comp,&response).await;
                    // Render persisted state, including for stale buttons or an audit error.
                    if let Some(store) = self.state.store.as_ref() {
                        if let Some((_, id)) = comp.data.custom_id.strip_prefix("oa:").and_then(|rest| rest.split_once(':')) {
                            match store.owner_alert(id) {
                                Ok(Some(alert)) => {
                                    let update = crate::owner_alerts::status_update(&alert, chrono::Utc::now().timestamp_millis(), &comp.message.embeds);
                                    if let Err(error) = comp.channel_id.edit_message(&ctx.http, comp.message.id, update).await {
                                        warn!(alert_id=%id, "owner alert card refresh failed: {error}");
                                        let _ = owner_component_followup(&ctx, &comp, CreateInteractionResponseFollowup::new()
                                            .ephemeral(true)
                                            .content("The alert card could not be refreshed. The control outcome above still applies; the card may show an older status.")).await;
                                    }
                                }
                                Ok(None) => {},
                                Err(error) => warn!(alert_id=%id, "could not read owner alert for card refresh: {error}"),
                            }
                        }
                    }
                    return;
                }
                // #1833 D10 — autonomy notice controls (Undo / Pause this
                // person / Pause all / Confirm): owner-only, routed to the
                // controls the CLI installed.
                if comp.data.custom_id.starts_with(crate::autonomy::CUSTOM_ID_PREFIX) {
                    if !is_authorized(self.state.allowed_user_id, comp.user.id) {
                        ack_ephemeral(&ctx, &comp, "Only the configured owner can change autonomy.").await;
                        return;
                    }
                    if let Err(e) = defer_ephemeral(&ctx, &comp).await {
                        warn!("failed to defer autonomy control: {e}");
                        return;
                    }
                    let text = crate::autonomy::handle_control(&comp.data.custom_id).await;
                    followup(&ctx, &comp, &text).await;
                    return;
                }
                let Some(cid) = CustomId::parse(&comp.data.custom_id) else {
                    debug!("unrecognized custom_id: {}", comp.data.custom_id);
                    return;
                };
                // #1507 — without this line the log cannot say which card a
                // click landed on; only its side effects were visible.
                info!(
                    action_id = %cid.action_id,
                    verb = cid.verb.as_str(),
                    "discord card control clicked"
                );
                // Enforce user allowlist on clicks.
                if !is_authorized(self.state.allowed_user_id, comp.user.id) {
                    ack_ephemeral(
                        &ctx,
                        &comp,
                        "You are not authorized to approve replies on this bot.",
                    )
                    .await;
                    return;
                }
                match cid.verb {
                    Verb::Approve => {
                        // Discord gives us 3 seconds to acknowledge an
                        // interaction. Defer immediately so the user doesn't
                        // see "something went wrong", then do the slow work
                        // (send_draft) and follow up with the result.
                        if let Err(e) = defer_ephemeral(&ctx, &comp).await {
                            warn!("failed to defer Approve: {e}");
                            return;
                        }
                        let handler = self.state.action_handler.clone();
                        let allowed = self.state.allowed_user_id;
                        let action_id = cid.action_id.clone();
                        let ctx_clone = ctx.clone();
                        let comp_clone = comp.clone();
                        tokio::spawn(async move {
                            let outcome = dispatch_component_approval(&comp_clone, allowed, handler).await;
                            match deliver_approval_outcome(&ctx_clone.http,&comp_clone,&outcome,&action_id).await {
                                Ok(posted)=>mirror_interaction_output(&ctx_clone,posted,comp_clone.user.id,comp_clone.guild_id).await,
                                Err(e)=>warn!(%action_id,"failed to deliver approval outcome: {e}"),
                            }
                        });
                    }
                    Verb::Skip => {
                        if let Err(e) = defer_ephemeral(&ctx, &comp).await {
                            warn!("failed to defer Skip: {e}");
                            return;
                        }
                        let handler = crate::interaction::contextual(self.state.action_handler.clone(), crate::interaction::DecisionContext {
                            surface: "discord".into(), actor: comp.user.id.to_string(),
                            conversation: comp.channel_id.to_string(), interaction_id: comp.id.to_string(),
                            revision: cid.revision.clone(),
                        });
                        let action_id = cid.action_id.clone();
                        let ctx_clone = ctx.clone();
                        let comp_clone = comp.clone();
                        tokio::spawn(async move {
                            let outcome = match handler {
                                Some(h) => h.skip(&action_id).await,
                                None => ApprovalActionOutcome::Failed {
                                    message: "no action handler configured".into(),
                                },
                            };
                            followup_with_recovery(&ctx_clone, &comp_clone, &outcome, &action_id)
                                .await;
                            if should_delete_source(&outcome) {
                                delete_source_message(
                                    &ctx_clone,
                                    comp_clone.channel_id,
                                    comp_clone.message.id,
                                    &action_id,
                                )
                                .await;
                            }
                        });
                    }
                    Verb::Revise => {
                        // Opening a modal IS the response — fast enough.
                        let modal = revise_modal(&cid.action_id, None);
                        if let Err(e) = owner_component_response(&ctx, &comp, CreateInteractionResponse::Modal(modal))
                            .await
                        {
                            warn!("failed to open revise modal: {e}");
                        }
                    }
                    Verb::FillAsk => {
                        // "Provide missing info" (#35 Phase 5). Re-read the
                        // persisted draft, decode the needs-input marker, and
                        // open a modal pre-labeled with each unresolved ask.
                        // Opening a modal IS the interaction response (fast).
                        let needs = self
                            .state
                            .store
                            .as_ref()
                            .and_then(|s| {
                                s.get_action_with_email(&cid.action_id).ok().flatten()
                            })
                            .and_then(|a| a.action.draft_body)
                            .map(|d| split_needs_input(&d).1)
                            .unwrap_or_default();
                        if needs.is_empty() {
                            ack_ephemeral(
                                &ctx,
                                &comp,
                                "Nothing left to fill in for this draft.",
                            )
                            .await;
                            return;
                        }
                        let modal = fill_ask_modal(&cid.action_id, &needs);
                        if let Err(e) = owner_component_response(&ctx, &comp, CreateInteractionResponse::Modal(modal))
                            .await
                        {
                            warn!("failed to open fill-ask modal: {e}");
                        }
                    }
                    Verb::QuickRefine => {
                        // Quick-refine StringSelect (#34): map the chosen
                        // preset id → canned feedback, route it through the
                        // SAME revise path as the free-form modal, re-render
                        // the card with the menu still attached so presets
                        // stack. Enforce MAX_REDRAFT_ITERATIONS.
                        let selected = match &comp.data.kind {
                            serenity::all::ComponentInteractionDataKind::StringSelect {
                                values,
                            } => values.first().cloned(),
                            _ => None,
                        };
                        let Some(preset_id) = selected else {
                            debug!("quick_refine: no preset selected");
                            return;
                        };
                        let Some(preset) = crate::presets::lookup(&preset_id) else {
                            ack_ephemeral(&ctx, &comp, "Unknown refine preset.").await;
                            return;
                        };
                        if let Err(e) = defer_ephemeral(&ctx, &comp).await {
                            warn!("failed to defer QuickRefine: {e}");
                            return;
                        }
                        let handler = crate::interaction::contextual(self.state.action_handler.clone(), crate::interaction::DecisionContext {
                            surface: "discord".into(), actor: comp.user.id.to_string(),
                            conversation: comp.channel_id.to_string(), interaction_id: comp.id.to_string(),
                            revision: cid.revision.clone(),
                        });
                        let action_id = cid.action_id.clone();
                        let approval_channel = self.state.approval_channel_id;
                        let store_for_capture = self.state.store.clone();
                        let feedback = preset.feedback.to_string();
                        let preset_id_owned = preset.id.to_string();
                        let ctx_clone = ctx.clone();
                        let comp_clone = comp.clone();

                        tokio::spawn(async move {
                            // Enforce the iteration cap before doing the work.
                            let already = store_for_capture
                                .as_ref()
                                .and_then(|s| s.redraft_count(&action_id).ok())
                                .unwrap_or(0);
                            if already >= crate::presets::MAX_REDRAFT_ITERATIONS {
                                followup(
                                    &ctx_clone,
                                    &comp_clone,
                                    "Refine limit reached for this draft — Approve, Skip, or use Revise for a free-form edit.",
                                )
                                .await;
                                return;
                            }

                            // Snapshot the pre-redraft action BEFORE revising
                            // (revise mutates draftBody in place) — needed for
                            // the (orig, feedback, revised) eval triple (#37).
                            // The email is retained too so a redraft that
                            // produces no card (#1190) can name the affected
                            // draft in the durable notice.
                            let snapshot = store_for_capture
                                .as_ref()
                                .and_then(|s| {
                                    s.get_action_with_email(&action_id).ok().flatten()
                                });
                            let original_draft = snapshot
                                .as_ref()
                                .map(|a| a.action.draft_body.clone().unwrap_or_default());

                            let outcome = match handler {
                                Some(h) => h.revise(&action_id, &feedback).await,
                                None => ApprovalActionOutcome::Failed {
                                    message: "no action handler configured".into(),
                                },
                            };

                            let repost = if let ApprovalActionOutcome::Revised {
                                email,
                                draft,
                            } = &outcome
                            {
                                if let (Some(store), Some(orig)) = (
                                    store_for_capture.as_ref(),
                                    original_draft.as_ref(),
                                ) {
                                    if let Err(e) = store.record_revision_triple(
                                        &action_id, orig, &feedback, draft,
                                    ) {
                                        warn!(
                                            action_id = %action_id,
                                            "quick_refine: record triple failed: {e}"
                                        );
                                    }
                                }
                                Some((email.clone(), draft.clone()))
                            } else {
                                None
                            };

                            followup_with_recovery(&ctx_clone, &comp_clone, &outcome, &action_id)
                                .await;

                            // #1190 — a redraft that produced no card leaves the
                            // old card in place with only an ephemeral trace,
                            // which a coincidental 🚩 triage flag can visually
                            // displace. Post a durable ⚠️ notice so the owner
                            // always knows the redraft did nothing — posted even
                            // when there is no snapshot (e.g. NotFound), which is
                            // the exact case that used to go silent. Best-effort:
                            // the channel post IS the durable sink, so a send
                            // failure (Discord outage) can only be logged; the
                            // ephemeral followup above remains as a fallback.
                            if let Some(notice) =
                                redraft_no_card_notice(&outcome, snapshot.as_ref().map(|a| &a.email))
                            {
                                if let Err(e) =
                                    approval_channel.send_message(&ctx_clone.http, notice).await
                                {
                                    warn!(
                                        action_id = %action_id,
                                        "quick_refine: failed to post no-card notice: {e}"
                                    );
                                }
                            }

                            let mut new_card_posted = false;
                            if let Some((email, draft)) = repost {
                                // Persist preset choice + bump the counter, then
                                // re-render with the post-increment count so the
                                // card shows the right version and drops the
                                // menu once the cap is hit.
                                let count = match store_for_capture.as_ref() {
                                    Some(s) => s
                                        .record_redraft(&action_id, Some(&preset_id_owned))
                                        .unwrap_or_else(|e| {
                                            warn!(
                                                action_id = %action_id,
                                                "quick_refine: record_redraft failed: {e}"
                                            );
                                            0
                                        }),
                                    None => 0,
                                };
                                info!(
                                    action_id = %action_id,
                                    preset = %preset_id_owned,
                                    redraft_count = count,
                                    "quick_refine applied"
                                );
                                // #1190 — lead the reposted card with the 🔁
                                // Revise-result header so it can never be read
                                // as a coincidental 🚩 triage notice.
                                let msg = approval_message(&action_id, &email, &draft, count)
                                    .content(revise_result_prefix());
                                match approval_channel
                                    .send_message(&ctx_clone.http, msg)
                                    .await
                                {
                                    Ok(_) => new_card_posted = true,
                                    Err(e) => warn!(
                                        action_id = %action_id,
                                        "quick_refine: re-post card failed: {e}"
                                    ),
                                }
                            }

                            let delete_old = match &outcome {
                                ApprovalActionOutcome::Revised { .. } => new_card_posted,
                                ApprovalActionOutcome::AlreadyResolved { .. } => true,
                                _ => false,
                            };
                            if delete_old {
                                delete_source_message(
                                    &ctx_clone,
                                    comp_clone.channel_id,
                                    comp_clone.message.id,
                                    &action_id,
                                )
                                .await;
                            }
                        });
                    }
                    Verb::SchedulePick => {
                        // Schedule select on the card (#501). The symbolic
                        // value is resolved to epoch-ms at CLICK time —
                        // cards sit for hours/days, so render-time
                        // resolution would drift.
                        let selected = match &comp.data.kind {
                            serenity::all::ComponentInteractionDataKind::StringSelect {
                                values,
                            } => values.first().cloned(),
                            _ => None,
                        };
                        let Some(token) = selected else {
                            debug!("schedule_pick: no option selected");
                            return;
                        };
                        if token == SCHEDULE_CUSTOM_VALUE {
                            // "Custom…" opens the free-text modal — a Modal
                            // response to a select interaction is legal in
                            // serenity 0.12 (same shape as Revise). Known
                            // cosmetic artifact: dismissing the modal leaves
                            // the select displaying "Custom…"; re-picking
                            // still works.
                            let modal = schedule_modal(&cid.action_id);
                            if let Err(e) = owner_component_response(&ctx, &comp,
                                    CreateInteractionResponse::Modal(modal),
                                )
                                .await
                            {
                                warn!("failed to open schedule modal: {e}");
                            }
                            return;
                        }
                        // #2286 — the owner's zone, the same one the select's
                        // placeholder names and confirmations show.
                        let at_ms = match crate::timeparse::resolve_token_in(
                            &token,
                            chrono::Utc::now().with_timezone(&crate::timeparse::owner_zone()),
                        ) {
                            Ok(v) => v,
                            Err(msg) => {
                                ack_ephemeral(&ctx, &comp, &msg).await;
                                return;
                            }
                        };
                        // Defer: the handler does store CAS + a Discord
                        // notice post — too slow for the 3s ack budget.
                        if let Err(e) = defer_ephemeral(&ctx, &comp).await {
                            warn!("failed to defer SchedulePick: {e}");
                            return;
                        }
                        let handler = crate::interaction::contextual(self.state.action_handler.clone(), crate::interaction::DecisionContext {
                            surface: "discord".into(), actor: comp.user.id.to_string(),
                            conversation: comp.channel_id.to_string(), interaction_id: comp.id.to_string(),
                            revision: cid.revision.clone(),
                        });
                        let action_id = cid.action_id.clone();
                        let ctx_clone = ctx.clone();
                        let comp_clone = comp.clone();
                        tokio::spawn(async move {
                            let outcome = match handler {
                                Some(h) => h.schedule(&action_id, at_ms).await,
                                None => ApprovalActionOutcome::Failed {
                                    message: "no action handler configured".into(),
                                },
                            };
                            followup_with_recovery(&ctx_clone, &comp_clone, &outcome, &action_id)
                                .await;
                            // The handler posted the scheduled notice; the
                            // actionable card is now retired (Scheduled) or
                            // was already stale (AlreadyResolved). The
                            // carousel advance happens on the handler side.
                            if should_delete_card_after_schedule(&outcome) {
                                delete_source_message(
                                    &ctx_clone,
                                    comp_clone.channel_id,
                                    comp_clone.message.id,
                                    &action_id,
                                )
                                .await;
                            }
                        });
                    }
                    Verb::SendNow | Verb::CancelSchedule | Verb::BackToQueue => {
                        // Scheduled-notice buttons (#501). Defer first —
                        // Send Now runs a full Composio send; Cancel and
                        // Back-to-queue do Gmail/store round-trips.
                        if let Err(e) = defer_ephemeral(&ctx, &comp).await {
                            warn!("failed to defer {:?}: {e}", cid.verb);
                            return;
                        }
                        let verb = cid.verb;
                        let handler = crate::interaction::contextual(self.state.action_handler.clone(), crate::interaction::DecisionContext {
                            surface: "discord".into(), actor: comp.user.id.to_string(),
                            conversation: comp.channel_id.to_string(), interaction_id: comp.id.to_string(),
                            revision: cid.revision.clone(),
                        });
                        let action_id = cid.action_id.clone();
                        let ctx_clone = ctx.clone();
                        let comp_clone = comp.clone();
                        tokio::spawn(async move {
                            let outcome = match handler {
                                Some(h) => match verb {
                                    Verb::SendNow => h.send_now(&action_id).await,
                                    Verb::CancelSchedule => {
                                        h.cancel_schedule(&action_id).await
                                    }
                                    _ => h.back_to_queue(&action_id).await,
                                },
                                None => ApprovalActionOutcome::Failed {
                                    message: "no action handler configured".into(),
                                },
                            };
                            followup_with_recovery(&ctx_clone, &comp_clone, &outcome, &action_id)
                                .await;
                            // The interaction's own message IS the notice
                            // for these verbs — remove it once the schedule
                            // left the scheduled state. Quiet best-effort:
                            // the handler usually already deleted it via the
                            // stored pointers.
                            if should_delete_notice(&outcome) {
                                delete_notice_message(
                                    &ctx_clone,
                                    comp_clone.channel_id,
                                    comp_clone.message.id,
                                    &action_id,
                                )
                                .await;
                            }
                        });
                    }
                    Verb::Recompose => {
                        // #1203 — one-click recovery button on the #1199
                        // recovery ephemeral. Restore a superseded draft:
                        // `superseded → pending`, a fresh card reposted, the
                        // row exempted from the reconcile sweep. The button
                        // lives on an EPHEMERAL followup, not the approval card,
                        // so there is no source message to delete — the handler
                        // posts the new card itself.
                        if let Err(e) = defer_ephemeral(&ctx, &comp).await {
                            warn!("failed to defer Recompose: {e}");
                            return;
                        }
                        let handler = crate::interaction::contextual(self.state.action_handler.clone(), crate::interaction::DecisionContext {
                            surface: "discord".into(), actor: comp.user.id.to_string(),
                            conversation: comp.channel_id.to_string(), interaction_id: comp.id.to_string(),
                            revision: cid.revision.clone(),
                        });
                        let action_id = cid.action_id.clone();
                        let ctx_clone = ctx.clone();
                        let comp_clone = comp.clone();
                        tokio::spawn(async move {
                            let outcome = match handler {
                                Some(h) => h.recompose(&action_id).await,
                                None => ApprovalActionOutcome::Failed {
                                    message: "no action handler configured".into(),
                                },
                            };
                            followup_with_recovery(&ctx_clone, &comp_clone, &outcome, &action_id)
                                .await;
                        });
                    }
                    Verb::LoopAck | Verb::LoopDismiss => {
                        // #1135 — reminder nag controls. `action_id` packs
                        // `loop_id@cycle_ms`; the store closes only that exact
                        // cycle (stale button / stopped loop are no-ops).
                        // Closing is a fast local write, so we ack inline.
                        let Some((loop_id, cycle_ms)) =
                            crate::layout::parse_reminder_action_id(&cid.action_id)
                        else {
                            ack_ephemeral(&ctx, &comp, "Already handled.").await;
                            return;
                        };
                        let dismissed = matches!(cid.verb, Verb::LoopDismiss);
                        let rows = match self.state.store.as_ref() {
                            Some(store) => {
                                match crate::interaction::local_decision(store,
                                    &crate::interaction::DecisionContext { surface:"discord".into(),actor:comp.user.id.to_string(),conversation:comp.channel_id.to_string(),interaction_id:comp.id.to_string(),revision:None },
                                    &cid.action_id,cid.verb.as_str(),"loop_reminder","Reminder cycle control",
                                    || Ok(store.acknowledge_nag_cycle(loop_id,cycle_ms)?)) {
                                    Ok(rows) => rows,
                                    Err(_) => {
                                        ack_ephemeral(&ctx,&comp,"Reminder outcome could not be recorded. Check its state before repeating.").await;
                                        return;
                                    }
                                }
                            }
                            None => 0,
                        };
                        if rows == 0 {
                            // Stale/double tap, resolved-elsewhere, or stopped
                            // loop. Say so and leave the message untouched.
                            ack_ephemeral(&ctx, &comp, "Already handled.").await;
                            return;
                        }
                        let note = if dismissed {
                            "💤 dismissed — I'll remind you next cycle."
                        } else {
                            "✅ acknowledged — done for now."
                        };
                        ack_ephemeral(&ctx, &comp, note).await;
                        // Finalize the source message: drop the buttons and
                        // stamp the outcome so it's clear the nag is resolved.
                        let mut new_content = comp.message.content.clone();
                        new_content.push_str("\n\n");
                        new_content.push_str(note);
                        if let Err(e) = comp
                            .channel_id
                            .edit_message(
                                &ctx.http,
                                comp.message.id,
                                EditMessage::new()
                                    .content(new_content)
                                    .components(vec![]),
                            )
                            .await
                        {
                            warn!(loop_id = %loop_id, "failed to finalize reminder message: {e}");
                        }
                    }
                    Verb::CalendarDecline => {
                        // #1224 — Decline on an auto-accept notice. The write
                        // is a provider round-trip, so defer first; on success
                        // the notice keeps its text, loses the button, and
                        // gains the outcome line.
                        if let Err(e) = defer_ephemeral(&ctx, &comp).await {
                            warn!("failed to defer calendar Decline: {e}");
                            return;
                        }
                        let handler = crate::interaction::contextual(self.state.action_handler.clone(), crate::interaction::DecisionContext {
                            surface: "discord".into(), actor: comp.user.id.to_string(),
                            conversation: comp.channel_id.to_string(), interaction_id: comp.id.to_string(),
                            revision: None,
                        });
                        let action_id = cid.action_id.clone();
                        let ctx_clone = ctx.clone();
                        let comp_clone = comp.clone();
                        tokio::spawn(async move {
                            let outcome = match handler {
                                Some(h) => h.calendar_decline(&action_id).await,
                                None => ApprovalActionOutcome::Failed {
                                    message: "no action handler configured".into(),
                                },
                            };
                            followup_with_recovery(&ctx_clone, &comp_clone, &outcome, &action_id)
                                .await;
                            let note = match &outcome {
                                ApprovalActionOutcome::CalendarResponded { .. } => "❌ Declined — the organizer has been told.",
                                ApprovalActionOutcome::AlreadyResolved { .. } => "❌ Already declined.",
                                _ => return,
                            };
                            let mut content = comp_clone.message.content.clone();
                            content.push('\n');
                            content.push_str(note);
                            if let Err(e) = comp_clone
                                .channel_id
                                .edit_message(
                                    &ctx_clone.http,
                                    comp_clone.message.id,
                                    EditMessage::new().content(content).components(vec![]),
                                )
                                .await
                            {
                                warn!(%action_id, "failed to finalize auto-accept notice: {e}");
                            }
                        });
                    }
                    Verb::ShowConversation => {
                        // #3108 — read-only and owner-only (checked above):
                        // the answer is ephemeral, never a channel post.
                        if let Err(e) = defer_ephemeral(&ctx, &comp).await {
                            warn!("failed to defer Show conversation: {e}");
                            return;
                        }
                        let reader = self.state.conversations.clone();
                        let action_id = cid.action_id.clone();
                        let ctx_clone = ctx.clone();
                        let comp_clone = comp.clone();
                        tokio::spawn(async move {
                            let text = show_conversation_text(reader.as_deref(), &action_id).await;
                            if let Err(e) = owner_component_followup(&ctx_clone, &comp_clone,
                                show_conversation_followup(&text)).await
                            {
                                warn!(%action_id, "failed to send conversation view: {e}");
                            }
                        });
                    }
                    Verb::ReviseModal | Verb::FillAskModal | Verb::ScheduleModal => {
                        debug!("unexpected modal verb on component interaction");
                    }
                }
            }
            Interaction::Modal(modal) => {
                let Some(cid) = CustomId::parse(&modal.data.custom_id) else {
                    return;
                };
                if !matches!(
                    cid.verb,
                    Verb::ReviseModal | Verb::FillAskModal | Verb::ScheduleModal
                ) {
                    return;
                }
                if !is_authorized(self.state.allowed_user_id, modal.user.id) {
                    let _ = owner_modal_response(&ctx, &modal,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("Not authorized.")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
                // Defer the modal submission immediately — the revise work
                // (reasoner call, create_draft, delete_draft) takes well over
                // 3s, which is Discord's interaction ack deadline.
                if let Err(e) = owner_modal_response(&ctx, &modal,
                        CreateInteractionResponse::Defer(
                            CreateInteractionResponseMessage::new().ephemeral(true),
                        ),
                    )
                    .await
                {
                    warn!("failed to defer modal submit: {e}");
                    return;
                }

                // #501 — custom-time schedule modal: parse the free text,
                // then the same `handler.schedule` path as a select pick.
                // Parse failure is an ephemeral followup and the card stays.
                if matches!(cid.verb, Verb::ScheduleModal) {
                    let input = extract_feedback(&modal.data.components).unwrap_or_default();
                    let handler = crate::interaction::contextual(self.state.action_handler.clone(), crate::interaction::DecisionContext {
                            surface: "discord".into(), actor: modal.user.id.to_string(),
                            conversation: modal.channel_id.to_string(), interaction_id: modal.id.to_string(),
                            revision: cid.revision.clone(),
                        });
                    let action_id = cid.action_id.clone();
                    let ctx_clone = ctx.clone();
                    let modal_clone = modal.clone();
                    tokio::spawn(async move {
                        let at_ms = match crate::timeparse::parse_send_at_in(
                            &input,
                            chrono::Utc::now().with_timezone(&crate::timeparse::owner_zone()),
                        ) {
                            Ok(v) => v,
                            Err(msg) => {
                                modal_followup(&ctx_clone, &modal_clone, &msg, &action_id)
                                    .await;
                                return;
                            }
                        };
                        let outcome = match handler {
                            Some(h) => h.schedule(&action_id, at_ms).await,
                            None => ApprovalActionOutcome::Failed {
                                message: "no action handler configured".into(),
                            },
                        };
                        modal_followup(
                            &ctx_clone,
                            &modal_clone,
                            &describe(&outcome),
                            &action_id,
                        )
                        .await;
                        if should_delete_card_after_schedule(&outcome) {
                            if let Some(src) = modal_clone.message.as_ref() {
                                delete_source_message(
                                    &ctx_clone,
                                    modal_clone.channel_id,
                                    src.id,
                                    &action_id,
                                )
                                .await;
                            }
                        }
                    });
                    return;
                }

                let feedback = match cid.verb {
                    Verb::FillAskModal => {
                        // Re-derive the unresolved asks from the persisted
                        // draft so submitted values pair to the right ask,
                        // then turn them into Revise feedback. Routing
                        // through the SAME revise path below means the draft
                        // is re-written with the concrete values and the
                        // needs-input marker is naturally dropped (the
                        // re-draft never re-emits it).
                        let needs = self
                            .state
                            .store
                            .as_ref()
                            .and_then(|s| {
                                s.get_action_with_email(&cid.action_id).ok().flatten()
                            })
                            .and_then(|a| a.action.draft_body)
                            .map(|d| split_needs_input(&d).1)
                            .unwrap_or_default();
                        let filled =
                            extract_fill_values(&modal.data.components, &needs);
                        if filled.is_empty() {
                            let _ = owner_modal_followup(&ctx, &modal,
                                    CreateInteractionResponseFollowup::new()
                                        .content(
                                            "No values supplied — draft unchanged.",
                                        )
                                        .ephemeral(true),
                                )
                                .await;
                            return;
                        }
                        fill_feedback(&filled)
                    }
                    _ => extract_feedback(&modal.data.components).unwrap_or_default(),
                };
                let handler = crate::interaction::contextual(self.state.action_handler.clone(), crate::interaction::DecisionContext {
                            surface: "discord".into(), actor: modal.user.id.to_string(),
                            conversation: modal.channel_id.to_string(), interaction_id: modal.id.to_string(),
                            revision: cid.revision.clone(),
                        });
                let action_id = cid.action_id.clone();
                let approval_channel = self.state.approval_channel_id;
                let store_for_capture = self.state.store.clone();
                let ctx_clone = ctx.clone();
                let modal_clone = modal.clone();

                tokio::spawn(async move {
                    // Snapshot the pre-Revise action BEFORE calling revise — the
                    // revise call mutates `actions.draftBody` in-place, so a
                    // post-call read would return the new draft. (#37) The email
                    // is retained too so a redraft that produces no card (#1190)
                    // can name the affected draft in the durable notice.
                    let snapshot = store_for_capture
                        .as_ref()
                        .and_then(|s| s.get_action_with_email(&action_id).ok().flatten());
                    let original_draft = snapshot
                        .as_ref()
                        .map(|a| a.action.draft_body.clone().unwrap_or_default());

                    let outcome = match handler {
                        Some(h) => h.revise(&action_id, &feedback).await,
                        None => ApprovalActionOutcome::Failed {
                            message: "no action handler configured".into(),
                        },
                    };

                    let repost = if let ApprovalActionOutcome::Revised { email, draft } =
                        &outcome
                    {
                        // Capture the (original, feedback, revised) triple for
                        // the draft-quality eval corpus (#37). Best-effort: a
                        // store error here must not break the user-facing
                        // Revise flow, so we just log and move on.
                        if let (Some(store), Some(orig)) =
                            (store_for_capture.as_ref(), original_draft.as_ref())
                        {
                            match store.record_revision_triple(
                                &action_id,
                                orig,
                                &feedback,
                                draft,
                            ) {
                                Ok(rev_id) => debug!(
                                    action_id = %action_id,
                                    revision_id = %rev_id,
                                    "revise: captured triple"
                                ),
                                Err(e) => warn!(
                                    action_id = %action_id,
                                    "revise: failed to record triple: {e}"
                                ),
                            }
                        }
                        Some((email.clone(), draft.clone()))
                    } else {
                        None
                    };

                    // Follow up on the deferred modal interaction.
                    let message = describe(&outcome);
                    if let Err(e) = owner_modal_followup(&ctx_clone, &modal_clone,
                            CreateInteractionResponseFollowup::new()
                                .content(message)
                                .ephemeral(true),
                        )
                        .await
                    {
                        warn!(action_id = %action_id, "revise: followup failed: {e}");
                    }

                    // #1190 — when the redraft produced no card at all (LLM
                    // error/refusal, #962 re-address failure, missing entity),
                    // the old card is (correctly) left in place and the only
                    // trace so far is the ephemeral followup above — which a
                    // coincidental 🚩 triage notice can visually displace. Post
                    // a durable, distinct ⚠️ channel notice so the owner always
                    // knows Revise did nothing — posted even when there is no
                    // snapshot (e.g. NotFound), the exact case that used to go
                    // silent. Best-effort: the channel post IS the durable sink,
                    // so a send failure (Discord outage) can only be logged; the
                    // ephemeral followup above remains as a fallback.
                    if let Some(notice) =
                        redraft_no_card_notice(&outcome, snapshot.as_ref().map(|a| &a.email))
                    {
                        if let Err(e) =
                            approval_channel.send_message(&ctx_clone.http, notice).await
                        {
                            warn!(
                                action_id = %action_id,
                                "revise: failed to post no-card notice: {e}"
                            );
                        }
                    }

                    // Post the new card BEFORE deleting the old one. If the
                    // re-post fails the old card stays as a fallback so the
                    // user isn't left without a card to act on.
                    let mut new_card_posted = false;
                    if let Some((email, draft)) = repost {
                        // Free-form Revise counts toward the visible draft
                        // version (#34) but records no preset. It's the
                        // explicit escape hatch, so we never block it.
                        let count = match store_for_capture.as_ref() {
                            Some(s) => s.record_redraft(&action_id, None).unwrap_or_else(|e| {
                                warn!(action_id = %action_id, "revise: record_redraft failed: {e}");
                                0
                            }),
                            None => 0,
                        };
                        // #473 — the revise flow recreates the Gmail draft
                        // with the card's stored envelope, so the reposted
                        // card must keep SHOWING it: a BCC that is applied
                        // but invisible is exactly the body/envelope mismatch
                        // the issue is about. Display-only (the captured
                        // triple and stored draftBody above stay clean);
                        // no envelope recorded → body passes through as-is.
                        let draft = append_envelope_markers(
                            draft,
                            store_for_capture.as_deref(),
                            &action_id,
                            &email.from,
                            None,
                        );
                        // #1190 — lead the reposted card with the 🔁 Revise-
                        // result header so it can never be read as a coincidental
                        // 🚩 triage notice.
                        let msg = approval_message(&action_id, &email, &draft, count)
                            .content(revise_result_prefix());
                        match approval_channel.send_message(&ctx_clone.http, msg).await {
                            Ok(_) => new_card_posted = true,
                            Err(e) => warn!(
                                action_id = %action_id,
                                "revise: failed to re-post approval card: {e}"
                            ),
                        }
                    }

                    // Delete the original card the modal was opened from. On
                    // Revised, only delete if the replacement actually posted.
                    // On AlreadyResolved, delete unconditionally — the card is
                    // stale and there's nothing to replace it with.
                    let delete_old = match &outcome {
                        ApprovalActionOutcome::Revised { .. } => new_card_posted,
                        ApprovalActionOutcome::AlreadyResolved { .. } => true,
                        _ => false,
                    };
                    if delete_old {
                        if let Some(src) = modal_clone.message.as_ref() {
                            delete_source_message(
                                &ctx_clone,
                                modal_clone.channel_id,
                                src.id,
                                &action_id,
                            )
                            .await;
                        }
                    }
                });
            }
            _ => {}
        }
    }
}

/// Run the reasoner future while keeping a Discord typing indicator alive in
/// `channel_id`. The indicator auto-expires after ~10s, so we kick one off
/// immediately and re-broadcast every `TYPING_REFRESH_SECS` until the future
/// resolves. Indicator-broadcast failures are logged and otherwise ignored —
/// the reply path must not depend on the typing UX succeeding. (#125)
async fn run_with_typing<F, T>(http: &Http, channel_id: ChannelId, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    // Poll the entire typing loop concurrently, including HTTP awaits. A
    // stalled initial ping or refresh must never prevent the answer future
    // from starting, progressing, or returning. Dropping this future also
    // cancels any pending ping; no detached typing task survives the answer.
    let typing = async {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(TYPING_REFRESH_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if let Err(e) = channel_id.broadcast_typing(http).await {
                debug!("broadcast_typing failed: {e}");
            }
        }
    };
    tokio::select! {
        biased;
        out = fut => out,
        _ = typing => unreachable!("typing loop runs until the answer completes"),
    }
}

const TYPING_REFRESH_SECS: u64 = 9;

// Private interaction replies are absent from gateway messages and REST history.
struct OwnerMirrorKey;
impl serenity::prelude::TypeMapKey for OwnerMirrorKey {
    type Value=Arc<crate::imessage_owner::OwnerSurface>;
}
async fn mirror_interaction_output(ctx:&Context,mut message:Message,actor:UserId,guild:Option<serenity::all::GuildId>) {
    let Some(surface)=ctx.data.read().await.get::<OwnerMirrorKey>().cloned() else {return};
    let Ok(Some(origin))=surface.store.imessage_owner_context() else {return};
    if actor.get()!=origin.owner_id {return;}
    message.guild_id=guild;
    let parent=match message.channel_id.to_channel(&ctx.http).await {
        Ok(serenity::all::Channel::Guild(c))=>c.parent_id.map(|p|p.get()),
        Ok(serenity::all::Channel::Private(c)) if c.recipient.id==actor=>None,
        _=>return,
    };
    if let Err(error)=surface.mirror_discord(&message,parent,guild.is_none().then_some(actor.get())) {
        warn!("owner iMessage private reply mirror failed: {error}");
    }
}
async fn owner_component_response(ctx:&Context,comp:&serenity::all::ComponentInteraction,response:CreateInteractionResponse)->Result<(),serenity::Error> {
    let visible=matches!(&response,CreateInteractionResponse::Message(_));
    comp.create_response(&ctx.http,response).await?;
    if visible {if let Ok(message)=comp.get_response(&ctx.http).await {mirror_interaction_output(ctx,message,comp.user.id,comp.guild_id).await;}}
    Ok(())
}
async fn owner_modal_response(ctx:&Context,modal:&serenity::all::ModalInteraction,response:CreateInteractionResponse)->Result<(),serenity::Error> {
    let visible=matches!(&response,CreateInteractionResponse::Message(_));
    modal.create_response(&ctx.http,response).await?;
    if visible {if let Ok(message)=modal.get_response(&ctx.http).await {mirror_interaction_output(ctx,message,modal.user.id,modal.guild_id).await;}}
    Ok(())
}
async fn owner_component_followup(ctx:&Context,comp:&serenity::all::ComponentInteraction,builder:CreateInteractionResponseFollowup)->Result<Message,serenity::Error> {
    let message=comp.create_followup(&ctx.http,builder).await?;
    mirror_interaction_output(ctx,message.clone(),comp.user.id,comp.guild_id).await;
    Ok(message)
}
async fn owner_modal_followup(ctx:&Context,modal:&serenity::all::ModalInteraction,builder:CreateInteractionResponseFollowup)->Result<Message,serenity::Error> {
    let message=modal.create_followup(&ctx.http,builder).await?;
    mirror_interaction_output(ctx,message.clone(),modal.user.id,modal.guild_id).await;
    Ok(message)
}

/// Immediate, within-budget ack for a component interaction (Approve / Skip)
/// before we start slow work. Follow up with `followup` once the work is done.
async fn defer_ephemeral(
    ctx: &Context,
    comp: &serenity::all::ComponentInteraction,
) -> Result<(), serenity::Error> {
    owner_component_response(&ctx, &comp,
        CreateInteractionResponse::Defer(
            CreateInteractionResponseMessage::new().ephemeral(true),
        ),
    )
    .await
}

/// Post the result of the deferred component interaction.
async fn followup(
    ctx: &Context,
    comp: &serenity::all::ComponentInteraction,
    message: &str,
) {
    if let Err(e) = owner_component_followup(&ctx, &comp,
            CreateInteractionResponseFollowup::new()
                .content(message)
                .ephemeral(true),
        )
        .await
    {
        warn!("failed to send followup: {e}");
    }
}

/// #1203 — the recovery-aware followup. Renders the outcome exactly as
/// [`describe`] does, and when the outcome is a recomposable `superseded`
/// terminal (`offers_recompose`), attaches the one-click Recompose button
/// keyed to `action_id`. Every ephemeral ack for a button/schedule click goes
/// through here so the button surfaces regardless of which stale button the
/// owner happened to press. Non-recomposable outcomes render identically to a
/// plain [`followup`] (no components).
async fn followup_with_recovery(
    ctx: &Context,
    comp: &serenity::all::ComponentInteraction,
    outcome: &ApprovalActionOutcome,
    action_id: &str,
) {
    log_resolved(comp, outcome, action_id);
    if let Err(e) = owner_component_followup(&ctx, &comp, approval_followup(outcome, action_id))
        .await
    {
        warn!("failed to send followup: {e}");
    }
}

/// Longest manual-send message shown inline with the card title prefix.
const MANUAL_SEND_INLINE_MAX: usize = 1700;

fn approval_followup(
    outcome: &ApprovalActionOutcome,
    action_id: &str,
) -> CreateInteractionResponseFollowup {
    // #1765 — the paste-ready text must outlive the click (owner copies it
    // later, often from a phone), so it is a normal message, not ephemeral.
    let persistent = matches!(outcome, ApprovalActionOutcome::ManualSendReady { .. });
    let mut fu = CreateInteractionResponseFollowup::new()
        .content(describe(outcome))
        .ephemeral(!persistent)
        .allowed_mentions(serenity::all::CreateAllowedMentions::new());
    if let ApprovalActionOutcome::AlreadyResolved { status, detail } = outcome {
        if offers_recompose(status, detail.as_deref()) {
            fu = fu.components(vec![recompose_button_row(action_id)]);
        }
    }
    fu
}

/// Discord makes the first followup to an ephemeral defer ephemeral too,
/// whatever it asks for. Paste-ready text must survive the click (#1765), so
/// a short ephemeral ack takes that first slot and the text follows it.
fn manual_send_ack() -> CreateInteractionResponseFollowup {
    CreateInteractionResponseFollowup::new()
        .content("Approved. The reply to paste is posted below and stays in this channel.")
        .ephemeral(true)
        .allowed_mentions(serenity::all::CreateAllowedMentions::new())
}

/// Shared with the local Serenity interaction repro. Authorization and metadata
/// capture occur before the approver, independently of receipt delivery.
async fn dispatch_component_approval(
    comp: &serenity::all::ComponentInteraction,
    allowed: Option<UserId>,
    handler: Option<Arc<dyn crate::ApprovalActionHandler>>,
) -> ApprovalActionOutcome {
    if !is_authorized(allowed,comp.user.id) {
        return ApprovalActionOutcome::Failed {message:"Not authorized to approve this action".into()};
    }
    let Some(cid)=CustomId::parse(&comp.data.custom_id).filter(|c|c.verb==Verb::Approve) else {
        return ApprovalActionOutcome::Failed {message:"Invalid approval control".into()};
    };
    let handler=crate::interaction::contextual(handler,crate::interaction::DecisionContext {
        surface:"discord".into(),actor:comp.user.id.to_string(),conversation:comp.channel_id.to_string(),
        interaction_id:comp.id.to_string(),revision:cid.revision,
    });
    match handler {
        Some(handler)=>handler.approve(&cid.action_id).await,
        None=>ApprovalActionOutcome::Failed {message:"no action handler configured".into()},
    }
}

/// The real Approve button's HTTP tail, also exercised with Serenity against
/// a local Discord API. A failed acknowledgment must not silently consume a card.
async fn deliver_approval_outcome(
    http: &Http,
    comp: &serenity::all::ComponentInteraction,
    outcome: &ApprovalActionOutcome,
    action_id: &str,
) -> Result<Message, serenity::Error> {
    log_resolved(comp, outcome, action_id);
    let mut followup = approval_followup(outcome, action_id);
    // #1507 — name the card the click acted on, so a reply can't be mistaken
    // for another card's (the owner approved a DM thinking it was a signature).
    // #1765 — paste-ready text must never be cut: what the owner pastes is
    // matched against the stored text. Too long for one message → attach it.
    let manual_text = match outcome {
        ApprovalActionOutcome::ManualSendReady { text, .. } => Some(text.as_str()),
        _ => None,
    };
    if let Some(text) = manual_text.filter(|_| describe(outcome).chars().count() > MANUAL_SEND_INLINE_MAX) {
        followup = followup
            .content("Approved — not sent automatically. The reply is too long to show inline; paste the attached text into WhatsApp. The card closes as sent once the archive shows your message.")
            .add_file(serenity::all::CreateAttachment::bytes(text.as_bytes().to_vec(), "whatsapp-reply.txt"));
    } else if let Some(title) = card_title(&comp.message) {
        // Embed titles are capped at 256 by Discord; keep well inside the
        // 2000-char message limit so naming the card can't fail the reply.
        let title: String = title.chars().take(200).collect();
        let body: String = describe(outcome).chars().take(1700).collect();
        followup = followup.content(format!("**{title}** — {body}"));
    }
    if let ApprovalActionOutcome::DocumentSigned { output: Some((path, hash)), .. } = outcome {
        let bytes = augmentagent_docs::signing::verified_output(path, hash)
            .map_err(|_| serenity::Error::Other("Signed PDF is missing or changed; approval card retained"))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("signed-document.pdf")
            .to_string();
        followup = followup.add_file(serenity::all::CreateAttachment::bytes(bytes, name));
    }
    if manual_text.is_some() {
        comp.create_followup(http, manual_send_ack()).await?;
    }
    let posted=comp.create_followup(http, followup).await?;
    if should_delete_source(outcome) {
        comp.channel_id.delete_message(http, comp.message.id).await?;
    }
    Ok(posted)
}

/// The card's embed title (its subject line), if it has one.
fn card_title(message: &Message) -> Option<&str> {
    message
        .embeds
        .first()
        .and_then(|e| e.title.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// The outcome variant's name, for logs — never its payload (drafts, PII).
fn outcome_kind(outcome: &ApprovalActionOutcome) -> String {
    format!("{outcome:?}")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default()
        .to_string()
}

/// #1507 — one line per resolved card control, pairing with "clicked".
fn log_resolved(
    comp: &serenity::all::ComponentInteraction,
    outcome: &ApprovalActionOutcome,
    action_id: &str,
) {
    let verb = CustomId::parse(&comp.data.custom_id).map(|c| c.verb.as_str());
    info!(
        %action_id,
        verb = verb.unwrap_or("-"),
        outcome = %outcome_kind(outcome),
        "discord card control resolved"
    );
}

/// #3108 — the text of the ephemeral "Show conversation" answer for
/// `action_id`. Every failure is a short sentence for the owner, never an
/// error surfaced in the channel.
async fn show_conversation_text(
    reader: Option<&dyn crate::conversation_card::ConversationReader>,
    action_id: &str,
) -> String {
    let Some(reader) = reader else {
        return "Conversation view is not available on this daemon.".into();
    };
    match reader.recent(action_id, crate::conversation_card::SHOW_LIMIT).await {
        Ok(Some(snapshot)) => {
            let link = crate::conversation_card::dashboard_public_base()
                .map(|base| crate::conversation_card::conversation_url(&base, action_id));
            crate::conversation_card::format_conversation(&snapshot, link.as_deref())
        }
        Ok(None) => "This approval no longer exists.".into(),
        Err(e) => {
            warn!(%action_id, "conversation view failed: {e}");
            "Could not load the conversation. Try again, or open it in the dashboard.".into()
        }
    }
}

/// #3108 — the followup carrying the conversation: ephemeral, and with every
/// mention disabled so a quoted `@everyone` stays text.
fn show_conversation_followup(text: &str) -> CreateInteractionResponseFollowup {
    CreateInteractionResponseFollowup::new()
        .content(text)
        .ephemeral(true)
        .allowed_mentions(serenity::all::CreateAllowedMentions::new())
}

/// Non-deferred immediate ephemeral ack — used only for the authorization
/// rejection path, where we have no slow work to do.
async fn ack_ephemeral(
    ctx: &Context,
    comp: &serenity::all::ComponentInteraction,
    message: &str,
) {
    if let Err(e) = owner_component_response(&ctx, &comp,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(message)
                    .ephemeral(true),
            ),
        )
        .await
    {
        warn!("failed to ack interaction: {e}");
    }
}

/// #1190 — build the durable no-card notice for a redraft outcome, if one is
/// warranted. Returns `Some` for exactly the outcomes [`redraft_produced_no_card`]
/// flags (`Failed`/`NotFound`), and — critically — does so REGARDLESS of whether
/// a pre-revise snapshot exists. `NotFound` (the action row was resolved/removed
/// before revise ran) routinely has no snapshot, yet that is precisely the case
/// the issue reports as silently producing nothing; gating the notice on the
/// snapshot is what left the owner with no signal. The snapshot email, when
/// present, only enriches the notice with the affected subject. `None` for every
/// outcome that reposts a fresh card or deletes the stale one. Pure so both
/// redraft callers share one decision that is exhaustively unit-testable.
fn redraft_no_card_notice(
    outcome: &ApprovalActionOutcome,
    snapshot_email: Option<&augmentagent_store::Email>,
) -> Option<CreateMessage> {
    redraft_produced_no_card(outcome)
        .then(|| revise_failure_notice(snapshot_email, &describe(outcome)))
}

/// Ephemeral followup on a deferred MODAL interaction (#501). Mirror of
/// [`followup`] for the component shape.
async fn modal_followup(
    ctx: &Context,
    modal: &serenity::all::ModalInteraction,
    message: &str,
    action_id: &str,
) {
    if let Err(e) = owner_modal_followup(&ctx, &modal,
            CreateInteractionResponseFollowup::new()
                .content(message)
                .ephemeral(true),
        )
        .await
    {
        warn!(action_id = %action_id, "schedule modal: followup failed: {e}");
    }
}

/// Should the ACTIONABLE CARD be deleted after a schedule attempt (#501)?
/// Scheduled: the notice replaces it. AlreadyResolved: stale by definition.
/// Failed (guard rejection, CAS error): keep the card so the owner can pick
/// a different time.
fn should_delete_card_after_schedule(outcome: &ApprovalActionOutcome) -> bool {
    matches!(
        outcome,
        ApprovalActionOutcome::Scheduled { .. }
            | ApprovalActionOutcome::AlreadyResolved { .. }
    )
}

/// Should the SCHEDULED NOTICE be deleted after this outcome (#501)?
/// Approved (Send Now fired) / CancelledSchedule / Unscheduled: the schedule
/// is gone either way. AlreadyResolved: only when the fresh status says the
/// schedule is genuinely dead — a Send Now double-click loser sees
/// `AlreadyResolved{"sending"}` while the winner is mid-send, and deleting
/// the notice then would remove the only surface showing a send is in
/// flight (#501 review); `"scheduled"` likewise means still live. Failed /
/// NotFound: keep it so the owner can retry or investigate — same
/// philosophy as [`should_delete_source`].
fn should_delete_notice(outcome: &ApprovalActionOutcome) -> bool {
    match outcome {
        ApprovalActionOutcome::Approved
        | ApprovalActionOutcome::CancelledSchedule
        | ApprovalActionOutcome::Unscheduled => true,
        ApprovalActionOutcome::AlreadyResolved { status, .. } => {
            status != "scheduled" && status != "sending"
        }
        _ => false,
    }
}

/// Best-effort delete of the scheduled-notice message an interaction rode in
/// on (#501). Logged at debug, not warn: the handler usually already deleted
/// it via the stored pointers, so "Unknown Message" here is the expected
/// case, not a problem.
async fn delete_notice_message(
    ctx: &Context,
    channel_id: ChannelId,
    message_id: MessageId,
    action_id: &str,
) {
    if let Err(e) = channel_id.delete_message(&ctx.http, message_id).await {
        debug!(
            action_id = %action_id,
            "scheduled notice already gone or delete failed: {e}"
        );
    }
}

/// #473 — append the stored compose envelope to a reposted card body as the
/// same display markers the original card carried (`[to: …]`/`[cc: …]`/
/// `[bcc: …]`), plus `[subject: …]` when a Revise overrode the header
/// (#652) and `[attachment: …]` when a file rides along (#1188). `[to:]` is
/// shown only when it differs from `card_from` (the card's From line),
/// matching compose-time behavior. No store or no recorded envelope
/// (auto-triage replies, non-gmail platforms) and no `attachment` → the body
/// passes through unchanged. Public since #501: the Back-to-queue repost in
/// the CLI reuses it so the reposted card matches the Revise repost exactly.
/// The `--send-at` proposal of a card that is still `pending` (an armed
/// schedule has its own notice; a resolved row has no card).
fn pending_send_at_proposal(store: &augmentagent_store::Store, action_id: &str) -> Option<i64> {
    let at_ms = store.action_scheduled_at(action_id).ok().flatten()?;
    let row = store.get_action_with_email(action_id).ok().flatten()?;
    (row.action.status == "pending").then_some(at_ms)
}

pub fn append_envelope_markers(
    body: String,
    store: Option<&augmentagent_store::Store>,
    action_id: &str,
    card_from: &str,
    attachment: Option<&str>,
) -> String {
    let env = store.and_then(|s| s.get_action_envelope(action_id).ok().flatten());
    let mut markers = String::new();
    if let Some(env) = env.as_ref() {
        if let Some(to) = env.to.as_deref() {
            if !to.eq_ignore_ascii_case(card_from) {
                markers.push_str(&format!("\n[to: {to}]"));
            }
        }
        if let Some(cc) = env.cc.as_deref() {
            markers.push_str(&format!("\n[cc: {cc}]"));
        }
        if let Some(bcc) = env.bcc.as_deref() {
            markers.push_str(&format!("\n[bcc: {bcc}]"));
        }
        // #652 — a Revise that changed the subject is otherwise invisible: the
        // card title still renders the inbound subject.
        if let Some(subject) = env.subject.as_deref() {
            markers.push_str(&format!("\n[subject: {subject}]"));
        }
    }
    // #1640 — a still-pending card carrying a `--send-at` proposal: Approve
    // arms a schedule, so every redraw (queued post, reminder, Revise) must
    // show when it will send, not only the first post.
    if let Some(at_ms) = store.and_then(|s| pending_send_at_proposal(s, action_id)) {
        markers.push_str(&format!(
            "\n[sends: {}]",
            crate::timeparse::format_local_send_time(at_ms)
        ));
    }
    // #1188 — a file attached to the (replacement) draft is shown as its own
    // display marker so the redrawn card names exactly what Approve will send.
    // Rendered after the envelope markers, matching `ENVELOPE_MARKER_NAMES`.
    if let Some(name) = attachment {
        markers.push_str(&format!("\n[attachment: {name}]"));
    }
    if markers.is_empty() {
        return body;
    }
    // #629 — insert the markers into the HUMAN part of the draft, keeping any
    // #35 needs-input marker last: `split_needs_input` (which every card
    // render runs) discards text after the marker close, so markers appended
    // blindly after it would silently vanish from the card.
    let (human, asks) = crate::split_needs_input(&body);
    let with_markers = format!("{human}\n{markers}");
    if asks.is_empty() {
        with_markers
    } else {
        let pairs: Vec<(String, String)> = asks
            .into_iter()
            .map(|a| (a.kind, a.text))
            .collect();
        crate::append_needs_input_marker(&with_markers, &pairs)
    }
}

/// Should the source approval card be deleted after this outcome?
///
/// Approved / Skipped / Revised: yes — the card is now stale or superseded.
/// AlreadyResolved: yes — this is, by definition, a stale card.
/// NotFound / Failed: no — leave the card so the user can investigate / retry.
fn should_delete_source(outcome: &ApprovalActionOutcome) -> bool {
    matches!(
        outcome,
        ApprovalActionOutcome::Approved
            | ApprovalActionOutcome::CalendarCreated { .. }
            | ApprovalActionOutcome::CalendarResponded { .. }
            | ApprovalActionOutcome::CalendarRescheduled { .. }
            | ApprovalActionOutcome::DocumentSigned { .. }
            | ApprovalActionOutcome::ManualSendReady { .. }
            | ApprovalActionOutcome::Skipped
            | ApprovalActionOutcome::Revised { .. }
            | ApprovalActionOutcome::AlreadyResolved { .. }
            // #502 — Approve on a --send-at proposal armed the schedule; the
            // actionable card is replaced by the scheduled notice.
            | ApprovalActionOutcome::Scheduled { .. }
    )
}

/// Best-effort deletion of an approval card. Failures are cosmetic (the
/// product-side action already succeeded), so we just warn.
async fn delete_source_message(
    ctx: &Context,
    channel_id: ChannelId,
    message_id: MessageId,
    action_id: &str,
) {
    if let Err(e) = channel_id.delete_message(&ctx.http, message_id).await {
        warn!(
            action_id = %action_id,
            "failed to delete resolved approval card: {e}"
        );
    }
}

/// On startup, scan the most recent ~100 messages in the approval channel and
/// delete our stale messages. Verb-aware since #501, because two message
/// kinds now live in the channel:
///
/// - **Actionable cards** (Approve verb family): stale once the action is
///   resolved (status ≠ pending) — unchanged behavior.
/// - **Scheduled notices** (SendNow/CancelSchedule/BackToQueue): stale once
///   the action is NOT scheduled/sending. Without this split the old sweep
///   would delete every live notice at restart, while a blanket
///   scheduled-exemption would instead immortalize leftover actionable cards.
async fn sweep_resolved_cards(
    ctx: &Context,
    channel_id: ChannelId,
    bot_user_id: UserId,
    handler: std::sync::Arc<dyn crate::ApprovalActionHandler>,
) {
    let messages = match channel_id
        .messages(&ctx.http, GetMessages::new().limit(100))
        .await
    {
        Ok(m) => m,
        Err(e) => {
            warn!("startup sweep: failed to fetch approval channel history: {e}");
            return;
        }
    };

    let mut deleted = 0usize;
    let mut scanned = 0usize;
    for msg in messages {
        if msg.author.id != bot_user_id {
            continue;
        }
        let Some((action_id, kind)) = action_id_from_message(&msg) else {
            continue;
        };
        scanned += 1;
        let stale = sweep_should_delete(
            kind,
            handler.is_resolved(&action_id).await,
            handler.is_schedule_live(&action_id).await,
        );
        if !stale {
            continue;
        }
        if let Err(e) = channel_id.delete_message(&ctx.http, msg.id).await {
            warn!(
                action_id = %action_id,
                "startup sweep: failed to delete stale card: {e}"
            );
        } else {
            deleted += 1;
        }
    }
    info!(
        scanned = scanned,
        deleted = deleted,
        "startup sweep: cleaned up resolved approval cards"
    );
}

/// Which of our two message kinds a bot message is (#501). Determines the
/// staleness rule the startup sweep applies to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SweptKind {
    /// Actionable approval card — carries the Approve verb family.
    Card,
    /// Scheduled notice — carries SendNow/CancelSchedule/BackToQueue.
    Notice,
}

/// The sweep's delete decision, pure so the kind × status matrix is unit
/// testable: cards die when resolved; notices die when the schedule is no
/// longer live (not `scheduled`/`sending`).
fn sweep_should_delete(kind: SweptKind, is_resolved: bool, schedule_live: bool) -> bool {
    match kind {
        SweptKind::Card => is_resolved,
        SweptKind::Notice => !schedule_live,
    }
}

/// Walk a message's components looking for the first parseable `aa:`
/// button `custom_id` that identifies a message kind. Returns the
/// `(action_id, kind)` pair if found; `None` for any message that isn't one
/// of ours.
fn action_id_from_message(msg: &Message) -> Option<(String, SweptKind)> {
    for row in &msg.components {
        for component in &row.components {
            if let ActionRowComponent::Button(button) = component {
                if let ButtonKind::NonLink { custom_id, .. } = &button.data {
                    if let Some(classified) = classify_custom_id(custom_id) {
                        return Some(classified);
                    }
                }
            }
        }
    }
    None
}

/// Classify one `aa:` custom_id into the message kind it implies (#501).
/// `None` for unparseable ids and for verbs that never ride on a message
/// button (select/modal verbs), so a stray one can't misclassify a message.
fn classify_custom_id(raw: &str) -> Option<(String, SweptKind)> {
    let parsed = crate::custom_id::CustomId::parse(raw)?;
    let kind = match parsed.verb {
        Verb::Approve | Verb::Revise | Verb::Skip | Verb::FillAsk => SweptKind::Card,
        Verb::SendNow | Verb::CancelSchedule | Verb::BackToQueue => SweptKind::Notice,
        Verb::ReviseModal
        | Verb::FillAskModal
        | Verb::QuickRefine
        | Verb::SchedulePick
        | Verb::ScheduleModal
        // #1203 — Recompose rides only on the transient recovery ephemeral,
        // never on a persisted card/notice, so the scrollback sweep must not
        // classify (and thus try to reconcile) a message on its behalf.
        | Verb::Recompose
        // #1135 — loop nag buttons target `user_loops`, not `actions`, and
        // are resolved by their own component arm; never sweep them as a
        // card/notice.
        | Verb::LoopAck
        | Verb::LoopDismiss
        // #1224 — an auto-accept notice records a completed RSVP; it is
        // informational and must survive restarts with its Decline button.
        | Verb::CalendarDecline
        // #3108 — a read-only view control; the card's Approve button
        // already classifies it.
        | Verb::ShowConversation => return None,
    };
    Some((parsed.action_id, kind))
}

/// #1188 — edit an existing approval card in place. When `gmail update-draft`
/// repoints a pending card at a replacement draft, the visible message must be
/// redrawn so its subject/body/`[attachment:]` preview matches what Approve
/// will send — hence an in-place `EditMessage` rather than a delete-and-repost
/// (which would lose the card's scroll position and mint a fresh message).
///
/// Scans the most recent ~100 messages in `channel_id` for the actionable card
/// carrying `action_id` (matched by its button `custom_id`s, the same way the
/// startup sweep locates cards) and applies `edit`. Returns `Ok(true)` when a
/// card was found and edited, `Ok(false)` when none matched (already resolved,
/// scrolled past the last 100, or never posted). Best-effort by convention at
/// the call site: the draft is repointed server-side regardless of the redraw.
/// Attach the manual-text warning to the existing compose card, without
/// changing its draft, controls, or approval state. The reply survives edits.
pub async fn note_compose_card(http: &Http, channel: ChannelId, action_id: &str) -> anyhow::Result<bool> {
    for msg in channel.messages(http, GetMessages::new().limit(100)).await? {
        if action_id_from_message(&msg).is_some_and(|(id, kind)| id == action_id && kind == SweptKind::Card) {
            channel.send_message(http, serenity::all::CreateMessage::new()
                .content("You texted this person since composing; Approve still sends the composed text.")
                .reference_message((channel, msg.id))
                .allowed_mentions(serenity::all::CreateAllowedMentions::new().all_users(false).all_roles(false).everyone(false).replied_user(false))).await?;
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn edit_card_for_action(
    http: &Http,
    channel_id: ChannelId,
    action_id: &str,
    edit: EditMessage,
) -> anyhow::Result<bool> {
    let messages = channel_id
        .messages(http, GetMessages::new().limit(100))
        .await?;
    for msg in messages {
        let Some((found, kind)) = action_id_from_message(&msg) else {
            continue;
        };
        if kind != SweptKind::Card || found != action_id {
            continue;
        }
        channel_id.edit_message(http, msg.id, edit).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Soft cap on how much of a text file we feed into the prompt. Files larger
/// than this are downloaded up to `MAX_DOWNLOAD_BYTES` and truncated to the
/// first `MAX_TEXT_BYTES` bytes — the prompt annotation marks the file as
/// `TRUNCATED — first X of Y` so the reasoner knows it has the head only.
/// The policy itself lives in `augmentagent_docs::inbound` (#1293) so every
/// surface shares it; Discord keeps `u32` because serenity's sizes are `u32`.
#[cfg(test)]
const MAX_TEXT_BYTES: u32 = inbound::MAX_TEXT_BYTES as u32; // 1 MB

/// Hard cap on text-file attachment size. Files larger than this are dropped
/// at filter time so we never spend bandwidth downloading them. Sized to leave
/// headroom above `MAX_TEXT_BYTES` — files in `MAX_TEXT_BYTES..MAX_DOWNLOAD_BYTES`
/// are accepted and truncated at write time.
const MAX_DOWNLOAD_BYTES: u32 = inbound::MAX_DOWNLOAD_BYTES as u32; // 8 MB

/// Extensions we accept as text even when Discord omits `content_type`.
/// Discord populates `content_type` from the upload, which is unreliable for
/// code/config files, so we fall back to extension here.
const TEXT_EXT_ALLOWLIST: &[&str] = inbound::TEXT_EXT_ALLOWLIST;

/// Extensions we refuse to ingest as text even if the MIME type matches.
/// These are formats that commonly contain credentials.
const TEXT_EXT_DENYLIST: &[&str] = inbound::TEXT_EXT_DENYLIST;

/// Identify the doc kind from an attachment's content_type and/or filename
/// extension. Delegates to the shared pipeline crate (#939) so Discord drops,
/// `gmail get-attachment`, and `doc extract` agree on what counts as a doc.
/// Returns `None` for everything else — non-docs flow through the regular
/// text-file / image / rejected branches.
fn doc_kind_for(att: &Attachment) -> Option<DocKind> {
    augmentagent_docs::doc_kind_for(&att.filename, att.content_type.as_deref())
}

/// Mirror of the image filter for text files. Accepts attachments whose
/// `content_type` starts with `text/`, or whose extension is in
/// `TEXT_EXT_ALLOWLIST`. Drops anything in `TEXT_EXT_DENYLIST` or larger than
/// `MAX_DOWNLOAD_BYTES`, regardless of MIME. Files between `MAX_TEXT_BYTES`
/// and `MAX_DOWNLOAD_BYTES` are accepted here and truncated at download time.
fn filter_text_attachments(attachments: &[Attachment]) -> Vec<Attachment> {
    attachments
        .iter()
        .filter(|a| {
            if a.size > MAX_DOWNLOAD_BYTES {
                return false;
            }
            let ext = std::path::Path::new(&a.filename)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_lowercase());
            if let Some(e) = ext.as_deref() {
                if TEXT_EXT_DENYLIST.contains(&e) {
                    return false;
                }
            }
            if a.content_type
                .as_deref()
                .is_some_and(|ct| ct.starts_with("text/"))
            {
                return true;
            }
            if let Some(e) = ext.as_deref() {
                if TEXT_EXT_ALLOWLIST.contains(&e) {
                    return true;
                }
            }
            false
        })
        .cloned()
        .collect()
}

/// Why an attachment was dropped. Rendered into a footer on the bot's reply
/// so the user knows we saw it but couldn't ingest it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RejectReason {
    /// Above `MAX_DOWNLOAD_BYTES`. Carries the actual size in bytes for the
    /// footer (e.g. "9.0 MB > 8.0 MB"). Files between `MAX_TEXT_BYTES` and
    /// `MAX_DOWNLOAD_BYTES` are truncated rather than rejected.
    Oversize { size: u32 },
    /// Extension is in `TEXT_EXT_DENYLIST` — formats that commonly hold
    /// credentials (.env, .pem, etc.). Refused even with matching MIME.
    SecurityDenylist,
    /// Not an image, not text by MIME, not in the text extension allowlist.
    UnsupportedType {
        content_type: Option<String>,
        ext: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct RejectedAttachment {
    filename: String,
    reason: RejectReason,
}

#[derive(Debug, Default)]
struct AttachmentPartition {
    images: Vec<Attachment>,
    text_files: Vec<Attachment>,
    /// PDFs / DOCXs / DOCs routed through `extract_doc_attachments` instead
    /// of the regular text-file download path. Their extracted text is fed
    /// to the prompt as if it were a regular text attachment.
    docs: Vec<Attachment>,
    rejected: Vec<RejectedAttachment>,
}

/// Classify each attachment into images / text-files / docs / rejected in one
/// pass. Replaces the per-category filter calls so a `.zip` (which no filter
/// accepts) shows up exactly once in `rejected` rather than being silently
/// dropped by each filter.
///
/// Images are unconditionally accepted (no size/extension gate; matches the
/// pre-existing image-attachment behavior). The rules are the shared
/// `augmentagent_docs::inbound::classify` (#1293), which Slack uses too.
fn partition_attachments(attachments: &[Attachment]) -> AttachmentPartition {
    let mut out = AttachmentPartition::default();
    for a in attachments {
        let reason = match inbound::classify(&a.filename, a.content_type.as_deref(), u64::from(a.size)) {
            Ok(InboundKind::Image) => {
                out.images.push(a.clone());
                continue;
            }
            Ok(InboundKind::Doc(_)) => {
                out.docs.push(a.clone());
                continue;
            }
            Ok(InboundKind::Text) => {
                out.text_files.push(a.clone());
                continue;
            }
            Err(inbound::RejectReason::SecurityDenylist) => RejectReason::SecurityDenylist,
            Err(inbound::RejectReason::Oversize { .. }) => RejectReason::Oversize { size: a.size },
            Err(inbound::RejectReason::UnsupportedType { content_type, ext }) => {
                RejectReason::UnsupportedType { content_type, ext }
            }
            // Only produced by surfaces that download inside the pipeline.
            Err(inbound::RejectReason::Unavailable(_)) => continue,
        };
        out.rejected.push(RejectedAttachment {
            filename: a.filename.clone(),
            reason,
        });
    }
    out
}

/// Render the rejection footer. Returns `None` if there's nothing to surface,
/// so callers can use `if let Some(footer) = format_rejection_footer(...)`.
fn format_rejection_footer(rejected: &[RejectedAttachment]) -> Option<String> {
    let shared: Vec<inbound::Rejected> = rejected
        .iter()
        .map(|r| inbound::Rejected {
            filename: r.filename.clone(),
            reason: match &r.reason {
                RejectReason::Oversize { size } => inbound::RejectReason::Oversize {
                    size: u64::from(*size),
                    limit: u64::from(MAX_DOWNLOAD_BYTES),
                },
                RejectReason::SecurityDenylist => inbound::RejectReason::SecurityDenylist,
                RejectReason::UnsupportedType { content_type, ext } => {
                    inbound::RejectReason::UnsupportedType {
                        content_type: content_type.clone(),
                        ext: ext.clone(),
                    }
                }
            },
        })
        .collect();
    inbound::format_rejection_footer(&shared)
}

/// Label used to annotate prior turns in conversation history when the user
/// previously sent attachments. Chosen from the present attachment kinds so the
/// model has a coarse hint about what was in the earlier turn.
fn attachment_kind_label(attachments: &[Attachment]) -> &'static str {
    let has_img = attachments.iter().any(|a| {
        a.content_type
            .as_deref()
            .is_some_and(|ct| ct.starts_with("image/"))
    });
    let has_txt = !filter_text_attachments(attachments).is_empty();
    match (has_img, has_txt) {
        (true, true) => "[image + text attachment]",
        (true, false) => "[image attachment]",
        (false, true) => "[text attachment]",
        _ => "[attachment]",
    }
}

/// Pick a sensible file extension for the tempfile. Prefer the URL filename's
/// extension, otherwise derive from the MIME subtype, otherwise fall back to
/// `bin`.
fn extension_for(att: &Attachment) -> String {
    inbound::extension_for(&att.filename, att.content_type.as_deref())
}

/// #1629 — remember the owner's filename beside its opaque download, so a
/// re-attach (`gmail compose --attach`) sends it under that name. Best-effort:
/// the turn still works without it.
async fn record_original_name(path: &Path, original: &str) {
    if let Err(e) = augmentagent_docs::inbound::record_original_name(path, original).await {
        warn!("record original name for {} failed: {e}", path.display());
    }
}

/// Download each attachment to `/tmp/aa-img-<msg_id>-<idx>.<ext>`. Returns the
/// paths that succeeded; failures are logged and skipped.
async fn download_images(attachments: &[Attachment], msg_id: u64) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(attachments.len());
    for (idx, att) in attachments.iter().enumerate() {
        let ext = extension_for(att);
        let path = PathBuf::from(format!("/tmp/aa-img-{msg_id}-{idx}.{ext}"));
        match reqwest::get(&att.url).await {
            Ok(resp) => match resp.bytes().await {
                Ok(bytes) => match augmentagent_docs::inbound::write_private_attachment(&path, &bytes).await {
                    Ok(()) => {
                        record_original_name(&path, &att.filename).await;
                        out.push(path)
                    }
                    Err(e) => warn!("write image tempfile {} failed: {e}", path.display()),
                },
                Err(e) => warn!("read image bytes from {} failed: {e}", att.url),
            },
            Err(e) => warn!("download image {} failed: {e}", att.url),
        }
    }
    out
}

/// A text-file attachment that was downloaded to disk for the reasoner:
/// the shared representation (#1293). `truncated` is true when the file was
/// larger than `MAX_TEXT_BYTES`; `original_size` is what Discord reported;
/// `note` carries the #939 OCR outcome for converted docs.
type DownloadedTextFile = inbound::TextAttachment;

/// Pure slicing helper for the truncation logic (shared, #1293).
fn truncate_text_bytes(bytes: &[u8]) -> (&[u8], bool) {
    inbound::truncate_text_bytes(bytes)
}

/// Mirror of `download_images` for text-file attachments. Writes to
/// `/tmp/aa-txt-<msg_id>-<idx>.<ext>`. Partial success is fine — failures are
/// logged and skipped, same as the image path.
///
/// Files larger than `MAX_TEXT_BYTES` are *truncated* (we still write the
/// first MB) so the reasoner can read the head of a large log/config rather
/// than the user getting nothing back. The hard cap is `MAX_DOWNLOAD_BYTES`,
/// enforced at filter time.
async fn download_text_files(
    attachments: &[Attachment],
    msg_id: u64,
) -> Vec<DownloadedTextFile> {
    let mut out = Vec::with_capacity(attachments.len());
    for (idx, att) in attachments.iter().enumerate() {
        let ext = extension_for(att);
        let path = PathBuf::from(format!("/tmp/aa-txt-{msg_id}-{idx}.{ext}"));
        match reqwest::get(&att.url).await {
            Ok(resp) => match resp.bytes().await {
                Ok(bytes) => {
                    let (to_write, truncated) = truncate_text_bytes(&bytes);
                    match augmentagent_docs::inbound::write_private_attachment(&path, to_write).await {
                        Ok(()) => {
                            record_original_name(&path, &att.filename).await;
                            out.push(DownloadedTextFile {
                                path,
                                truncated,
                                original_size: u64::from(att.size),
                                note: None,
                            })
                        }
                        Err(e) => warn!("write text tempfile {} failed: {e}", path.display()),
                    }
                }
                Err(e) => warn!("read text bytes from {} failed: {e}", att.url),
            },
            Err(e) => warn!("download text file {} failed: {e}", att.url),
        }
    }
    out
}

/// Keep owner documents through the conversation history window and active turn.
/// The original path includes the Discord message ID, so revisions cannot collide.
struct DownloadedDocs {
    text: Vec<DownloadedTextFile>,
    originals: Vec<std::sync::Arc<tempfile::TempPath>>,
    notices: Vec<String>,
}

fn original_doc_path(att: &Attachment, msg_id: u64) -> Option<PathBuf> {
    let ext = match doc_kind_for(att)? {
        DocKind::Pdf => "pdf",
        DocKind::Docx => "docx",
        DocKind::Doc => "doc",
    };
    Some(PathBuf::from(format!(
        "/tmp/aa-doc-{msg_id}-{}.{ext}",
        att.id
    )))
}

fn original_doc_history_note(att: &Attachment, msg_id: u64) -> Option<String> {
    original_doc_history_note_in(att, msg_id, crate::owner_images::archive_index())
}

/// #995 — once the `/tmp` original has expired, point at the archived copy
/// when the index has one.
fn original_doc_history_note_in(att: &Attachment, msg_id: u64, index: Option<&Path>) -> Option<String> {
    let path = original_doc_path(att, msg_id)?;
    if path.is_file() {
        return Some(format!("Owner-supplied original {:?}: {} (Discord drop {msg_id}, attachment {}). Attach directly; prefer the newest drop for revisions.", att.filename, path.display(), att.id));
    }
    let archived = index.and_then(|index| crate::owner_images::find_archived(index, "discord", msg_id, &att.filename));
    Some(match archived {
        Some(uri) => format!("Owner-supplied original {:?} from Discord drop {msg_id} is archived at {uri}. Run `augmentagent uploads fetch {uri}` and use the printed path; prefer the newest drop for revisions.", att.filename),
        None => format!("Original {:?} from Discord drop {msg_id} unavailable or expired; request another upload, never silently reconstruct it.", att.filename),
    })
}

/// #995 — a saved copy of an earlier image or text file, for the history.
fn archived_history_note(att: &Attachment, msg_id: u64) -> Option<String> {
    let index = crate::owner_images::archive_index()?;
    let uri = crate::owner_images::find_archived(index, "discord", msg_id, &att.filename)?;
    Some(format!("{:?} is archived at {uri} (`augmentagent uploads fetch {uri}` to open it again).", att.filename))
}

// The task owns one reference through the history window; an active answer owns
// another. Cleanup occurs only after both finish, including runtime cancellation.
fn retain_original(
    path: tempfile::TempPath,
    ttl: std::time::Duration,
) -> std::sync::Arc<tempfile::TempPath> {
    let path = std::sync::Arc::new(path);
    let retained = path.clone();
    tokio::spawn(async move {
        tokio::time::sleep(ttl).await;
        drop(retained);
    });
    path
}

async fn extract_doc_attachments(attachments: &[Attachment], msg_id: u64, signable_root: Option<&Path>) -> DownloadedDocs {
    let mut out = DownloadedDocs {
        text: Vec::new(),
        originals: Vec::new(),
        notices: Vec::new(),
    };
    let ocr = if attachments.iter().any(|a| doc_kind_for(a).is_some()) {
        OcrClient::from_env()
    } else {
        None
    };
    for (idx, att) in attachments.iter().enumerate() {
        let Some(kind) = doc_kind_for(att) else {
            continue;
        };
        let in_path = original_doc_path(att, msg_id).expect("document kind checked");
        let out_path = PathBuf::from(format!("/tmp/aa-doc-{msg_id}-{idx}.txt"));
        let download = async {
            use std::io::Write;
            let mut resp = reqwest::get(&att.url).await?.error_for_status()?;
            let mut file = tempfile::NamedTempFile::new_in("/tmp")?;
            let mut size = 0u64;
            while let Some(chunk) = resp.chunk().await? {
                size += chunk.len() as u64;
                anyhow::ensure!(
                    size <= inbound::MAX_DOWNLOAD_BYTES,
                    "document exceeds download limit"
                );
                file.write_all(&chunk)?;
            }
            anyhow::ensure!(
                size == u64::from(att.size),
                "document download size mismatch"
            );
            file.persist_noclobber(&in_path)?;
            let file = tempfile::TempPath::try_from_path(&in_path)?;
            Ok::<_, anyhow::Error>(file)
        }
        .await;
        let original = match download {
            Ok(file) => file,
            Err(e) => {
                warn!("download document failed: {e:#}");
                out.notices.push(format!("Original document {:?} from Discord drop {msg_id} unavailable: {e}. Do not silently reconstruct it or claim it is attached; ask for another upload.", att.filename));
                continue;
            }
        };
        record_original_name(&in_path, &att.filename).await;
        // Preserve main's owner-only signing workflow alongside retained originals.
        if let Some(root) = signable_root.filter(|_| matches!(kind, DocKind::Pdf | DocKind::Docx)) {
            match tokio::fs::read(&in_path).await {
                Ok(bytes) => if let Some(note) = stage_signable_upload(root, &att.filename, &bytes) {
                    out.notices.push(note);
                },
                Err(e) => warn!("could not read original for signing stage: {e}"),
            }
        }
        out.notices.push(format!("Owner-supplied original {:?}: {} (Discord drop {msg_id}, attachment {}). Pass this original path directly to gmail --attach; never re-render the extraction. Prefer the newest drop when revising. Original is retained for the two-hour conversation history window and any active answer; request another upload if the path has expired.", att.filename, in_path.display(), att.id));
        // Keep the TempPath alive until the caller has finished using the file.
        out.originals.push(retain_original(
            original,
            std::time::Duration::from_secs(MAX_AGE_SECS as u64),
        ));
        match extract_text(kind, &in_path, ocr.as_ref()).await {
            Ok(extracted) => {
                let (to_write, truncated) = truncate_text_bytes(extracted.text.as_bytes());
                match augmentagent_docs::inbound::write_private_attachment(&out_path, to_write).await {
                    Ok(()) => out.text.push(DownloadedTextFile {
                        path: out_path,
                        truncated,
                        original_size: extracted.text.len() as u64,
                        note: extracted.ocr.note(),
                    }),
                    Err(e) => out.notices.push(format!(
                        "Text extraction could not be saved: {e}. The original remains attachable."
                    )),
                }
            }
            Err(e) => out.notices.push(format!(
                "Text extraction failed for {:?}: {e:#}. The original remains attachable.",
                att.filename
            )),
        }
    }
    out
}

/// #1507 — only the allowlisted owner's PDFs become signable; with no
/// allowlist anyone who can message the bot could plant a document for an
/// Approve & Sign card.
fn signable_root(wiki_root: Option<&Path>, allowed_user_id: Option<UserId>) -> Option<&Path> {
    wiki_root.filter(|_| allowed_user_id.is_some())
}

/// #1507 — keep the owner's original PDF byte-for-byte so it can be signed
/// as-is. Returns the prompt note naming the staged path, or `None` (logged)
/// when staging fails; the text extraction still proceeds either way.
fn stage_signable_upload(root: &Path, filename: &str, bytes: &[u8]) -> Option<String> {
    let staged = augmentagent_docs::signing::state_root().and_then(|state| {
        augmentagent_docs::signing::stage_owner_upload(root, &state, filename, bytes)
    });
    match staged {
        Ok(path) if path.extension().and_then(|e| e.to_str()) == Some("docx") => {
            info!(file = %filename, path = %path.display(), "owner Word document staged for signing");
            Some(format!(
                "original Word document saved unchanged at {}; to sign this exact file run `augmentagent doc sign-lines {}` then `augmentagent doc sign {} --out <new-signed.docx> --line <n>` (or --anchor-text \"<text of that line>\")",
                path.display(),
                path.display(),
                path.display()
            ))
        }
        Ok(path) => {
            info!(file = %filename, path = %path.display(), "owner PDF staged for signing");
            Some(format!(
                "original PDF saved unchanged at {}; to sign this exact file run `augmentagent doc sign-lines {}` then `augmentagent doc sign {} --out <new-signed.pdf> --page <n> --anchor-text \"<text under the line>\"`",
                path.display(),
                path.display(),
                path.display()
            ))
        }
        Err(e) => {
            warn!(file = %filename, "stage owner PDF for signing failed: {e:#}");
            None
        }
    }
}

/// Combine the user's text (possibly empty) with lists of locally-downloaded
/// image and text-file paths, instructing Claude to use the Read tool to
/// inspect them. Truncated text files get a marker so the reasoner knows it
/// is reading the head of the file only.
fn build_prompt(
    user_text: &str,
    images: &[PathBuf],
    text_files: &[DownloadedTextFile],
) -> String {
    inbound::build_prompt(user_text, images, text_files)
}

/// #995 — this turn's owner files for the archive, each with the name the owner gave it.
fn owner_files(
    images: &[PathBuf],
    text_files: &[DownloadedTextFile],
    docs: &DownloadedDocs,
) -> Vec<crate::owner_images::OwnerFile> {
    use crate::owner_images::{FileKind, OwnerFile};
    let named = |path: &Path, kind| OwnerFile {
        path: path.to_path_buf(),
        name: inbound::recorded_original_name(path).unwrap_or_else(|| {
            path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        }),
        kind,
    };
    images
        .iter()
        .map(|p| named(p, FileKind::Image))
        .chain(text_files.iter().map(|t| named(&t.path, FileKind::Text)))
        .chain(docs.originals.iter().map(|o| named(&***o, FileKind::Document)))
        .collect()
}

/// #2914/#995 — [`build_prompt`] plus an `ARCHIVED: s3://…` line for each archived file.
fn build_owner_prompt(
    user_text: &str,
    images: &[PathBuf],
    text_files: &[DownloadedTextFile],
    archived: &[(PathBuf, String)],
) -> String {
    crate::owner_images::annotate_archived(&build_prompt(user_text, images, text_files), archived)
}

/// Layer a pre-formatted `<conversation_history>` block in front of the
/// current-turn prompt. If `history` is empty, falls through to the bare
/// `build_prompt` so first-turn messages match prior behavior exactly.
#[cfg(test)]
fn build_prompt_with_context(
    history: &str,
    user_text: &str,
    images: &[PathBuf],
    text_files: &[DownloadedTextFile],
) -> String {
    let current = build_prompt(user_text, images, text_files);
    if history.is_empty() {
        return current;
    }
    format!("{history}\n\nuser's current message:\n{current}")
}

/// Conversation-history constants. Tuned by hand for the single-user DM case.
const HISTORY_LIMIT: u8 = 30;
const MAX_AGE_SECS: i64 = 2 * 60 * 60; // 2 hours
const HISTORY_CHAR_CAP: usize = 10_000;

struct HistoryTurn {
    role: &'static str,
    body: String,
    id: u64,
    reply_to: Option<u64>,
}

fn is_model_control_text(text: &str) -> bool {
    matches!(text.split_whitespace().next(), Some("/model" | "model"))
        || crate::owner_text::is_owner_text_command(text)
}

fn history_without_model_controls(turns: &[HistoryTurn]) -> Vec<(&'static str, String)> {
    let control_ids: std::collections::HashSet<u64> = turns.iter()
        .filter(|turn| turn.role == "user" && (is_model_control_text(&turn.body) || crate::phone::is_private_control(&turn.body)))
        .map(|turn| turn.id)
        .collect();
    turns.iter()
        .filter(|turn| !control_ids.contains(&turn.id)
            && !(turn.role == "assistant"
                && turn.reply_to.is_some_and(|id| control_ids.contains(&id))))
        .map(|turn| (turn.role, turn.body.clone()))
        .collect()
}

/// Pull recent messages from the channel/DM and format them as a role-tagged
/// transcript. Empty string when there's nothing to include (first turn, or
/// everything exceeded the age cap, or fetch failed).
async fn fetch_conversation_context(
    ctx: &Context,
    channel_id: ChannelId,
    before: MessageId,
    bot_user_id: Option<UserId>,
    allowed_user_id: Option<UserId>,
) -> String {
    match fetch_owner_history(&ctx.http, channel_id, Some(before), bot_user_id, allowed_user_id).await {
        Ok(history) => history,
        Err(_) => { warn!("fetch conversation history failed"); String::new() }
    }
}

/// #2219 — create the yolo thread for a `/yolo` command and return the text
/// to reply with in the parent channel. The thread is recorded in the
/// registry before the intro is posted, so there is never a moment when a
/// message in it could be handled as a normal turn. A thread that could not
/// be recorded is deleted; if that fails too it is labelled as an ordinary
/// thread, which is all an unrecorded thread is.
async fn open_yolo_thread(http: &Arc<Http>, msg: &Message, intro: &str) -> String {
    use serenity::all::{AutoArchiveDuration, CreateThread};
    let name = format!("yolo-{}", chrono::Local::now().format("%Y%m%d-%H%M"));
    let builder = CreateThread::new(name).auto_archive_duration(AutoArchiveDuration::OneDay);
    let thread = match msg.channel_id.create_thread_from_message(http, msg.id, builder).await {
        Ok(thread) => thread,
        Err(error) => {
            warn!("yolo thread creation failed: {error}");
            return "Could not create the yolo thread. Jarvis needs the Create Public Threads permission in this channel.".into();
        }
    };
    let registry = augmentagent_store::yolo_threads::Registry::system();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    if let Err(error) = registry.record(thread.id.get(), msg.channel_id.get(), now) {
        if thread.id.delete(http).await.is_err() {
            let _ = thread.id.send_message(http, CreateMessage::new()
                .content("This thread could not be registered and is an ordinary thread.")).await;
        }
        return error.to_string();
    }
    if let Err(error) = thread.id.send_message(http, CreateMessage::new().content(intro)).await {
        warn!("failed to post yolo thread intro: {error}");
    }
    format!("Yolo thread opened: <#{}>", thread.id.get())
}

/// Shared bounded owner-only history for text and phone session bootstrap.
/// Private setup controls and their replies use the same filter on both paths.
pub async fn fetch_owner_history(
    http: &serenity::http::Http,
    channel_id: ChannelId,
    before: Option<MessageId>,
    bot_user_id: Option<UserId>,
    allowed_user_id: Option<UserId>,
) -> anyhow::Result<String> {
    // #2218 — a yolo thread's messages are history for yolo turns only. Every
    // caller that is not one (phone bootstrap, iMessage owner, voice start)
    // gets nothing, so they cannot seed a normal turn with yolo content. An
    // unreadable registry closes guild channels and leaves DMs alone.
    if !crate::interaction::is_yolo_turn() {
        use augmentagent_store::yolo_threads::{mark, ThreadMark};
        let closed = match mark(channel_id.get()) {
            ThreadMark::Yes => true,
            ThreadMark::No => false,
            ThreadMark::Unknown => !matches!(channel_id.to_channel(http).await, Ok(serenity::all::Channel::Private(_))),
        };
        if closed {
            return Ok(String::new());
        }
    }
    let mut builder = GetMessages::new().limit(HISTORY_LIMIT);
    if let Some(before) = before { builder = builder.before(before); }
    let messages = channel_id.messages(http, builder).await
        .map_err(|_| anyhow::anyhow!("Discord history unavailable"))?;

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let cutoff = now_secs - MAX_AGE_SECS;

    // Discord returns newest-first. Process newest → oldest but emit in
    // chronological order at the end.
    let mut turns: Vec<HistoryTurn> = Vec::with_capacity(messages.len());
    for m in messages.into_iter() {
        if m.timestamp.unix_timestamp() < cutoff {
            continue;
        }
        let role = if bot_user_id == Some(m.author.id) {
            "assistant"
        } else if is_authorized(allowed_user_id, m.author.id) {
            "user"
        } else {
            // Fail-closed (#303): with no configured allowlist, or for any
            // non-owner author, don't fold their messages into the owner's
            // conversation context.
            continue;
        };
        let mut body = m.content.trim().to_string();
        if !m.attachments.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(attachment_kind_label(&m.attachments));
            if role == "user" {
                for attachment in &m.attachments {
                    let note = original_doc_history_note(attachment, m.id.get())
                        .or_else(|| archived_history_note(attachment, m.id.get()));
                    if let Some(note) = note {
                        body.push('\n');
                        body.push_str(&note);
                    }
                }
            }
        }
        if body.is_empty() {
            continue;
        }
        turns.push(HistoryTurn {
            role,
            body,
            id: m.id.get(),
            reply_to: m.message_reference.as_ref()
                .and_then(|reference| reference.message_id)
                .map(|id| id.get()),
        });
    }
    // `messages` was newest-first; the Vec we built is therefore newest-first too.
    turns.reverse();
    Ok(format_transcript(&history_without_model_controls(&turns), HISTORY_CHAR_CAP))
}

/// Pure renderer so unit tests don't need a live Discord connection.
/// Truncates from the FRONT (oldest) when over `char_cap` — recent context
/// is more valuable than ancient context.
fn format_transcript(turns: &[(&str, String)], char_cap: usize) -> String {
    if turns.is_empty() {
        return String::new();
    }
    let mut kept: Vec<String> = Vec::with_capacity(turns.len());
    let mut total = 0usize;
    for (role, body) in turns.iter().rev() {
        let entry = format!("{role}: {body}\n");
        if total + entry.len() > char_cap {
            break;
        }
        total += entry.len();
        kept.push(entry);
    }
    if kept.is_empty() {
        return String::new();
    }
    kept.reverse();
    let mut out = String::with_capacity(total + 64);
    out.push_str("<conversation_history>\n");
    for entry in kept {
        out.push_str(&entry);
    }
    out.push_str("</conversation_history>");
    out
}

/// Split a wiki answer into Discord-friendly chunks.
/// Post a multi-chunk reply to `channel_id` with reply-chaining and retry
/// (issue #126).
///
/// - Chunk 1 references the original user message (`root_msg`).
/// - Chunks 2..N reference the *previous chunk's* message id, not the root.
///   Discord sometimes rejects rapid-fire reply-to-same-parent sends, and
///   chaining sidesteps that failure mode while still keeping the visual
///   thread together.
/// - Each chunk send retries once on failure with 250ms then 750ms backoff
///   before giving up. The second retry drops the reply reference entirely,
///   in case the reference itself (deleted parent / Discord validation) is
///   what failed.
/// - If a chunk still can't be delivered after both retries, we post a
///   fallback `couldn't deliver remaining N message(s)` notice so the user
///   isn't left thinking the answer ended early. We keep trying subsequent
///   chunks anyway — a single bad chunk shouldn't truncate the whole reply.
/// - 200ms `tokio::time::sleep` between chunks to stay under Discord's
///   per-channel send rate.
async fn send_chunks_reply_chain(
    http: &Http,
    channel_id: ChannelId,
    root_msg: MessageId,
    chunks: Vec<String>,
    attachments: Vec<CreateAttachment>,
    label: &str,
) {
    let total = chunks.len();
    let mut prev_msg_id: Option<MessageId> = None;
    let mut failed_count: usize = 0;

    for (idx, chunk) in chunks.into_iter().enumerate() {
        // 200ms inter-chunk delay (skip before the very first chunk).
        if idx > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }

        let reply_target = if idx == 0 {
            Some(root_msg)
        } else {
            prev_msg_id
        };

        // #440 — outbound files ride on the first chunk only.
        let chunk_files: &[CreateAttachment] = if idx == 0 { &attachments } else { &[] };

        match send_one_with_retry(http, channel_id, reply_target, &chunk, chunk_files, label).await
        {
            Some(sent_id) => {
                prev_msg_id = Some(sent_id);
            }
            None => {
                failed_count += 1;
                // Don't stop the loop — keep trying remaining chunks so a
                // single transient failure doesn't truncate everything.
            }
        }
    }

    if failed_count > 0 {
        let notice = format!(
            "\u{26a0}\u{fe0f} couldn't deliver {failed_count} of {total} message(s) — check logs"
        );
        let builder = CreateMessage::new()
            .content(notice)
            .reference_message(MessageReference::from((channel_id, root_msg)));
        if let Err(e) = channel_id.send_message(http, builder).await {
            warn!("failed to post {label} truncation notice: {e}");
        }
    }
}

/// Send a single chunk with one retry. Returns the sent message id on
/// success, or `None` if both attempts failed.
///
/// Backoff schedule: initial send → 250ms → retry → 750ms → final retry
/// without the reply reference (defensive: in case the parent message
/// reference itself is what Discord rejected).
async fn send_one_with_retry(
    http: &Http,
    channel_id: ChannelId,
    reply_target: Option<MessageId>,
    chunk: &str,
    attachments: &[CreateAttachment],
    label: &str,
) -> Option<MessageId> {
    let attempts: [(u64, bool); 3] = [(0, true), (250, true), (750, false)];
    let mut last_err: Option<String> = None;
    for (delay_ms, use_reference) in attempts {
        if delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
        let mut builder = CreateMessage::new().content(chunk);
        if !attachments.is_empty() {
            // Rebuilt per attempt — CreateAttachment is Clone and the builder
            // consumes its files on send.
            builder = builder.add_files(attachments.iter().cloned());
        }
        if use_reference {
            if let Some(target) = reply_target {
                builder = builder.reference_message(MessageReference::from((channel_id, target)));
            }
        }
        match channel_id.send_message(http, builder).await {
            Ok(sent) => return Some(sent.id),
            Err(e) => {
                last_err = Some(e.to_string());
                warn!("failed to post {label} (delay={delay_ms}ms, ref={use_reference}): {e}");
            }
        }
    }
    if let Some(err) = last_err {
        warn!("giving up on {label} after retries: {err}");
    }
    None
}

pub fn chunk_for_discord(full: &str) -> Vec<String> {
    if full.len() <= DISCORD_MSG_LIMIT {
        return vec![full.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for paragraph in full.split("\n\n") {
        let candidate_len = current.len() + paragraph.len() + 2;
        if candidate_len <= DISCORD_MSG_LIMIT {
            if !current.is_empty() {
                current.push_str("\n\n");
            }
            current.push_str(paragraph);
        } else {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            if paragraph.len() <= DISCORD_MSG_LIMIT {
                current.push_str(paragraph);
            } else {
                for piece in hard_split(paragraph, DISCORD_MSG_LIMIT) {
                    chunks.push(piece);
                }
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn hard_split(s: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::with_capacity(max);
    for c in s.chars() {
        if buf.len() + c.len_utf8() > max {
            out.push(std::mem::replace(&mut buf, String::with_capacity(max)));
        }
        buf.push(c);
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // #1396 — where the owner is told about a turn a restart interrupted.
    fn interrupted(channel: &str, turn_id: &str) -> augmentagent_store::InterruptedDiscordTurn {
        augmentagent_store::InterruptedDiscordTurn {
            guild_id: "1".into(),
            channel_id: channel.into(),
            turn_id: turn_id.into(),
        }
    }

    #[test]
    fn interrupted_text_turn_is_answered_on_its_own_message() {
        assert_eq!(
            interrupted_turn_target(&interrupted("42", "42:77")),
            Some((ChannelId::new(42), Some(MessageId::new(77))))
        );
    }

    #[test]
    fn interrupted_turn_of_any_other_shape_still_gets_a_channel_notice() {
        for turn_id in ["42:voice-start-77", "speech-9", "43:77", "42:0", ""] {
            assert_eq!(
                interrupted_turn_target(&interrupted("42", turn_id)),
                Some((ChannelId::new(42), None)),
                "{turn_id}"
            );
        }
        assert_eq!(interrupted_turn_target(&interrupted("not-a-channel", "x")), None);
    }

    // #1774 — a turn a host signal stopped gets the restart notice, not a
    // "provider unavailable" error; any other failure keeps the error text.
    #[test]
    fn a_failed_turn_closed_as_interrupted_gets_the_restart_notice() {
        let error = anyhow::anyhow!("reasoner chain exhausted for FullAgentic: claude: attempted");
        assert_eq!(failed_turn_reply(&error, true), INTERRUPTED_TURN_NOTICE);
        assert_eq!(
            failed_turn_reply(&error, false),
            "wiki query failed: reasoner chain exhausted for FullAgentic: claude: attempted"
        );
    }

    /// #2413 — a generated reply carrying a hosted bank-link URL is withheld
    /// whole: the link authorizes a bank connection for whoever opens it, and
    /// a reply with the line removed would still be an answer written around
    /// handing it over. The notice names the classification and never the URL,
    /// and the gate runs before the answer is prepared for delivery, so
    /// nothing is posted and no reply text leaves this handler.
    #[test]
    fn reply_containing_hosted_link_url_is_refused() {
        let answer = "Open https://secure.plaid.com/hl/session-token to connect your bank, \
                      then say so here.";
        let classification =
            unsendable_reply_classification(answer).expect("the hosted link must be refused");
        let notice = withheld_reply_notice(classification);
        assert!(notice.contains(classification), "the notice must name the classification: {notice}");
        assert!(!notice.contains("plaid"), "the notice echoed the URL: {notice}");
        assert!(!notice.contains("session-token"), "the notice echoed the URL: {notice}");

        for sendable in [
            "Thursday at 2 works on my end.",
            "The overview is at https://plaid.example.com/docs/hosted-link.",
            "",
        ] {
            assert_eq!(unsendable_reply_classification(sendable), None, "{sendable:?}");
        }

        // The refusal precedes every outbound step of the answer path:
        // delivery preparation, chunking, the post, and the voice bridge.
        let src = include_str!("event_handler.rs");
        let start = src.find("async fn message(&self, ctx: Context").expect("message handler");
        let handler = &src[start..start + src[start..].find("\n    }\n").expect("handler end")];
        let gate = handler
            .find("unsendable_reply_classification(&answer)")
            .expect("the answer path must carry the #2413 gate");
        let deliver = handler.find("prepare_answer_delivery(").expect("answer delivery");
        assert!(gate < deliver, "the #2413 gate must precede answer delivery");

        // The guard is duplicated from channel-core (the dep edge runs the
        // other way); pin the host and the way it is matched so neither can
        // drift.
        let mirror = include_str!("../../augmentagent-channel-core/src/outbound_scrub.rs");
        assert!(
            mirror.contains(&format!("{HOSTED_LINK_HOST:?}")),
            "channel-core no longer classifies this hosted-link host"
        );
        assert!(
            mirror.contains("url.host_str() == Some(HOSTED_LINK_HOST)"),
            "channel-core no longer matches the hosted link by parsed host"
        );
    }

    /// #2641 — the gate reads the URL's *hostname*, so neither hostname case
    /// nor an explicit port carries a hosted link past it.
    #[test]
    fn hosted_link_host_variants_are_refused() {
        for answer in [
            "Open https://SECURE.PLAID.COM/hl/session-token to connect your bank.",
            "Open https://Secure.Plaid.Com/hl/session-token to connect your bank.",
            "Open HTTPS://SECURE.PLAID.COM/hl/session-token to connect your bank.",
            "Open https://secure.plaid.com:443/hl/session-token to connect your bank.",
            "Open <https://SECURE.PLAID.COM:8443/hl/session-token> to connect.",
        ] {
            let classification = unsendable_reply_classification(answer)
                .expect("a hosted-link host variant must be refused");
            assert_eq!(classification, HOSTED_LINK_CLASSIFICATION, "{answer:?}");
            let notice = withheld_reply_notice(classification);
            assert!(
                !notice.to_ascii_lowercase().contains(HOSTED_LINK_HOST),
                "the notice echoed the URL: {notice}"
            );
            assert!(!notice.contains("session-token"), "the notice echoed the URL: {notice}");
        }
    }

    /// A host that merely carries the protected hostname as text is a
    /// different host, and defanged or truncated URL-like prose is not a link
    /// at all: neither costs the reply.
    #[test]
    fn hosted_link_lookalikes_and_malformed_urls_still_send() {
        for answer in [
            "The docs live at https://secure.plaid.com.example.net/hl/overview.",
            "The docs live at https://docs.example.com/secure.plaid.com/hl.",
            "The docs live at https://example.com/?ref=secure.plaid.com.",
            "The defanged form hxxps://secure.plaid.com/hl/session-token is not a link.",
            "A bare https:// with nothing after it is not a link.",
        ] {
            assert_eq!(unsendable_reply_classification(answer), None, "{answer:?}");
        }
    }

    use augmentagent_docs::doc_command_for;

    #[test]
    fn query_threads_are_separate_conversations_under_the_configured_channel() {
        let query = ChannelId::new(10);
        for kind in [ChannelType::PublicThread, ChannelType::PrivateThread, ChannelType::NewsThread] {
            assert!(is_query_thread(kind, Some(query), query));
            assert!(!is_query_thread(kind, Some(ChannelId::new(11)), query));
        }
        assert!(!is_query_thread(ChannelType::Text, Some(query), query));
        assert!(!is_query_thread(ChannelType::Voice, Some(query), query));
    }

    #[test]
    fn manual_send_text_follows_an_ephemeral_ack_so_it_outlives_the_click() {
        // Live 2026-11-02: the paste text arrived as "Only you can see this"
        // because it was the first followup to an ephemeral defer.
        let ack = serde_json::to_value(manual_send_ack()).unwrap();
        assert_eq!(ack["flags"].as_u64().unwrap_or(0) & 64, 64, "the ack absorbs the ephemeral slot");
        let ready = ApprovalActionOutcome::ManualSendReady { text: "lemme check it out".into(), link: None };
        let text = serde_json::to_value(approval_followup(&ready, "a")).unwrap();
        assert_eq!(text["flags"].as_u64().unwrap_or(0) & 64, 0, "the paste text is a normal message");
        assert!(text["content"].as_str().unwrap().contains("lemme check it out"));
    }

    #[tokio::test]
    async fn stalled_typing_request_does_not_block_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = serenity::http::HttpBuilder::new("test-token")
            .proxy(format!("http://{}", listener.local_addr().unwrap()))
            .ratelimiter_disabled(true)
            .build();
        let (accepted, request_started) = tokio::sync::oneshot::channel();
        // A reachable Discord endpoint that accepts the request but never replies.
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            accepted.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            run_with_typing(&http, ChannelId::new(1), async {
                request_started.await.unwrap();
                "answer"
            }),
        )
        .await;
        server.abort();
        assert_eq!(answer.expect("typing must not block the answer"), "answer");
    }

    #[tokio::test]
    async fn stalled_typing_refresh_does_not_block_answer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = serenity::http::HttpBuilder::new("test-token")
            .proxy(format!("http://{}", listener.local_addr().unwrap()))
            .ratelimiter_disabled(true)
            .build();
        let (accepted, refresh_started) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            socket.read(&mut request).await.unwrap();
            socket.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await.unwrap();
            drop(socket);
            let (_socket, _) = listener.accept().await.unwrap();
            accepted.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(TYPING_REFRESH_SECS + 2),
            run_with_typing(&http, ChannelId::new(1), async {
                refresh_started.await.unwrap();
                "answer"
            }),
        )
        .await;
        server.abort();
        assert_eq!(answer.expect("typing refresh must not block the answer"), "answer");
    }

    // ---- #303: fail-closed owner-allowlist check ----

    #[test]
    fn is_authorized_fails_closed_without_allowlist() {
        let owner = UserId::new(111);
        let other = UserId::new(222);
        // No allowlist configured -> everyone is refused (fail-closed).
        assert!(!is_authorized(None, owner));
        assert!(!is_authorized(None, other));
        // Allowlist configured -> only the configured owner passes.
        assert!(is_authorized(Some(owner), owner));
        assert!(!is_authorized(Some(owner), other));
    }

    // ---- #473: envelope markers on the reposted (post-Revise) card ----

    fn store_with_envelope(
        to: Option<&str>,
        cc: Option<&str>,
        bcc: Option<&str>,
    ) -> (augmentagent_store::Store, String, tempfile::NamedTempFile) {
        let f = tempfile::NamedTempFile::new().unwrap();
        let s = augmentagent_store::Store::open(f.path()).unwrap();
        let id = s
            .log_action(
                "m-473",
                None,
                "josh@x.example.com",
                "intro",
                None,
                Some("draft"),
                augmentagent_store::ActionStatus::Pending,
            )
            .unwrap();
        s.set_action_envelope(&id, to, cc, bcc).unwrap();
        (s, id, f)
    }

    /// Review of #2196: a card with a `--send-at` proposal is redrawn (queued
    /// post, reminder, Revise) through this renderer, so the proposal must
    /// show on every redraw while the card is pending, and not once armed.
    #[test]
    fn a_pending_send_time_proposal_shows_on_every_redraw() {
        let (s, id, _f) = store_with_envelope(None, None, None);
        let at = chrono::Utc::now().timestamp_millis() + 3_600_000;
        assert!(!append_envelope_markers("body".into(), Some(&s), &id, "a@b.example.com", None)
            .contains("[sends:"));
        s.set_action_scheduled_at(&id, Some(at)).unwrap();
        let out = append_envelope_markers("body".into(), Some(&s), &id, "a@b.example.com", None);
        let want = format!("[sends: {}]", crate::timeparse::format_local_send_time(at));
        assert!(out.contains(&want), "{out}");
        assert!(out.starts_with("body"), "{out}");
        // Armed: the schedule notice speaks for it; the card marker is gone.
        assert!(s.schedule_action(&id, at, "test").unwrap());
        assert!(!append_envelope_markers("body".into(), Some(&s), &id, "a@b.example.com", None)
            .contains("[sends:"));
    }

    #[test]
    fn envelope_markers_show_overridden_to_and_bcc() {
        let (s, id, _f) =
            store_with_envelope(Some("omer@y.example.com"), None, Some("josh@x.example.com"));
        let out = append_envelope_markers("body".into(), Some(&s), &id, "josh@x.example.com", None);
        assert!(out.contains("[to: omer@y.example.com]"), "missing to marker: {out}");
        assert!(out.contains("[bcc: josh@x.example.com]"), "missing bcc marker: {out}");
        assert!(out.starts_with("body"), "body must lead: {out}");
    }

    #[test]
    fn envelope_markers_show_a_revised_subject() {
        // #652 — the reposted card is the only place the operator can see
        // that Revise actually applied the subject they asked for.
        let (s, id, _f) = store_with_envelope(None, None, None);
        s.set_action_subject(&id, Some("Invoice for July")).unwrap();
        let out = append_envelope_markers("body".into(), Some(&s), &id, "alice@example.com", None);
        assert!(
            out.contains("[subject: Invoice for July]"),
            "missing subject marker: {out}"
        );

        // Untouched subject → no marker, even with an envelope recorded.
        let (s, id, _f) = store_with_envelope(None, Some("cc@example.com"), None);
        let out = append_envelope_markers("body".into(), Some(&s), &id, "alice@example.com", None);
        assert!(!out.contains("[subject:"), "spurious subject marker: {out}");
    }

    #[test]
    fn envelope_markers_omit_to_when_it_matches_card_from() {
        // Self-send (#962: a new-email card's From is the sending account,
        // and here that IS the recipient), so a [to:] marker would be
        // redundant noise — From = To is already the truth.
        let (s, id, _f) =
            store_with_envelope(Some("a@b.example.com"), Some("cc@d.example.com"), None);
        let out = append_envelope_markers("body".into(), Some(&s), &id, "a@b.example.com", None);
        assert!(!out.contains("[to:"), "redundant to marker: {out}");
        assert!(out.contains("[cc: cc@d.example.com]"), "missing cc marker: {out}");
    }

    #[test]
    fn envelope_markers_stay_visible_on_needs_input_drafts() {
        // #629 — a needs-input draft carries a trailing #35 marker, and
        // split_needs_input (run by every card render) discards text after
        // it. The cc marker must land in the human part or it never renders.
        let (s, id, _f) =
            store_with_envelope(Some("a@example.com"), Some("cc@example.com"), None);
        let body = crate::append_needs_input_marker(
            "body",
            &[("scheduling".to_string(), "what time works?".to_string())],
        );
        let out = append_envelope_markers(body, Some(&s), &id, "a@example.com", None);
        let (human, asks) = crate::split_needs_input(&out);
        assert!(
            human.contains("[cc: cc@example.com]"),
            "cc marker lost from rendered card: {out}"
        );
        assert_eq!(asks.len(), 1, "needs-input ask lost: {out}");
        assert_eq!(asks[0].text, "what time works?");
    }

    #[test]
    fn assumes_fence_survives_a_card_re_render_with_every_other_marker() {
        // #785 — a re-rendered card can carry all three carriers at once. The
        // assumes fence is spliced (not truncated) on render, so the envelope
        // markers appended after it must still reach the card.
        let (s, id, _f) =
            store_with_envelope(Some("a@example.com"), Some("cc@example.com"), None);
        let body = crate::append_needs_input_marker(
            &crate::append_assumes_marker("body", &["you're free on the 14th".to_string()]),
            &[("scheduling".to_string(), "what time works?".to_string())],
        );
        let out = append_envelope_markers(body, Some(&s), &id, "a@example.com", None);
        let (human, asks) = crate::split_needs_input(&out);
        let (human, facts) = crate::split_assumes(&human);
        assert_eq!(asks.len(), 1, "needs-input ask lost: {out}");
        assert_eq!(facts, vec!["you're free on the 14th".to_string()]);
        assert!(
            human.contains("[cc: cc@example.com]"),
            "cc marker lost from rendered card: {out}"
        );
        assert!(human.starts_with("body"), "draft text mangled: {human}");
    }

    #[test]
    fn no_envelope_or_no_store_passes_body_through() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let s = augmentagent_store::Store::open(f.path()).unwrap();
        let id = s
            .log_action(
                "m-none",
                None,
                "a@b.example.com",
                "s",
                None,
                Some("d"),
                augmentagent_store::ActionStatus::Pending,
            )
            .unwrap();
        // Row exists but no envelope was ever recorded (auto-triage shape).
        assert_eq!(
            append_envelope_markers("body".into(), Some(&s), &id, "a@b.example.com", None),
            "body"
        );
        // No store wired at all.
        assert_eq!(
            append_envelope_markers("body".into(), None, &id, "a@b.example.com", None),
            "body"
        );
    }

    #[test]
    fn attachment_marker_renders_before_needs_input_and_none_is_unchanged() {
        // #1188 — a file attached to the (replacement) draft is shown as its
        // own `[attachment:]` marker so the redrawn card names exactly what
        // Approve will send. It must land in the HUMAN part (before any #35
        // needs-input marker), which every card render truncates after.
        let f = tempfile::NamedTempFile::new().unwrap();
        let s = augmentagent_store::Store::open(f.path()).unwrap();
        let id = s
            .log_action(
                "m-att",
                None,
                "a@b.example.com",
                "s",
                None,
                Some("d"),
                augmentagent_store::ActionStatus::Pending,
            )
            .unwrap();
        let body = crate::append_needs_input_marker(
            "body",
            &[("scheduling".to_string(), "what time works?".to_string())],
        );
        let out = append_envelope_markers(
            body.clone(),
            Some(&s),
            &id,
            "a@b.example.com",
            Some("invoice.pdf"),
        );
        let (human, asks) = crate::split_needs_input(&out);
        assert!(
            human.contains("[attachment: invoice.pdf]"),
            "attachment marker lost from rendered card: {out}"
        );
        assert_eq!(asks.len(), 1, "needs-input ask lost: {out}");
        // No attachment and no envelope ⇒ body passes through byte-for-byte.
        assert_eq!(
            append_envelope_markers(body.clone(), Some(&s), &id, "a@b.example.com", None),
            body
        );
    }

    // ---- #501: verb-aware startup sweep ----

    #[test]
    fn classify_custom_id_maps_verb_families() {
        // Approve verb family → actionable card.
        for v in ["approve", "revise", "skip", "fill_ask"] {
            let (id, kind) = classify_custom_id(&format!("aa:a1:{v}")).unwrap();
            assert_eq!(id, "a1");
            assert_eq!(kind, SweptKind::Card, "{v} must classify as Card");
        }
        // Notice verb family → scheduled notice.
        for v in ["send_now", "cancel_schedule", "back_to_queue"] {
            let (id, kind) = classify_custom_id(&format!("aa:a2:{v}")).unwrap();
            assert_eq!(id, "a2");
            assert_eq!(kind, SweptKind::Notice, "{v} must classify as Notice");
        }
        // Select/modal verbs and #1135 loop-nag verbs never identify a
        // sweepable message kind.
        for v in [
            "quick_refine",
            "schedule_pick",
            "schedule_modal",
            "revise_modal",
            "fill_ask_modal",
            "loop_ack",
            "loop_dismiss",
        ] {
            assert!(classify_custom_id(&format!("aa:a3:{v}")).is_none());
        }
        // Foreign ids don't classify.
        assert!(classify_custom_id("other:a4:approve").is_none());
    }

    #[test]
    fn sweep_matrix_cards_die_when_resolved_notices_when_schedule_dead() {
        // Actionable card: only the resolved flag matters.
        assert!(!sweep_should_delete(SweptKind::Card, false, false));
        assert!(!sweep_should_delete(SweptKind::Card, false, true));
        assert!(sweep_should_delete(SweptKind::Card, true, false));
        assert!(sweep_should_delete(SweptKind::Card, true, true));
        // Scheduled notice: only schedule liveness matters — a notice for a
        // live scheduled/sending row survives restart, everything else dies
        // (including pending: a back-to-queue'd row's notice is stale).
        assert!(sweep_should_delete(SweptKind::Notice, false, false));
        assert!(sweep_should_delete(SweptKind::Notice, true, false));
        assert!(!sweep_should_delete(SweptKind::Notice, false, true));
        assert!(!sweep_should_delete(SweptKind::Notice, true, true));
    }

    // ---- #1199: superseded/terminal outcome → owner-facing copy ----

    /// AC3 — the seven distinct supersede reasons the store persists must no
    /// longer collapse to the flat pre-#1199 message; each class must carry its
    /// own recovery pointer.
    #[test]
    fn resolved_message_distinguishes_supersede_reasons() {
        const OLD_FLAT: &str = "Already resolved (superseded).";

        // "you already replied" (reconcile Rule 1) and its scheduled sibling:
        // the thread is handled, so no "newest card" pointer.
        for reason in [
            "superseded: you already replied on this thread",
            "superseded: you replied on this thread after scheduling",
        ] {
            let m = resolved_message("superseded", Some(reason));
            assert_ne!(m, OLD_FLAT, "reason {reason:?} must not be the flat msg");
            let lm = m.to_lowercase();
            assert!(lm.contains("already handled"), "got: {m}");
            assert!(!lm.contains("newest card"), "handled thread needs no pointer: {m}");
        }

        // Newer manual reply / follow-up compose / stale / unknown → point at
        // the live card.
        for reason in [
            "superseded by manual reply",
            "superseded by follow-up compose",
            "superseded: stale",
            "superseded: something we have never seen before",
        ] {
            let m = resolved_message("superseded", Some(reason));
            assert_ne!(m, OLD_FLAT, "reason {reason:?} must not be the flat msg");
            assert!(
                m.to_lowercase().contains("newest card for this thread"),
                "reason {reason:?} got: {m}"
            );
        }

        // Bulk/automated sender (Rule 2) → no reply was needed.
        let bulk = resolved_message("superseded", Some("superseded: bulk/automated sender, no reply needed"));
        assert_ne!(bulk, OLD_FLAT);
        assert!(bulk.to_lowercase().contains("no reply needed"), "got: {bulk}");

        // Empty draft (Rule 3 / #484) → recompose.
        let empty = resolved_message("superseded", Some("superseded: no draft to approve (empty draft body)"));
        assert_ne!(empty, OLD_FLAT);
        assert!(empty.to_lowercase().contains("recompose"), "got: {empty}");
    }

    /// AC4 — non-superseded terminal statuses render specific, non-flat copy;
    /// an unknown status falls back to the generic form.
    #[test]
    fn resolved_message_covers_terminal_statuses() {
        assert_eq!(resolved_message("sent", None), "Already sent.");
        assert!(resolved_message("scheduled", None).to_lowercase().contains("scheduled"));
        assert!(resolved_message("sending", None).to_lowercase().contains("sending"));
        assert!(resolved_message("skipped", None).to_lowercase().contains("skipped"));
        assert!(resolved_message("rejected", None).to_lowercase().contains("skipped"));
        assert!(resolved_message("cancelled", None).to_lowercase().contains("cancelled"));
        assert_eq!(
            resolved_message("weird_new_status", None),
            "Already resolved (weird_new_status)."
        );
    }

    /// AC6 — a `None` detail (row gone / no stored message) is safe: non-empty,
    /// no panic, for both a superseded row and the generic fallback.
    #[test]
    fn resolved_message_handles_missing_detail() {
        assert!(!resolved_message("superseded", None).is_empty());
        assert!(!resolved_message("resolved", None).is_empty());
    }

    // ---- #1203: Recompose recovery button ----

    /// AC4 — the `Recomposed` outcome renders success copy that promises the
    /// fresh card AND the durability guarantee (won't be auto-retired again),
    /// so the owner isn't left wondering whether the reconcile sweep will just
    /// vanish it a second time.
    #[test]
    fn describe_recomposed_promises_fresh_card_and_durability() {
        let m = describe(&ApprovalActionOutcome::Recomposed);
        let lm = m.to_lowercase();
        assert!(lm.contains("recompose"), "got: {m}");
        assert!(lm.contains("posted below"), "must promise a fresh card: {m}");
        assert!(
            lm.contains("won't be") || lm.contains("auto-retired"),
            "must promise durability: {m}"
        );
        // Distinct from the neighbouring outcome copy.
        assert_ne!(m, describe(&ApprovalActionOutcome::Unscheduled));
        assert_ne!(
            m,
            describe(&ApprovalActionOutcome::AlreadyResolved {
                status: "superseded".into(),
                detail: Some("superseded: you already replied on this thread".into()),
            })
        );
    }

    /// AC5 — the pure button gate. True ONLY for a `superseded` row whose reason
    /// is a legitimate override (still has a draft worth reposting); false for
    /// the empty-draft supersede (nothing to repost), every non-superseded
    /// terminal status, and an unknown (`None`) reason.
    #[test]
    fn offers_recompose_only_for_recomposable_superseded_reasons() {
        // Legitimate overrides — the owner may still want the drafted reply.
        for reason in [
            "superseded: you already replied on this thread",
            "superseded: you replied on this thread after scheduling",
            "superseded: bulk/automated sender, no reply needed",
            "superseded by manual reply",
            "superseded by follow-up compose",
            "superseded: stale",
            "superseded: something we have never seen before",
        ] {
            assert!(
                offers_recompose("superseded", Some(reason)),
                "reason {reason:?} should offer Recompose"
            );
        }

        // Empty draft (Rule 3 / #484): nothing to repost — no button. Uses the
        // exact reason string the CLI reconcile sweep persists.
        assert!(
            !offers_recompose(
                "superseded",
                Some("superseded: no draft to approve (empty draft body)")
            ),
            "empty-draft supersede must NOT offer Recompose"
        );

        // Unknown reason → don't guess a draft exists.
        assert!(!offers_recompose("superseded", None));

        // Every non-superseded terminal status is off, regardless of detail.
        for status in ["sent", "sending", "scheduled", "skipped", "rejected", "cancelled"] {
            assert!(!offers_recompose(status, None), "status {status} off");
            assert!(
                !offers_recompose(status, Some("superseded: you already replied on this thread")),
                "status {status} off even with a superseded-shaped detail"
            );
        }
    }

    // ---- #1190: durable no-card notice on a failed redraft ----

    fn sample_email() -> augmentagent_store::Email {
        augmentagent_store::Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: "m-1190".into(),
            thread_id: Some("t-1190".into()),
            from: "peer@example.com".into(),
            subject: "Re: proposal".into(),
            body: "the inbound message".into(),
            date: "2026-09-24T00:00:00Z".into(),
            account_entity_id: Some("acc".into()),
            platform: "gmail".into(),
            kind: "dm".into(),
        }
    }

    /// The enumeration seam for the durable notice: `Failed`/`NotFound` are the
    /// only outcomes a redraft path can produce without reposting a card, so
    /// only they warrant the ⚠️ notice. `Revised` reposts a card and
    /// `AlreadyResolved` deletes the stale one + explains ephemerally, so
    /// neither notifies; every other outcome is unreachable from a redraft path
    /// and stays off. Exhaustive so a new variant forces a decision here.
    #[test]
    fn redraft_produced_no_card_covers_all_outcomes() {
        // Notify: the redraft failed and no card was posted.
        assert!(redraft_produced_no_card(&ApprovalActionOutcome::Failed {
            message: "provider refused".into()
        }));
        assert!(redraft_produced_no_card(&ApprovalActionOutcome::NotFound));

        // Do NOT notify: a fresh card was reposted / the stale card handled.
        assert!(!redraft_produced_no_card(&ApprovalActionOutcome::Revised {
            email: sample_email(),
            draft: "new draft".into()
        }));
        assert!(
            !redraft_produced_no_card(&ApprovalActionOutcome::AlreadyResolved {
                status: "superseded".into(),
                detail: None
            })
        );

        // Every other outcome is unreachable from a redraft path — off.
        assert!(!redraft_produced_no_card(&ApprovalActionOutcome::Approved));
        assert!(!redraft_produced_no_card(&ApprovalActionOutcome::Skipped));
        assert!(!redraft_produced_no_card(&ApprovalActionOutcome::Scheduled {
            at_ms: 1,
            local: "t".into()
        }));
        assert!(!redraft_produced_no_card(&ApprovalActionOutcome::Unscheduled));
        assert!(!redraft_produced_no_card(
            &ApprovalActionOutcome::CancelledSchedule
        ));
        assert!(!redraft_produced_no_card(&ApprovalActionOutcome::Recomposed));
    }

    /// #1190 exact repro: the user clicks Revise (or QuickRefine) and `revise`
    /// returns no revised draft. The handler must always emit a durable notice —
    /// including the missing-snapshot path (`NotFound`), which is what the prior
    /// fix gated on a snapshot and therefore left silent. This tests the shared
    /// decision the two handler sites call, so the send path can't regress to
    /// "no snapshot ⇒ no message" without failing here.
    #[test]
    fn failed_redraft_always_yields_a_durable_notice() {
        let content = |o: &ApprovalActionOutcome, e: Option<&augmentagent_store::Email>| {
            redraft_no_card_notice(o, e).map(|m| {
                serde_json::to_value(&m).expect("notice serializes")["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
        };

        // NotFound with NO snapshot (the row was resolved/removed before revise
        // ran) still produces a ⚠️ notice — the case that used to go silent.
        let notfound = content(&ApprovalActionOutcome::NotFound, None)
            .expect("NotFound must yield a notice even without a snapshot");
        assert!(notfound.contains('\u{26A0}'), "notice carries ⚠️: {notfound}");

        // Failed with no snapshot likewise notifies.
        assert!(content(
            &ApprovalActionOutcome::Failed {
                message: "provider refused the redraft".into()
            },
            None,
        )
        .is_some());

        // With a snapshot the notice names the affected draft subject.
        let named = content(
            &ApprovalActionOutcome::Failed {
                message: "boom".into(),
            },
            Some(&sample_email()),
        )
        .expect("Failed yields a notice");
        assert!(named.contains("Re: proposal"), "names the subject: {named}");

        // Outcomes that repost a fresh card or delete the stale one: no notice.
        assert!(content(
            &ApprovalActionOutcome::Revised {
                email: sample_email(),
                draft: "new draft".into()
            },
            Some(&sample_email()),
        )
        .is_none());
        assert!(content(
            &ApprovalActionOutcome::AlreadyResolved {
                status: "superseded".into(),
                detail: None
            },
            None,
        )
        .is_none());
    }

    // ---- #501: outcome → message-cleanup decisions ----

    #[test]
    fn notice_deletion_covers_terminal_outcomes_only() {
        assert!(should_delete_notice(&ApprovalActionOutcome::Approved));
        assert!(should_delete_notice(&ApprovalActionOutcome::CancelledSchedule));
        assert!(should_delete_notice(&ApprovalActionOutcome::Unscheduled));
        assert!(should_delete_notice(&ApprovalActionOutcome::AlreadyResolved {
            status: "sent".into(),
            detail: None
        }));
        // A double-click loser while the schedule is still live (armed, or
        // the winner mid-send) must NOT take the notice down (#501 review).
        assert!(!should_delete_notice(&ApprovalActionOutcome::AlreadyResolved {
            status: "sending".into(),
            detail: None
        }));
        assert!(!should_delete_notice(&ApprovalActionOutcome::AlreadyResolved {
            status: "scheduled".into(),
            detail: None
        }));
        assert!(!should_delete_notice(&ApprovalActionOutcome::Failed {
            message: "x".into()
        }));
        assert!(!should_delete_notice(&ApprovalActionOutcome::NotFound));
    }

    #[test]
    fn card_deletion_after_schedule_keeps_failed_cards() {
        assert!(should_delete_card_after_schedule(
            &ApprovalActionOutcome::Scheduled {
                at_ms: 1,
                local: "t".into()
            }
        ));
        assert!(should_delete_card_after_schedule(
            &ApprovalActionOutcome::AlreadyResolved {
                status: "scheduled".into(),
                detail: None
            }
        ));
        // A guard rejection must leave the card so the owner picks again.
        assert!(!should_delete_card_after_schedule(
            &ApprovalActionOutcome::Failed {
                message: "too soon".into()
            }
        ));
    }

    #[test]
    fn short_answer_is_one_chunk() {
        let chunks = chunk_for_discord("hi there");
        assert_eq!(chunks, vec!["hi there".to_string()]);
    }

    #[test]
    fn splits_on_paragraph_boundary() {
        let para = "a".repeat(1000);
        let full = format!("{para}\n\n{para}\n\n{para}");
        let chunks = chunk_for_discord(&full);
        assert!(chunks.len() >= 2);
        for c in &chunks {
            assert!(c.len() <= DISCORD_MSG_LIMIT, "chunk too long: {}", c.len());
        }
    }

    #[test]
    fn handles_oversize_single_paragraph() {
        let long = "x".repeat(5000);
        let chunks = chunk_for_discord(&long);
        assert!(chunks.len() >= 3);
        for c in &chunks {
            assert!(c.len() <= DISCORD_MSG_LIMIT);
        }
    }

    #[test]
    fn transcript_empty_for_empty_input() {
        assert_eq!(format_transcript(&[], 10_000), "");
    }

    #[test]
    fn transcript_preserves_chronological_order() {
        let turns = vec![
            ("user", "first question".to_string()),
            ("assistant", "first answer".to_string()),
            ("user", "follow-up".to_string()),
        ];
        let out = format_transcript(&turns, 10_000);
        assert!(out.starts_with("<conversation_history>\n"));
        assert!(out.ends_with("</conversation_history>"));
        // Earliest turn should appear before later ones.
        let i1 = out.find("first question").unwrap();
        let i2 = out.find("first answer").unwrap();
        let i3 = out.find("follow-up").unwrap();
        assert!(i1 < i2 && i2 < i3);
    }

    #[test]
    fn model_switch_controls_never_enter_later_conversation_history() {
        let turns = vec![
            HistoryTurn { role: "user", body: "Remember blue lantern".into(), id: 1, reply_to: None },
            HistoryTurn { role: "assistant", body: "I remember blue lantern".into(), id: 2, reply_to: Some(1) },
            HistoryTurn { role: "user", body: "/model set qwen".into(), id: 3, reply_to: None },
            HistoryTurn { role: "assistant", body: "Model set to qwen".into(), id: 4, reply_to: Some(3) },
            HistoryTurn { role: "user", body: "> /model set glm is quoted text".into(), id: 5, reply_to: None },
            HistoryTurn { role: "user", body: "model status".into(), id: 6, reply_to: None },
            HistoryTurn { role: "assistant", body: "Readiness: ready".into(), id: 7, reply_to: Some(6) },
            HistoryTurn { role: "user", body: "/models is a different word".into(), id: 8, reply_to: None },
            HistoryTurn { role: "user", body: "What did I ask you to remember?".into(), id: 9, reply_to: Some(3) },
        ];
        let history = format_transcript(&history_without_model_controls(&turns), HISTORY_CHAR_CAP);
        assert!(!history.contains("/model set qwen"), "{history}");
        assert!(!history.contains("Model set to qwen"), "{history}");
        assert!(!history.contains("model status"), "{history}");
        assert!(!history.contains("Readiness: ready"), "{history}");
        assert!(history.contains("Remember blue lantern"), "{history}");
        assert!(history.contains("> /model set glm is quoted text"), "{history}");
        assert!(history.contains("/models is a different word"), "{history}");
        assert!(history.contains("What did I ask you to remember?"), "{history}");
    }

    #[test]
    fn search_commands_and_their_replies_never_enter_later_history() {
        let turns = vec![
            HistoryTurn { role: "user", body: "Find the lantern vendor".into(), id: 1, reply_to: None },
            HistoryTurn { role: "user", body: "/search provider exa".into(), id: 2, reply_to: None },
            HistoryTurn { role: "assistant", body: "Search and fetch pinned to exa".into(), id: 3, reply_to: Some(2) },
            HistoryTurn { role: "user", body: "/search nonsense".into(), id: 4, reply_to: None },
            HistoryTurn { role: "assistant", body: "Usage: /search".into(), id: 5, reply_to: Some(4) },
            HistoryTurn { role: "user", body: "search for blue lanterns".into(), id: 6, reply_to: None },
            HistoryTurn { role: "user", body: "/searching is a different word".into(), id: 7, reply_to: None },
        ];
        let history = format_transcript(&history_without_model_controls(&turns), HISTORY_CHAR_CAP);
        for hidden in ["/search provider exa", "pinned to exa", "/search nonsense", "Usage: /search"] {
            assert!(!history.contains(hidden), "{hidden} leaked: {history}");
        }
        // The bare word and other words are ordinary messages.
        for kept in ["Find the lantern vendor", "search for blue lanterns", "/searching is a different word"] {
            assert!(history.contains(kept), "{kept} missing: {history}");
        }
    }

    #[test]
    fn private_phone_setup_and_its_replies_never_enter_later_history() {
        let turns = vec![
            HistoryTurn { role: "user", body: "phone number set +12025550123".into(), id: 1, reply_to: None },
            HistoryTurn { role: "assistant", body: "Verification requested".into(), id: 2, reply_to: Some(1) },
            HistoryTurn { role: "user", body: " /PHONE NUMBER verify 123456 ".into(), id: 3, reply_to: None },
            HistoryTurn { role: "assistant", body: "Number verified".into(), id: 4, reply_to: Some(3) },
            HistoryTurn { role: "user", body: "What were we discussing?".into(), id: 5, reply_to: None },
        ];
        let history = history_without_model_controls(&turns);
        assert_eq!(history, vec![("user", "What were we discussing?".into())]);
    }

    #[test]
    fn transcript_drops_oldest_when_over_cap() {
        let turns = vec![
            ("user", "A".repeat(200)),
            ("assistant", "B".repeat(200)),
            ("user", "C".repeat(200)),
        ];
        // Cap small enough that only the last two fit.
        let out = format_transcript(&turns, 500);
        assert!(!out.contains(&"A".repeat(200)));
        assert!(out.contains(&"B".repeat(200)));
        assert!(out.contains(&"C".repeat(200)));
    }

    #[test]
    fn transcript_returns_empty_when_nothing_fits() {
        let turns = vec![("user", "x".repeat(10_000))];
        assert_eq!(format_transcript(&turns, 100), "");
    }

    #[test]
    fn owner_uploads_are_signable_only_with_an_owner_allowlist() {
        let wiki = std::path::Path::new("/wiki");
        assert_eq!(signable_root(Some(wiki), Some(UserId::new(7))), Some(wiki));
        assert_eq!(signable_root(Some(wiki), None), None, "no allowlist: nothing registered");
        assert_eq!(signable_root(None, Some(UserId::new(7))), None);
    }

    #[test]
    fn build_prompt_without_history_matches_bare_prompt() {
        let got = build_prompt_with_context("", "hello", &[], &[]);
        assert_eq!(got, "hello");
    }

    #[test]
    fn build_prompt_layers_history_before_current_message() {
        let history = "<conversation_history>\nuser: hi\nassistant: hello\n</conversation_history>";
        let got = build_prompt_with_context(history, "what's next?", &[], &[]);
        assert!(got.starts_with("<conversation_history>"));
        assert!(got.contains("user's current message:\nwhat's next?"));
    }

    fn att(filename: &str, content_type: Option<&str>) -> Attachment {
        // Round-trip a minimal Attachment through serde_json so we don't have
        // to hand-construct every field of the upstream type.
        let json = serde_json::json!({
            "id": "1",
            "filename": filename,
            "content_type": content_type,
            "size": 1u64,
            "url": "https://cdn.discordapp.com/example.png",
            "proxy_url": "https://cdn.discordapp.com/example.png",
            "ephemeral": false,
        });
        serde_json::from_value(json).expect("attachment fixture should deserialize")
    }

    #[tokio::test]
    async fn document_original_survives_failed_extraction_and_revisions_are_distinct() {
        let mut server = mockito::Server::new_async().await;
        let first_bytes = b"original binary\x00\xff revision one";
        let second_bytes = b"original binary\x00\xff revision two";
        let first_mock = server
            .mock("GET", "/first")
            .with_body(first_bytes)
            .create_async()
            .await;
        let second_mock = server
            .mock("GET", "/second")
            .with_body(second_bytes)
            .create_async()
            .await;
        let mut first = att("agreement.doc", Some("application/msword"));
        first.url = format!("{}/first", server.url());
        first.size = first_bytes.len() as u32;
        let mut second = first.clone();
        second.url = format!("{}/second", server.url());
        second.size = second_bytes.len() as u32;
        let id = (uuid::Uuid::new_v4().as_u128() >> 64) as u64;
        let old = extract_doc_attachments(std::slice::from_ref(&first), id, None).await;
        let new = extract_doc_attachments(&[second], id.wrapping_add(1), None).await;
        assert_eq!(old.originals.len(), 1);
        assert_eq!(new.originals.len(), 1);
        assert_ne!(
            old.originals[0].to_path_buf(),
            new.originals[0].to_path_buf()
        );
        assert_eq!(std::fs::read(&*old.originals[0]).unwrap(), first_bytes);
        assert_eq!(std::fs::read(&*new.originals[0]).unwrap(), second_bytes);
        let history_note = original_doc_history_note(&first, id).unwrap();
        assert!(history_note.contains(&old.originals[0].display().to_string()));
        assert!(history_note.contains("prefer the newest drop"));
        assert!(original_doc_history_note(&first, id.wrapping_add(2))
            .unwrap()
            .contains("unavailable or expired"));
        // #995 — an expired original that was archived points at its S3 copy.
        let index_dir = tempfile::tempdir().unwrap();
        let index = index_dir.path().join("owner-uploads.jsonl");
        crate::owner_images::append_records(&index, &[crate::owner_images::UploadRecord {
            at: 1,
            surface: "discord".into(),
            conversation: "c".into(),
            turn: id.wrapping_add(2).to_string(),
            kind: crate::owner_images::FileKind::Document,
            name: first.filename.clone(),
            size: 1,
            uri: "s3://owner-bucket/owner-uploads/discord/2026-11-29/x.pdf".into(),
        }]);
        let note = original_doc_history_note_in(&first, id.wrapping_add(2), Some(&index)).unwrap();
        assert!(note.contains("archived at s3://owner-bucket/owner-uploads/discord/2026-11-29/x.pdf"), "{note}");
        assert!(note.contains("augmentagent uploads fetch") && !note.contains("expired"), "{note}");
        assert!(old.text.is_empty());
        assert!(old
            .notices
            .iter()
            .any(|n| n.contains("Text extraction failed")));
        assert!(old.notices[0].contains(&format!("Discord drop {id}")));
        assert!(old.notices[0].contains("never re-render"));
        let original_path = old.originals[0].to_path_buf();
        drop(old);
        assert!(
            original_path.exists(),
            "follow-up turns retain the original"
        );
        first_mock.assert_async().await;
        second_mock.assert_async().await;
    }

    #[tokio::test]
    async fn document_original_cleanup_waits_for_retention_and_active_answer() {
        let file = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        let name = file.to_path_buf();
        let active = retain_original(file, std::time::Duration::from_millis(10));
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(name.exists(), "active answer still owns the original");
        drop(active);
        assert!(!name.exists(), "expired original is cleaned up");

        let file = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        let name = file.to_path_buf();
        drop(retain_original(file, std::time::Duration::from_millis(10)));
        assert!(name.exists(), "retained for follow-up turns");
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!name.exists(), "unused original is cleaned up after expiry");
    }

    #[tokio::test]
    async fn document_download_failure_is_explicit_and_never_attachable() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/missing")
            .with_status(404)
            .with_body("not a PDF")
            .create_async()
            .await;
        let mut attachment = att("agreement.pdf", Some("application/pdf"));
        attachment.url = format!("{}/missing", server.url());
        let result = extract_doc_attachments(&[attachment], 14570001, None).await;
        assert!(result.originals.is_empty());
        assert!(result.text.is_empty());
        assert!(result.notices[0].contains("unavailable"));
        assert!(result.notices[0].contains("Do not silently reconstruct"));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn document_original_is_preserved_alongside_successful_text_extraction() {
        if std::process::Command::new("pdftotext")
            .arg("-v")
            .output()
            .is_err()
        {
            return; // converter integration is also exercised by augmentagent-docs
        }
        let bytes = include_bytes!("../../augmentagent-docs/tests/fixtures/text.pdf");
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/doc")
            .with_body(bytes)
            .create_async()
            .await;
        // MIME identifies the format even when the uploaded extension is misleading.
        let mut attachment = att("agreement.txt", Some("application/pdf"));
        attachment.url = format!("{}/doc", server.url());
        attachment.size = bytes.len() as u32;
        let id = (uuid::Uuid::new_v4().as_u128() >> 64) as u64;
        let result = extract_doc_attachments(&[attachment], id, None).await;
        assert_eq!(result.text.len(), 1);
        assert!(result.originals[0].ends_with(format!("aa-doc-{id}-1.pdf")));
        assert_eq!(std::fs::read(&*result.originals[0]).unwrap(), bytes);
        assert!(!std::fs::read(&result.text[0].path).unwrap().is_empty());
        std::fs::remove_file(&result.text[0].path).unwrap();
        mock.assert_async().await;
    }

    #[test]
    fn extension_prefers_filename_then_mime() {
        assert_eq!(extension_for(&att("photo.JPG", Some("image/jpeg"))), "jpg");
        assert_eq!(extension_for(&att("noext", Some("image/png"))), "png");
        assert_eq!(extension_for(&att("noext", Some("image/jpeg"))), "jpg");
        assert_eq!(extension_for(&att("noext", None)), "bin");
    }

    #[test]
    fn extension_for_text_mime_falls_back_to_subtype_mapping() {
        // No filename extension → derive from text/* MIME.
        assert_eq!(extension_for(&att("noext", Some("text/plain"))), "txt");
        assert_eq!(extension_for(&att("noext", Some("text/markdown"))), "md");
        assert_eq!(extension_for(&att("noext", Some("text/csv"))), "csv");
        // Unmapped text MIME falls through to bin (the reasoner reads the
        // file regardless of extension, so this only affects tempfile naming).
        assert_eq!(extension_for(&att("noext", Some("text/x-rust"))), "bin");
    }

    #[test]
    fn extension_for_prefers_filename_extension_over_text_mime() {
        // Filename extension always wins, even when content_type says text/*.
        assert_eq!(extension_for(&att("foo.rs", Some("text/plain"))), "rs");
        assert_eq!(extension_for(&att("README.md", Some("text/plain"))), "md");
    }

    #[test]
    fn build_prompt_with_only_images_does_not_panic_on_empty_text() {
        let images = vec![PathBuf::from("/tmp/aa-img-42-0.png")];
        let prompt = build_prompt("", &images, &[]);
        assert!(prompt.contains("[attached images to analyze"));
        // Images are referenced as cross-provider `IMAGE:` marker lines
        // (mirrors augmentagent_channel_core::images) so a codex failover
        // can translate them into native `-i` attachments.
        assert!(prompt.contains("IMAGE: /tmp/aa-img-42-0.png"));
        assert!(prompt.contains("Use the Read tool"));
    }

    #[test]
    fn build_prompt_combines_text_and_images() {
        let images = vec![
            PathBuf::from("/tmp/aa-img-7-0.png"),
            PathBuf::from("/tmp/aa-img-7-1.jpg"),
        ];
        let prompt = build_prompt("what's in this?", &images, &[]);
        assert!(prompt.starts_with("what's in this?"));
        assert!(prompt.contains("/tmp/aa-img-7-0.png"));
        assert!(prompt.contains("/tmp/aa-img-7-1.jpg"));
    }

    /// #2914 — each archived image's `IMAGE:` line is followed by its `ARCHIVED:` line;
    /// an image whose upload failed (absent from the results) gets none.
    #[test]
    fn owner_prompt_puts_archived_line_right_after_each_archived_image() {
        let images = vec![
            PathBuf::from("/tmp/aa-img-42-0.jpg"),
            PathBuf::from("/tmp/aa-img-42-1.png"),
            PathBuf::from("/tmp/aa-img-42-2.jpg"),
        ];
        let archived = vec![
            (images[0].clone(), "s3://owner-bucket/owner-uploads/discord/2026-11-29/42-0.jpg".to_string()),
            (images[2].clone(), "s3://owner-bucket/owner-uploads/discord/2026-11-29/42-2.jpg".to_string()),
        ];
        let prompt = build_owner_prompt("keep these", &images, &[], &archived);
        let lines: Vec<&str> = prompt.lines().collect();
        let after = |image: &str| lines[lines.iter().position(|l| *l == format!("IMAGE: {image}")).unwrap() + 1];
        assert_eq!(after("/tmp/aa-img-42-0.jpg"), "ARCHIVED: s3://owner-bucket/owner-uploads/discord/2026-11-29/42-0.jpg");
        assert_eq!(after("/tmp/aa-img-42-1.png"), "IMAGE: /tmp/aa-img-42-2.jpg");
        assert_eq!(after("/tmp/aa-img-42-2.jpg"), "ARCHIVED: s3://owner-bucket/owner-uploads/discord/2026-11-29/42-2.jpg");
        assert_eq!(prompt.matches("ARCHIVED:").count(), 2);
        assert_eq!(build_owner_prompt("keep these", &images, &[], &[]), build_prompt("keep these", &images, &[]));
    }

    #[test]
    fn build_prompt_without_images_returns_plain_text() {
        let prompt = build_prompt("hello", &[], &[]);
        assert_eq!(prompt, "hello");
    }

    fn fresh_txt(path: &str) -> DownloadedTextFile {
        DownloadedTextFile {
            path: PathBuf::from(path),
            truncated: false,
            original_size: 1,
            note: None,
        }
    }

    #[test]
    fn build_prompt_includes_text_files() {
        let txts = vec![fresh_txt("/tmp/aa-txt-9-0.md"), fresh_txt("/tmp/aa-txt-9-1.json")];
        let prompt = build_prompt("summarize", &[], &txts);
        assert!(prompt.starts_with("summarize"));
        assert!(prompt.contains("[attached text files to read]"));
        assert!(prompt.contains("/tmp/aa-txt-9-0.md"));
        assert!(prompt.contains("/tmp/aa-txt-9-1.json"));
        assert!(prompt.contains("Use the Read tool"));
        // Non-truncated files do NOT get the marker.
        assert!(!prompt.contains("TRUNCATED"));
    }

    #[test]
    fn build_prompt_combines_images_and_text_files() {
        let images = vec![PathBuf::from("/tmp/aa-img-1-0.png")];
        let txts = vec![fresh_txt("/tmp/aa-txt-1-0.md")];
        let prompt = build_prompt("what do these say?", &images, &txts);
        let img_idx = prompt.find("[attached images to analyze").expect("image block");
        let txt_idx = prompt.find("[attached text files to read]").expect("text block");
        assert!(img_idx < txt_idx);
        assert!(prompt.contains("/tmp/aa-img-1-0.png"));
        assert!(prompt.contains("/tmp/aa-txt-1-0.md"));
    }

    // ---- #939: OCR outcome flows into the prompt as an honest annotation ----

    #[test]
    fn build_prompt_annotates_ocr_notes() {
        let txts = vec![
            DownloadedTextFile {
                path: PathBuf::from("/tmp/aa-doc-9-0.txt"),
                truncated: false,
                original_size: 0,
                note: augmentagent_docs::OcrOutcome::Unavailable.note(),
            },
            DownloadedTextFile {
                path: PathBuf::from("/tmp/aa-doc-9-1.txt"),
                truncated: false,
                original_size: 4200,
                note: augmentagent_docs::OcrOutcome::Applied { pages: 3 }.note(),
            },
            fresh_txt("/tmp/aa-doc-9-2.txt"),
        ];
        let prompt = build_prompt("review the report", &[], &txts);
        let line = |needle: &str| {
            prompt
                .lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("no line for {needle}"))
                .to_string()
        };
        // Owner rule: no key ⇒ a CLEAR signal naming the env var, never a
        // silent blank the agent would mistake for an empty document.
        let unavailable = line("aa-doc-9-0.txt");
        assert!(unavailable.contains("OCR unavailable"), "{unavailable}");
        assert!(unavailable.contains("MISTRAL_API_KEY"), "{unavailable}");
        let applied = line("aa-doc-9-1.txt");
        assert!(applied.contains("OCR"), "{applied}");
        assert!(applied.contains("3 pages"), "{applied}");
        // A digital PDF (text layer fine) gets no OCR chatter.
        let plain = line("aa-doc-9-2.txt");
        assert!(!plain.contains("OCR"), "{plain}");
    }

    #[test]
    fn build_prompt_annotates_truncated_files() {
        let txts = vec![
            DownloadedTextFile {
                path: PathBuf::from("/tmp/aa-txt-3-0.log"),
                truncated: true,
                original_size: 4 * 1_048_576 + 700_000, // ~4.7 MB
                note: None,
            },
            fresh_txt("/tmp/aa-txt-3-1.md"),
        ];
        let prompt = build_prompt("anything weird in the log?", &[], &txts);
        // Truncated file gets the marker.
        assert!(prompt.contains("/tmp/aa-txt-3-0.log"));
        assert!(prompt.contains("TRUNCATED — first 1.0 MB of 4.7 MB"));
        // Non-truncated sibling does not.
        let md_line = prompt
            .lines()
            .find(|l| l.contains("aa-txt-3-1.md"))
            .expect("md line");
        assert!(!md_line.contains("TRUNCATED"));
    }

    #[test]
    fn truncate_returns_full_buffer_when_under_cap() {
        let bytes = vec![0u8; 500_000];
        let (slice, truncated) = truncate_text_bytes(&bytes);
        assert_eq!(slice.len(), 500_000);
        assert!(!truncated);
    }

    #[test]
    fn truncate_clips_to_cap_when_over() {
        let bytes = vec![0u8; (MAX_TEXT_BYTES + 1) as usize];
        let (slice, truncated) = truncate_text_bytes(&bytes);
        assert_eq!(slice.len(), MAX_TEXT_BYTES as usize);
        assert!(truncated);
    }

    #[test]
    fn partition_accepts_up_to_download_cap_and_rejects_beyond() {
        let just_under = att_sized("a.log", Some("text/plain"), MAX_DOWNLOAD_BYTES);
        let just_over = att_sized("b.log", Some("text/plain"), MAX_DOWNLOAD_BYTES + 1);
        let between = att_sized("c.log", Some("text/plain"), MAX_TEXT_BYTES + 1);
        let p = partition_attachments(&[just_under, just_over, between]);
        // Files in MAX_TEXT_BYTES..=MAX_DOWNLOAD_BYTES are accepted (will be truncated at download).
        let accepted_names: Vec<&str> =
            p.text_files.iter().map(|a| a.filename.as_str()).collect();
        assert_eq!(accepted_names, vec!["a.log", "c.log"]);
        // Only files > MAX_DOWNLOAD_BYTES are rejected.
        assert_eq!(p.rejected.len(), 1);
        assert_eq!(p.rejected[0].filename, "b.log");
        assert!(matches!(p.rejected[0].reason, RejectReason::Oversize { .. }));
    }

    #[test]
    fn attachment_kind_label_picks_label_per_kind() {
        assert_eq!(
            attachment_kind_label(&[att("a.png", Some("image/png"))]),
            "[image attachment]"
        );
        assert_eq!(
            attachment_kind_label(&[att("b.md", Some("text/markdown"))]),
            "[text attachment]"
        );
        assert_eq!(
            attachment_kind_label(&[
                att("a.png", Some("image/png")),
                att("b.md", Some("text/markdown")),
            ]),
            "[image + text attachment]"
        );
        assert_eq!(
            attachment_kind_label(&[att("c.zip", Some("application/zip"))]),
            "[attachment]"
        );
    }

    fn att_sized(filename: &str, content_type: Option<&str>, size: u32) -> Attachment {
        let json = serde_json::json!({
            "id": "1",
            "filename": filename,
            "content_type": content_type,
            "size": size,
            "url": "https://cdn.discordapp.com/example.png",
            "proxy_url": "https://cdn.discordapp.com/example.png",
            "ephemeral": false,
        });
        serde_json::from_value(json).expect("attachment fixture should deserialize")
    }

    #[test]
    fn filter_text_by_content_type() {
        let atts = vec![
            att("a.txt", Some("text/plain")),
            att("b.md", Some("text/markdown")),
            att("c.png", Some("image/png")),
            att("d.pdf", Some("application/pdf")),
        ];
        let texts = filter_text_attachments(&atts);
        let names: Vec<&str> = texts.iter().map(|a| a.filename.as_str()).collect();
        assert_eq!(names, vec!["a.txt", "b.md"]);
    }

    #[test]
    fn filter_text_by_extension_when_content_type_missing() {
        let atts = vec![
            att("a.rs", None),
            att("b.md", None),
            att("c.json", None),
            att("d.bin", None),
            att("e.exe", None),
        ];
        let texts = filter_text_attachments(&atts);
        let names: Vec<&str> = texts.iter().map(|a| a.filename.as_str()).collect();
        assert_eq!(names, vec!["a.rs", "b.md", "c.json"]);
    }

    #[test]
    fn filter_text_rejects_oversized() {
        // Files in MAX_TEXT_BYTES..=MAX_DOWNLOAD_BYTES are accepted (and
        // truncated at download time); only files > MAX_DOWNLOAD_BYTES drop.
        let atts = vec![
            att_sized("small.txt", Some("text/plain"), 500_000),
            att_sized("big.txt", Some("text/plain"), MAX_DOWNLOAD_BYTES + 1),
        ];
        let texts = filter_text_attachments(&atts);
        let names: Vec<&str> = texts.iter().map(|a| a.filename.as_str()).collect();
        assert_eq!(names, vec!["small.txt"]);
    }

    #[test]
    fn filter_text_rejects_denylisted_extensions() {
        let atts = vec![
            att("ok.json", Some("text/plain")),
            att("creds.env", Some("text/plain")),
            att("secret.pem", Some("text/plain")),
            att("cert.p12", None),
            att("normal.txt", Some("text/plain")),
        ];
        let texts = filter_text_attachments(&atts);
        let names: Vec<&str> = texts.iter().map(|a| a.filename.as_str()).collect();
        assert_eq!(names, vec!["ok.json", "normal.txt"]);
    }

    #[test]
    fn partition_classifies_image_text_and_rejected() {
        let atts = vec![
            att("photo.png", Some("image/png")),
            att("notes.md", Some("text/markdown")),
            att("archive.zip", Some("application/zip")),
        ];
        let p = partition_attachments(&atts);
        assert_eq!(
            p.images.iter().map(|a| a.filename.as_str()).collect::<Vec<_>>(),
            vec!["photo.png"]
        );
        assert_eq!(
            p.text_files
                .iter()
                .map(|a| a.filename.as_str())
                .collect::<Vec<_>>(),
            vec!["notes.md"]
        );
        assert_eq!(p.rejected.len(), 1);
        assert_eq!(p.rejected[0].filename, "archive.zip");
        assert!(matches!(
            p.rejected[0].reason,
            RejectReason::UnsupportedType { .. }
        ));
    }

    #[test]
    fn partition_rejects_oversize_with_size_in_reason() {
        let big = MAX_DOWNLOAD_BYTES + 1;
        let atts = vec![att_sized("huge.log", Some("text/plain"), big)];
        let p = partition_attachments(&atts);
        assert!(p.text_files.is_empty());
        assert_eq!(p.rejected.len(), 1);
        match &p.rejected[0].reason {
            RejectReason::Oversize { size } => assert_eq!(*size, big),
            other => panic!("expected Oversize, got {other:?}"),
        }
    }

    #[test]
    fn partition_rejects_denylist_even_with_text_mime() {
        let atts = vec![
            att("ok.json", Some("text/plain")),
            att("creds.env", Some("text/plain")),
            att("secret.pem", Some("text/plain")),
        ];
        let p = partition_attachments(&atts);
        assert_eq!(
            p.text_files
                .iter()
                .map(|a| a.filename.as_str())
                .collect::<Vec<_>>(),
            vec!["ok.json"]
        );
        let rejected_names: Vec<&str> =
            p.rejected.iter().map(|r| r.filename.as_str()).collect();
        assert_eq!(rejected_names, vec!["creds.env", "secret.pem"]);
        assert!(p
            .rejected
            .iter()
            .all(|r| matches!(r.reason, RejectReason::SecurityDenylist)));
    }

    #[test]
    fn format_rejection_footer_returns_none_when_empty() {
        assert_eq!(format_rejection_footer(&[]), None);
    }

    #[test]
    fn format_rejection_footer_renders_each_reason_kind() {
        let rejected = vec![
            RejectedAttachment {
                filename: "creds.env".into(),
                reason: RejectReason::SecurityDenylist,
            },
            RejectedAttachment {
                filename: "huge.log".into(),
                reason: RejectReason::Oversize {
                    size: MAX_DOWNLOAD_BYTES + MAX_TEXT_BYTES / 2,
                },
            },
            RejectedAttachment {
                filename: "weird.iso".into(),
                reason: RejectReason::UnsupportedType {
                    content_type: Some("application/octet-stream".into()),
                    ext: Some("iso".into()),
                },
            },
        ];
        let footer = format_rejection_footer(&rejected).expect("footer");
        assert!(footer.starts_with("\u{26A0}\u{FE0F} skipped: "));
        assert!(footer.contains("creds.env (security)"));
        assert!(footer.contains("huge.log (8.5 MB > 8.0 MB)"));
        assert!(footer.contains("weird.iso (unsupported: application/octet-stream)"));
    }

    #[test]
    fn format_rejection_footer_falls_back_to_ext_when_no_content_type() {
        let rejected = vec![RejectedAttachment {
            filename: "thing.dat".into(),
            reason: RejectReason::UnsupportedType {
                content_type: None,
                ext: Some("dat".into()),
            },
        }];
        let footer = format_rejection_footer(&rejected).expect("footer");
        assert!(footer.contains("thing.dat (unsupported: dat)"));
    }

    #[test]
    fn doc_kind_for_detects_each_format() {
        assert_eq!(
            doc_kind_for(&att("report.pdf", Some("application/pdf"))),
            Some(DocKind::Pdf)
        );
        // Discord sometimes omits content_type — extension still detects.
        assert_eq!(doc_kind_for(&att("report.pdf", None)), Some(DocKind::Pdf));
        assert_eq!(
            doc_kind_for(&att(
                "notes.docx",
                Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
            )),
            Some(DocKind::Docx)
        );
        assert_eq!(doc_kind_for(&att("notes.docx", None)), Some(DocKind::Docx));
        assert_eq!(
            doc_kind_for(&att("legacy.doc", Some("application/msword"))),
            Some(DocKind::Doc)
        );
        assert_eq!(doc_kind_for(&att("legacy.doc", None)), Some(DocKind::Doc));
    }

    #[test]
    fn doc_kind_for_returns_none_for_non_docs() {
        assert_eq!(doc_kind_for(&att("a.png", Some("image/png"))), None);
        assert_eq!(doc_kind_for(&att("b.txt", Some("text/plain"))), None);
        assert_eq!(doc_kind_for(&att("c.zip", Some("application/zip"))), None);
        assert_eq!(doc_kind_for(&att("noext", None)), None);
    }

    #[test]
    fn doc_command_for_pdf_invokes_pdftotext() {
        let (program, args) = doc_command_for(DocKind::Pdf, std::path::Path::new("/tmp/x.pdf"));
        assert_eq!(program, "pdftotext");
        assert!(args.iter().any(|a| a == "-layout"));
        assert!(args.iter().any(|a| a == "/tmp/x.pdf"));
        // Trailing "-" tells pdftotext to write to stdout.
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn doc_command_for_docx_and_doc_invoke_pandoc() {
        for kind in [DocKind::Docx, DocKind::Doc] {
            let (program, args) = doc_command_for(kind, std::path::Path::new("/tmp/x.docx"));
            assert_eq!(program, "pandoc", "kind={kind:?}");
            assert!(args.iter().any(|a| a == "--to=plain"), "kind={kind:?}");
            assert!(args.iter().any(|a| a == "/tmp/x.docx"), "kind={kind:?}");
        }
    }

    #[test]
    fn partition_routes_docs_into_docs_bucket() {
        let atts = vec![
            att("report.pdf", Some("application/pdf")),
            att("notes.docx", None),
            att("readme.md", Some("text/markdown")),
            att("photo.png", Some("image/png")),
            att("archive.zip", Some("application/zip")),
        ];
        let p = partition_attachments(&atts);
        let doc_names: Vec<&str> = p.docs.iter().map(|a| a.filename.as_str()).collect();
        assert_eq!(doc_names, vec!["report.pdf", "notes.docx"]);
        assert_eq!(
            p.text_files
                .iter()
                .map(|a| a.filename.as_str())
                .collect::<Vec<_>>(),
            vec!["readme.md"]
        );
        assert_eq!(
            p.images.iter().map(|a| a.filename.as_str()).collect::<Vec<_>>(),
            vec!["photo.png"]
        );
        assert_eq!(p.rejected.len(), 1);
        assert_eq!(p.rejected[0].filename, "archive.zip");
    }
}

#[cfg(test)]
#[path = "approval_delivery_tests.rs"]
mod approval_delivery_tests;
