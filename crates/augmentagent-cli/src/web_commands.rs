//! #2874 — owner chat commands typed in a Jarvis Dashboard thread.
//!
//! The web turn runner asks [`run`] (through
//! `QueryHandler::web_owner_command`) before any model call. Each command is
//! answered by the same function the Discord dispatcher calls, keyed by the
//! thread's conversation scope `web:<thread_id>`, so a reply reads exactly
//! as it does on Discord. The dashboard is owner-authenticated, which is
//! what Discord's owner allowlist guard stands for.

use augmentagent_approval_discord::owner_commands::OWNER_COMMANDS;
use augmentagent_store::web_chat::web_conversation;

/// The commands a web thread answers: what to type, and the shared owner
/// command registry entry that describes it.
const WEB_COMMANDS: &[(&str, &str)] = &[
    ("/model [list | status | set <claude|codex|qwen|glm> [scope:default] | reset [scope:default]]", "model"),
    ("/search [status | list | provider <id|auto> [scope:default] | fetch <id|auto> [scope:default] | reset [scope:default]]", "search"),
    ("!loops [stop <PID> [--force] | stop --all]", "processes"),
    ("!journal <text> | !journal done [title]", "journal"),
    ("help", "help"),
];

/// Whether `text` is one of this surface's commands. Pure, so the turn
/// runner can ask it before it claims the turn: a command may change state
/// (`/model set`) or kill a process (`!loops stop`), so it must not run for
/// a turn that was cancelled while queued. Every command is recognised by
/// its first token, which is what [`run`] dispatches on, so `run` answers
/// whatever this accepts.
pub(crate) fn is_command(text: &str) -> bool {
    let text = text.trim();
    is_help(text) || is_model(text) || is_search(text) || is_loops(text)
}

/// The reply to an owner command typed in web thread `thread_id` as turn
/// `turn_id`, or `None` for ordinary text that goes to the model. Called
/// only for text [`is_command`] accepted, once the turn is claimed.
pub(crate) async fn run(
    querier: &crate::WikiQuerier,
    thread_id: &str,
    _turn_id: &str,
    text: &str,
) -> Option<String> {
    let text = text.trim();
    let scope = format!("web:{thread_id}");
    if is_help(text) {
        return Some(help());
    }
    if is_model(text) {
        return model(querier, thread_id, &scope, text);
    }
    if is_search(text) {
        let (availability, _) =
            crate::web::availability(&augmentagent_channel_core::secret_loader::load_provider_key);
        return crate::web::command::run(
            text,
            &scope,
            &crate::web::pins::PinStore::new(crate::web::pins::config_path()),
            &availability,
        );
    }
    if is_loops(text) {
        return Some(augmentagent_approval_discord::handle_process_command(text, true).await);
    }
    None
}

fn is_help(text: &str) -> bool {
    matches!(text, "help" | "/help" | "!help" | "commands")
}

fn is_model(text: &str) -> bool {
    matches!(text.split_whitespace().next(), Some("/model" | "model"))
}

fn is_search(text: &str) -> bool {
    text.split_whitespace().next() == Some("/search")
}

fn is_loops(text: &str) -> bool {
    text == "!loops" || text.starts_with("!loops ")
}

/// `/model` for the thread. A thread bound to a native session refuses a
/// switch exactly as a bound Discord conversation does.
fn model(querier: &crate::WikiQuerier, thread_id: &str, scope: &str, text: &str) -> Option<String> {
    use augmentagent_channel_core::model_selection::{config_path, run_command, SelectionStore};
    if let Some(store) = querier.conversation_store.as_ref() {
        match store.surface_conversation(&web_conversation(thread_id)) {
            Ok(Some(binding)) => {
                if let Some(reply) = crate::native_model_switch_refusal(
                    &binding.provider,
                    &binding.native_session_id,
                    text,
                ) {
                    return Some(reply);
                }
            }
            Ok(None) => {}
            Err(_) => return Some("Model selection unavailable: conversation storage failed".into()),
        }
    }
    run_command(&SelectionStore::new(config_path()), scope, text, |profile| {
        crate::model_profile_ready(&querier.reasoner, profile)
    })
}

/// The commands this surface answers, described by the shared registry.
fn help() -> String {
    let mut lines = vec!["Commands in this thread:".to_string()];
    for (usage, name) in WEB_COMMANDS {
        let description = OWNER_COMMANDS
            .iter()
            .find(|command| command.name == *name)
            .map_or("", |command| command.description);
        lines.push(format!("• `{usage}` — {description}"));
    }
    lines.push(format!("• `{CRM_USAGE}` — Look up, list or tag your contacts."));
    lines.join("\n")
}

const CRM_USAGE: &str = "/crm [who <name> | drifting [days] | tag <name>: <tags> | stats]";
