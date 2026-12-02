//! Jarvis Dashboard turn runner (spec web-dashboard-v2 D1, §5.2.1).
//!
//! `submit` records the turn and returns at once; a background task runs it
//! through `run_surface_turn_with_fallback` with the turn ref `web:<turn_id>`,
//! this registry's cancel token and the thread's fallback history. The
//! per-conversation queue runs first, so at most one turn per thread is past
//! it; inside the answer closure a global semaphore caps concurrent web
//! turns, then `queued → running` is compared-and-swapped (a failed swap
//! means the turn was cancelled). Exactly one terminal write follows. An
//! owner command (#2874) is answered before all of this, with no model
//! call, but only after the same `queued → running` swap, so a cancelled
//! command never runs.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use augmentagent_approval_discord::{AuditCtx, QueryHandler};
use augmentagent_channel_core::reasoner::ReasonerError;
use augmentagent_channel_core::surface_turn::{
    run_surface_turn_with_fallback, SurfaceTurnOutcome, SurfaceTurnRequest,
};
use augmentagent_store::web_chat::{
    web_conversation, web_turn_ref, WebChatResult, WebSubmitted, WebThread, WebTurnEnd,
    WebTurnErrorCode, WebTurnStatus,
};
use augmentagent_store::{Store, SurfaceTurnStatus};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Concurrent web turns across all threads.
pub const WEB_TURN_PERMITS: usize = 3;
const MAX_ERROR_CHARS: usize = 500;

/// The audit context of a web turn (spec D1, T1): owner-authenticated, no
/// Discord guild, channel or http, so Discord-posting and channel-scoped
/// tools are not attached.
pub fn web_audit_ctx(thread_id: &str, turn_id: &str) -> AuditCtx {
    AuditCtx {
        session_id: format!("web:{thread_id}:{turn_id}"),
        owner_authorized: true,
        ..AuditCtx::empty()
    }
}

tokio::task_local! {
    /// The web thread whose turn is running (#2777). Set only by the runner.
    static WEB_THREAD: String;
}

/// Run `f` as part of a turn on web thread `thread_id`, so channel-scoped
/// tools bind to the thread (#2777).
pub async fn in_web_turn<F: std::future::Future>(thread_id: &str, f: F) -> F::Output {
    WEB_THREAD.scope(thread_id.to_string(), f).await
}

/// The conversation key channel-scoped tools (computer use, browser,
/// compute, newsletter, model switch) bind to: the Discord channel, or
/// `web:<thread_id>` inside a web turn. `None` for any other turn.
pub fn tool_scope(ctx: &AuditCtx) -> Option<String> {
    match ctx.channel_id {
        Some(channel) => Some(channel.get().to_string()),
        None => web_thread_scope(),
    }
}

/// `web:<thread_id>` inside a web turn.
pub fn web_thread_scope() -> Option<String> {
    WEB_THREAD.try_with(|thread| format!("web:{thread}")).ok()
}

/// A command typed in a web thread that is answered without the model, as
/// Discord answers `loop …` (#2817). The runner asks each in order; the first
/// reply ends the turn.
#[async_trait::async_trait]
pub trait WebCommand: Send + Sync {
    /// The reply to `text` in thread `thread_id`, or `None` for the model.
    async fn reply(&self, thread_id: &str, text: &str) -> Option<String>;
}

/// End the turn's TabAgent session once the turn is over, so its browser
/// recording closes and uploads even when the tabagent-tool child was killed
/// before it could end the session itself (#2845).
async fn end_browser_session(thread_id: &str, turn_id: &str) {
    crate::tabagent_tool::end_turn_session(&web_audit_ctx(thread_id, turn_id)).await;
}

pub struct WebTurnRunner {
    store: Arc<Store>,
    handler: Arc<dyn QueryHandler>,
    cwd: String,
    commands: Vec<Arc<dyn WebCommand>>,
    permits: Semaphore,
    cancels: Mutex<HashMap<String, CancellationToken>>,
}

impl WebTurnRunner {
    /// A runner with no pre-model commands (tests).
    #[cfg(test)]
    pub fn new(store: Arc<Store>, handler: Arc<dyn QueryHandler>, cwd: String) -> Arc<Self> {
        Self::with_commands(store, handler, cwd, Vec::new())
    }

