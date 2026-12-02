//! `loop …` and "remind me …" typed in a Jarvis Dashboard thread (#2817):
//! answered before the model by the shared loop command path, with loops
//! owned by the Discord owner so `loop list` shows the same loops on both.
use std::sync::Arc;

use augmentagent_approval_discord::{handle_web_text, is_web_loop_text, LoopCommandParser};
use augmentagent_store::Store;

use crate::web_turn_runner::WebCommand;

pub struct WebLoopCommands {
    store: Arc<Store>,
    parser: Arc<dyn LoopCommandParser>,
    owner: String,
}

impl WebLoopCommands {
    pub fn new(store: Arc<Store>, parser: Arc<dyn LoopCommandParser>, owner: String) -> Self {
        Self { store, parser, owner }
    }

    /// The owner web loops belong to: the Discord owner when configured.
    pub fn owner_from_env() -> String {
        std::env::var("DISCORD_ALLOWED_USER_ID")
            .ok()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| "web-owner".into())
    }
}

/// The model a thread pinned with `/model`, as Discord captures it for a new
/// loop; the daemon default is left to the loop runner.
fn thread_model(thread_id: &str) -> Option<String> {
    use augmentagent_channel_core::model_selection::{config_path, SelectionStore};
    match SelectionStore::new(config_path()).describe(&format!("web:{thread_id}")) {
        Ok((model, "conversation")) => model.map(|kind| kind.name().to_string()),
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(thread_id, error = %error, "web loop: model selection unreadable");
            None
        }
    }
}

#[async_trait::async_trait]
impl WebCommand for WebLoopCommands {
    async fn reply(&self, thread_id: &str, text: &str) -> Option<String> {
        if !is_web_loop_text(text) {
            return None;
        }
        let model = thread_model(thread_id);
        handle_web_text(
            Some(&self.store),
            Some(self.parser.as_ref()),
            &self.owner,
            thread_id,
            text,
            model.as_deref(),
        )
        .await
    }
}
