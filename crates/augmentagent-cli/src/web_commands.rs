//! #2874 — owner chat commands typed in a Jarvis Dashboard thread.
//!
//! The web turn runner asks [`run`] (through
//! `QueryHandler::web_owner_command`) before any model call. Each command is
//! answered by the same function the Discord dispatcher calls, keyed by the
//! thread's conversation scope `web:<thread_id>`, so a reply reads exactly
//! as it does on Discord. The dashboard is owner-authenticated, which is
//! what Discord's owner allowlist guard stands for.
//!
//! Recognition comes first and runs nothing: a recognized command claims
//! the turn (`queued → running`) before it runs, so cancelling a queued
//! command turn leaves the command unrun and unanswered (#2886).

use augmentagent_approval_discord::owner_commands::OWNER_COMMANDS;
use augmentagent_approval_discord::{JournalCmd, JournalOps};
use augmentagent_store::web_chat::web_conversation;
use augmentagent_store::Store;

/// `!autoship` in a web thread. Autoship admission and every control are
/// bound to the owner's verified private Discord DM (the same guard that
/// keeps it out of guild channels), so a web thread changes nothing.
pub(crate) const AUTOSHIP_DM_ONLY: &str = "Autoship runs only in your private Discord DM with \
     Jarvis: its workflows are bound to that DM. Send the `!autoship` command there. Nothing was \
     queued or changed.";

/// The commands a web thread answers: what to type, and the shared owner
/// command registry entry that describes it.
const WEB_COMMANDS: &[(&str, &str)] = &[
    ("/model [list | status | set <claude|codex|qwen|glm> [scope:default] | reset [scope:default]]", "model"),
    ("/search [status | list | provider <id|auto> [scope:default] | fetch <id|auto> [scope:default] | reset [scope:default]]", "search"),
    ("!loops [stop <PID> [--force] | stop --all]", "processes"),
    ("!journal [<text> | done [title]]", "journal"),
    ("/yolo [status]", "yolo"),
    ("help", "help"),
];

/// Whether `text` is one of this surface's commands. Pure, so the turn
/// runner can ask it before any of it runs: a command may change state
/// (`/model set`, `/yolo`) or kill a process (`!loops stop`), so it must
/// not run for a turn that was cancelled while queued. Every command is
/// recognised by its first token, which is what [`run`] dispatches on, so
/// `run` answers whatever this accepts.
pub(crate) fn is_command(text: &str) -> bool {
    let text = text.trim();
    is_help(text)
        || is_model(text)
        || is_search(text)
        || is_loops(text)
        || is_yolo(text)
        || augmentagent_approval_discord::parse_journal_command(text).is_some()
        || augmentagent_approval_discord::autoship::recognizes(text)
}

/// The reply to an owner command typed in web thread `thread_id` as turn
/// `turn_id`. Called for text [`is_command`] accepted; it claims the turn
/// before it runs anything and answers `None` when that claim fails.
pub(crate) async fn run(
    querier: &crate::WikiQuerier,
    thread_id: &str,
    turn_id: &str,
    text: &str,
) -> Option<String> {
    let text = text.trim();
    let Some(store) = querier.conversation_store.as_deref() else {
        return None;
    };
    // #2219 — a yolo thread runs only `/yolo`, `/search` and yolo turns.
    let yolo_thread = match store.web_is_yolo_thread(thread_id) {
        Ok(yolo_thread) => yolo_thread,
        // Without the thread's mark nothing is run, command or not.
        Err(error) => {
            return claim(store, turn_id)
                .then(|| format!("Thread lookup failed ({error}); nothing was run."))
        }
    };
    if !recognizes(text, yolo_thread) || !claim(store, turn_id) {
        return None;
    }
    // Recognition is settled above, so every branch answers. A form the
    // dispatch leaves unanswered gets the command list rather than leaving
    // the claimed turn without a reply.
    Some(
        dispatch(querier, store, thread_id, turn_id, text, yolo_thread)
            .await
            .unwrap_or_else(help),
    )
}

/// The turn's `queued → running` claim, taken once the text is recognized
/// as a command and before the command runs, so a turn cancelled while it
/// was queued performs none of the command's side effects (#2886). False
/// means the turn is no longer queued and the command must not run; `run`
/// then answers nothing and the runner leaves the already terminal
/// (cancelled) row alone, with no model call.
fn claim(store: &Store, turn_id: &str) -> bool {
    matches!(store.web_start_turn(turn_id), Ok(true))
}