    /// A runner that answers `commands` before the model.
    pub fn with_commands(
        store: Arc<Store>,
        handler: Arc<dyn QueryHandler>,
        cwd: String,
        commands: Vec<Arc<dyn WebCommand>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            handler,
            cwd,
            commands,
            permits: Semaphore::new(WEB_TURN_PERMITS),
            cancels: Mutex::default(),
        })
    }

    /// `turn.submit`: record the turn and, when it is new, run it in the
    /// background. A replay returns the stored status and runs nothing.
    pub fn submit(
        self: &Arc<Self>,
        thread_id: &str,
        turn_id: &str,
        text: &str,
    ) -> WebChatResult<WebSubmitted> {
        let submitted = self.store.web_submit_turn(thread_id, turn_id, text)?;
        if submitted.fresh {
            let token = CancellationToken::new();
            self.registry().insert(turn_id.to_string(), token.clone());
            let runner = Arc::clone(self);
            let (thread_id, turn_id, text) =
                (thread_id.to_string(), turn_id.to_string(), text.to_string());
            tokio::spawn(async move { runner.run(&thread_id, &turn_id, &text, token).await });
        }
        Ok(submitted)
    }

    /// `turn.cancel`: fire the token if one is registered, and cancel a
    /// queued turn outright. A running turn is cancelled by its runner.
    pub fn cancel(&self, turn_id: &str) -> WebChatResult<WebTurnStatus> {
        if let Some(token) = self.registry().get(turn_id) {
            token.cancel();
        }
        self.store.web_cancel_queued_turn(turn_id)
    }

    /// `thread.reset_session`, refused while the thread is busy.
    pub fn reset_session(&self, thread_id: &str) -> WebChatResult<WebThread> {
        self.store.web_reset_session(thread_id)
    }

    fn registry(&self) -> std::sync::MutexGuard<'_, HashMap<String, CancellationToken>> {
        self.cancels.lock().expect("web cancel registry poisoned")
    }

    async fn command_reply(&self, thread_id: &str, text: &str) -> Option<String> {
        for command in &self.commands {
            if let Some(reply) = command.reply(thread_id, text).await {
                return Some(reply);
            }
        }
        None
    }

    async fn run(&self, thread_id: &str, turn_id: &str, text: &str, token: CancellationToken) {
        // #2874 — an owner command is answered without a model call, after
        // the same claim, so a cancelled turn runs no command.
        if self.handler.is_web_owner_command(text) {
            return self.run_command(thread_id, turn_id, text).await;
        }
        // #2817 — a registered command is answered without a model call.
        if let Some(reply) = self.command_reply(thread_id, text).await {
            return self.answer_command(turn_id, &reply);
        }
        let turn = web_turn_ref(thread_id, turn_id);
        let request = SurfaceTurnRequest {
            turn: &turn,
            history: "",
            current: text,
            cwd: &self.cwd,
        };
        let store = &self.store;
        let failed_flag = AtomicBool::new(false);
        let answer_failed = &failed_flag;
        let result = run_surface_turn_with_fallback(
            store,
            request,
            || {
                augmentagent_channel_core::model_selection::SelectionStore::new(
                    augmentagent_channel_core::model_selection::config_path(),
                )
                .selected(Some(&format!("web:{thread_id}")))
            },
            // #2812 — a latched native provider falls back like Discord.
            |provider| self.handler.native_provider_ready(provider.name()),
            Some(&token),
            |prompt: String| async move {
                let _permit = self.permits.acquire().await?;
                if !store.web_start_turn(turn_id)? {
                    anyhow::bail!("web turn was cancelled before it started");
                }
                let ctx = web_audit_ctx(thread_id, turn_id);
                let answer = in_web_turn(
                    thread_id,
                    augmentagent_approval_discord::interaction::owner_history(
                        true,
                        self.handler.answer(&ctx, &prompt),
                    ),
                )
                .await;
                answer_failed.store(answer.is_err(), Ordering::SeqCst);
                answer
            },
            || async { Ok(store.web_fallback_history(thread_id, turn_id)?) },
        )
        .await;
        let end = match &result {
            Ok(SurfaceTurnOutcome::Answered(reply)) => WebTurnEnd::Done(reply),
            Ok(SurfaceTurnOutcome::Cancelled) => WebTurnEnd::Cancelled,
            Err(error) => {
                let code = self.classify(&turn, error, answer_failed.load(Ordering::SeqCst));
                tracing::warn!(turn_id, code = code.as_str(), error = %format!("{error:#}"),
                    "web turn failed");
                let text: String = format!("{error:#}").chars().take(MAX_ERROR_CHARS).collect();
                self.end(turn_id, WebTurnEnd::Failed(code, &text));
                return end_browser_session(thread_id, turn_id).await;
            }
        };
        self.end(turn_id, end);
        end_browser_session(thread_id, turn_id).await;
    }

    /// Claim the turn, then run the owner command and record its reply as
    /// the turn's answer. A turn cancelled while queued stays cancelled and
    /// the command never runs, so a cancelled turn changes no state and
    /// kills no process.
    async fn run_command(&self, thread_id: &str, turn_id: &str, text: &str) {
        match self.store.web_start_turn(turn_id) {
            Ok(true) => {}
            Ok(false) => {
                self.registry().remove(turn_id);
                return;
            }
            Err(error) => {
                let text: String = error.to_string().chars().take(MAX_ERROR_CHARS).collect();
                return self.end(turn_id, WebTurnEnd::Failed(WebTurnErrorCode::Internal, &text));
            }
        }
        match self.handler.web_owner_command(thread_id, turn_id, text).await {
            Some(reply) => self.end(turn_id, WebTurnEnd::Done(&reply)),
            // `is_web_owner_command` accepted the text, so this cannot
            // happen; the claimed turn still needs its one terminal write.
            None => {
                tracing::error!(turn_id, "web owner command gave no reply");
                self.end(
                    turn_id,
                    WebTurnEnd::Failed(WebTurnErrorCode::Internal, "owner command gave no reply"),
                );
            }
        }
    }

    /// Record a command reply as the turn's answer. A turn cancelled while
    /// queued stays cancelled and gets no reply.
    fn answer_command(&self, turn_id: &str, reply: &str) {
        match self.store.web_start_turn(turn_id) {
            Ok(true) => self.end(turn_id, WebTurnEnd::Done(reply)),
            Ok(false) => {
                self.registry().remove(turn_id);
            }
            Err(error) => {
                let text: String = error.to_string().chars().take(MAX_ERROR_CHARS).collect();
                self.end(turn_id, WebTurnEnd::Failed(WebTurnErrorCode::Internal, &text));
            }
        }
    }

    fn end(&self, turn_id: &str, end: WebTurnEnd<'_>) {
        // A false result means the row already left the states `end` applies
        // to (cancelled while queued); the row is then already terminal.
        if let Err(error) = self.store.web_end_turn(turn_id, end) {
            tracing::error!(turn_id, error = %error, "web turn terminal write failed");
        }
        self.registry().remove(turn_id);
    }

    /// Turn error code (§5.2.1). `uncertain_session` comes from a store
    /// probe, never from the error text.
    fn classify(
        &self,
        turn: &augmentagent_store::SurfaceTurnRef,
        error: &anyhow::Error,
        answer_failed: bool,
    ) -> WebTurnErrorCode {
        if matches!(
            ReasonerError::find_in(error),
            Some(ReasonerError::Interrupted { .. })
        ) {
            return WebTurnErrorCode::Interrupted;
        }
        let conversation_uncertain = self
            .store
            .surface_conversation(&web_conversation(turn.conversation().conversation_id()))
            .ok()
            .flatten()
            .is_some_and(|binding| binding.uncertain);
        let claim_unresolved = self
            .store
            .surface_turn_state(turn)
            .ok()
            .flatten()
            .is_some_and(|state| {
                state.status != SurfaceTurnStatus::Complete && state.resolution.is_none()
            });
        if conversation_uncertain || claim_unresolved {
            WebTurnErrorCode::UncertainSession
        } else if answer_failed {
            WebTurnErrorCode::ProviderError
        } else {
            WebTurnErrorCode::Internal
        }
    }
}
