//! #2874 — owner chat commands typed in a Jarvis Dashboard thread. Each is
//! answered by the same function Discord uses, written to the thread as the
//! turn's `jarvis` message, and recorded `done` without a model call. Each
//! test re-runs itself in a child process (see
//! `surface_conformance_tests::isolated`).

use super::*;
use crate::surface_conformance_tests::{isolated, querier};
use crate::web_turn_runner::WebTurnRunner;
use augmentagent_approval_discord::owner_text::{OwnerCommandCtx, OwnerCommandOutcome};
use augmentagent_approval_discord::QueryHandler;
use augmentagent_channel_core::model_selection::{config_path, SelectionStore};
use augmentagent_channel_core::providers::ProviderKind;
use augmentagent_channel_core::surface_conformance::RecordingNativeProvider;
use augmentagent_store::rusqlite::OptionalExtension;
use augmentagent_store::web_chat::WebTurnStatus;

struct Web {
    store: Arc<Store>,
    runner: Arc<WebTurnRunner>,
    discord: WikiQuerier,
    provider: Arc<RecordingNativeProvider>,
    thread: String,
}

fn web(root: &Path) -> Web {
    std::env::set_var(
        "AUGMENTAGENT_WEB_PROVIDERS_CONFIG",
        root.join("web-providers.json"),
    );
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let handler = querier(root, &provider);
    let store = handler.conversation_store.clone().unwrap();
    let runner = WebTurnRunner::new(
        Arc::clone(&store),
        Arc::new(handler),
        root.display().to_string(),
    );
    let thread = store.web_create_thread(None).unwrap().id;
    Web { store, runner, discord: querier(root, &provider), provider, thread }
}

impl Web {
    /// Submit `text` as a turn and return its reply once it is `done`.
    async fn say(&self, turn_id: &str, text: &str) -> String {
        self.runner.submit(&self.thread, turn_id, text).unwrap();
        for _ in 0..1000 {
            let turn = self.store.web_turn(turn_id).unwrap();
            if !matches!(turn.status, WebTurnStatus::Queued | WebTurnStatus::Running) {
                assert_eq!(turn.status, WebTurnStatus::Done, "{turn:?}");
                return self
                    .store
                    .with_conn(|c| {
                        c.query_row(
                            "SELECT text FROM web_chat_messages WHERE turn_id = ?1 AND role = 'jarvis'",
                            [turn_id],
                            |r| r.get(0),
                        )
                        .optional()
                    })
                    .unwrap()
                    .expect("done without a jarvis message");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("turn {turn_id} never finished");
    }

    fn no_model_call(&self) {
        assert!(self.provider.calls().is_empty(), "{:?}", self.provider.calls());
    }

    async fn discord_owner_text(&self, text: &str) -> String {
        let cx = OwnerCommandCtx {
            guild_id: None,
            channel_id: 123,
            message_id: 456,
            is_dm: true,
            is_query_channel: false,
            query_channel_id: None,
        };
        match self.discord.owner_text_command(cx, text).await {
            Some(OwnerCommandOutcome::Reply(reply)) => reply,
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn web_model_command_runs_in_the_thread_scope_without_a_model_call() {
    let Some(root) = isolated(
        "web_command_tests::web_model_command_runs_in_the_thread_scope_without_a_model_call",
        "WEB_COMMAND_MODEL_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    for (turn, text) in [("list", "/model list"), ("help", "/model"), ("bare", "model list")] {
        let discord = web.discord.model_command(123, text).await.unwrap();
        assert_eq!(web.say(turn, text).await, discord, "{text}");
    }
    let set = web.say("set", "/model set claude").await;
    assert!(set.contains("set to claude"), "{set}");
    let key = format!("web:{}", web.thread);
    let selection = SelectionStore::new(config_path());
    assert_eq!(selection.selected(Some(&key)).unwrap(), Some(ProviderKind::Claude));
    assert_eq!(selection.selected(Some("123")).unwrap(), None);
    let status = web.say("status", "/model status").await;
    assert!(status.starts_with("Model: claude (conversation)"), "{status}");
    let reset = web.say("reset", "/model reset").await;
    assert_eq!(reset, "Model selection reset for this conversation.");
    assert_eq!(selection.selected(Some(&key)).unwrap(), None);
    web.no_model_call();
}

#[tokio::test]
async fn web_search_command_matches_discord_without_a_model_call() {
    let Some(root) = isolated(
        "web_command_tests::web_search_command_matches_discord_without_a_model_call",
        "WEB_COMMAND_SEARCH_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    for (turn, text) in [
        ("list", "/search list"),
        ("status", "/search status"),
        ("auto", "/search provider auto"),
        ("reset", "/search reset"),
        ("bad", "/search nonsense"),
    ] {
        let discord = web.discord_owner_text(text).await;
        assert_eq!(web.say(turn, text).await, discord, "{text}");
    }
    web.no_model_call();
}

#[tokio::test]
async fn web_loops_command_matches_discord_without_a_model_call() {
    let Some(root) = isolated(
        "web_command_tests::web_loops_command_matches_discord_without_a_model_call",
        "WEB_COMMAND_LOOPS_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    // The dashboard is owner-authenticated, so the Discord allowlist guard
    // is satisfied; the unknown-subcommand reply is deterministic.
    let text = "!loops bogus";
    let discord = augmentagent_approval_discord::handle_process_command(text, true).await;
    assert_eq!(web.say("bogus", text).await, discord);
    let list = web.say("list", "!loops").await;
    assert!(!list.contains("disabled"), "{list}");
    web.no_model_call();
}

#[tokio::test]
async fn web_help_lists_the_web_commands_without_a_model_call() {
    let Some(root) = isolated(
        "web_command_tests::web_help_lists_the_web_commands_without_a_model_call",
        "WEB_COMMAND_HELP_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    for (turn, text) in [("help", "help"), ("slash", "/help"), ("sigil", "!help")] {
        let help = web.say(turn, text).await;
        for command in ["/model", "/search", "!loops", "!journal", "/crm", "help"] {
            assert!(help.contains(command), "{text}: {help}");
        }
    }
    web.no_model_call();
}

/// A turn cancelled while it is still queued must not run its command: the
/// selection `/model set` would have written stays unset.
#[tokio::test]
async fn web_command_cancelled_while_queued_never_runs() {
    let Some(root) = isolated(
        "web_command_tests::web_command_cancelled_while_queued_never_runs",
        "WEB_COMMAND_CANCEL_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    // Nothing is awaited between submit and cancel, so on this
    // current-thread runtime the spawned runner has not polled yet: the
    // turn is cancelled while queued.
    web.runner.submit(&web.thread, "set", "/model set claude").unwrap();
    assert_eq!(web.runner.cancel("set").unwrap(), WebTurnStatus::Cancelled);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(web.store.web_turn("set").unwrap().status, WebTurnStatus::Cancelled);
    let key = format!("web:{}", web.thread);
    assert_eq!(SelectionStore::new(config_path()).selected(Some(&key)).unwrap(), None);
    web.no_model_call();
}

#[tokio::test]
async fn web_ordinary_text_still_reaches_the_model() {
    let Some(root) = isolated(
        "web_command_tests::web_ordinary_text_still_reaches_the_model",
        "WEB_COMMAND_PLAIN_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    web.say("plain", "help me pick a model for search").await;
    assert_eq!(web.provider.calls().len(), 1);
}