/// Whether `text` is a command this surface answers in this thread,
/// decided without running any of it. A yolo thread answers [`is_command`]
/// plus every other `/` or `!` word (#2219), refused there.
fn recognizes(text: &str, yolo_thread: bool) -> bool {
    let first = text.split_whitespace().next();
    if yolo_thread && first.is_some_and(|first| first.starts_with('/') || first.starts_with('!')) {
        return true;
    }
    is_command(text)
}

/// Run the command the turn has already been claimed for.
async fn dispatch(
    querier: &crate::WikiQuerier,
    store: &Store,
    thread_id: &str,
    turn_id: &str,
    text: &str,
    yolo_thread: bool,
) -> Option<String> {
    let scope = format!("web:{thread_id}");
    let first = text.split_whitespace().next();
    if first == Some("/yolo") {
        return yolo(store, thread_id, text, &crate::yolo_turn::facts());
    }
    if yolo_thread && first == Some("/search") {
        return search(text, &scope);
    }
    if yolo_thread {
        return Some(augmentagent_approval_discord::owner_text::NOT_IN_YOLO_THREAD.to_string());
    }
    if is_help(text) {
        return Some(help());
    }
    if is_model(text) {
        return model(querier, thread_id, &scope, text);
    }
    if is_search(text) {
        return search(text, &scope);
    }
    if is_loops(text) {
        return Some(augmentagent_approval_discord::handle_process_command(text, true).await);
    }
    if let Some(cmd) = augmentagent_approval_discord::parse_journal_command(text) {
        let ops = match cmd {
            JournalCmd::Usage => None,
            _ => crate::journal_ops_for_wiki(Some(querier.wiki_root.clone()), &querier.reasoner).await,
        };
        return Some(journal(ops.as_deref(), Some(store), thread_id, turn_id, cmd).await);
    }
    if augmentagent_approval_discord::autoship::recognizes(text) {
        return Some(AUTOSHIP_DM_ONLY.to_string());
    }
    None
}

/// `/search` for the thread scope.
fn search(text: &str, scope: &str) -> Option<String> {
    let (availability, _) =
        crate::web::availability(&augmentagent_channel_core::secret_loader::load_provider_key);
    crate::web::command::run(
        text,
        scope,
        &crate::web::pins::PinStore::new(crate::web::pins::config_path()),
        &availability,
    )
}

/// `/yolo` typed in web thread `thread_id`, decided by the same function as
/// on Discord. Every web thread can open one (it is the dashboard's query
/// channel); the new thread is linked from the reply.
pub(crate) fn yolo(
    store: &Store,
    thread_id: &str,
    text: &str,
    facts: &crate::yolo_command::Facts,
) -> Option<String> {
    use augmentagent_approval_discord::owner_text::{OwnerCommandCtx, OwnerCommandOutcome};
    use augmentagent_store::yolo_threads::ThreadMark;
    let mark = match store.web_is_yolo_thread(thread_id) {
        Ok(true) => ThreadMark::Yes,
        Ok(false) => ThreadMark::No,
        Err(_) => ThreadMark::Unknown,
    };
    let cx = OwnerCommandCtx {
        guild_id: None,
        channel_id: 0,
        message_id: 0,
        is_dm: false,
        is_query_channel: true,
        query_channel_id: None,
    };
    Some(match crate::yolo_command::run(text, &cx, mark, facts)? {
        OwnerCommandOutcome::Reply(reply) => reply,
        OwnerCommandOutcome::OpenYoloThread { intro } => match store.web_create_yolo_thread() {
            Ok(thread) => format!("Opened a yolo thread: [{}](/?thread={})\n{intro}", thread.title, thread.id),
            Err(error) => format!("Yolo thread not opened: {error}"),
        },
        _ => return None,
    })
}

/// `!journal` for turn `turn_id`: `done` composes from the thread's own
/// messages before this turn.
pub(crate) async fn journal(
    ops: Option<&dyn JournalOps>,
    store: Option<&Store>,
    thread_id: &str,
    turn_id: &str,
    cmd: JournalCmd,
) -> String {
    augmentagent_approval_discord::execute_journal_command(ops, cmd, || async move {
        store
            .and_then(|store| store.web_fallback_history(thread_id, turn_id).ok())
            .unwrap_or_default()
    })
    .await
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

fn is_yolo(text: &str) -> bool {
    text.split_whitespace().next() == Some("/yolo")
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
    lines.join("\n")
}
