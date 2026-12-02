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
        for command in ["/model", "/search", "!loops", "help"] {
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

#[tokio::test]
async fn web_journal_usage_answers_without_a_model_call() {
    let Some(root) = isolated(
        "web_command_tests::web_journal_usage_answers_without_a_model_call",
        "WEB_COMMAND_JOURNAL_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    for (turn, text) in [("bare", "!journal"), ("help", "!journal help")] {
        assert_eq!(web.say(turn, text).await, augmentagent_approval_discord::JOURNAL_USAGE);
    }
    web.no_model_call();
}

/// Echoes what it was asked to save, so the test sees the history.
struct EchoJournal;

#[async_trait]
impl augmentagent_approval_discord::JournalOps for EchoJournal {
    async fn save_text(&self, _title: Option<String>, text: &str) -> Result<String, String> {
        Ok(format!("saved {text}"))
    }
    async fn compose_and_save(&self, history: &str, title: Option<String>) -> Result<String, String> {
        Ok(format!("composed {title:?} from {history}"))
    }
}

/// `!journal done` composes from the thread's own earlier messages.
#[tokio::test]
async fn web_journal_done_composes_from_the_thread_history() {
    let Some(root) = isolated(
        "web_command_tests::web_journal_done_composes_from_the_thread_history",
        "WEB_COMMAND_JOURNAL_DONE_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    let answer = web.say("first", "today I shipped the parser").await;
    web.store.web_submit_turn(&web.thread, "j", "!journal done Friday").unwrap();
    let cmd = augmentagent_approval_discord::parse_journal_command("!journal done Friday").unwrap();
    let reply = crate::web_commands::journal(Some(&EchoJournal as &dyn augmentagent_approval_discord::JournalOps), Some(web.store.as_ref()), &web.thread, "j", cmd).await;
    assert_eq!(
        reply,
        format!("composed Some(\"Friday\") from Owner: today I shipped the parser\nJarvis: {answer}")
    );
    let cmd = augmentagent_approval_discord::parse_journal_command("!journal a calm day").unwrap();
    let reply = crate::web_commands::journal(Some(&EchoJournal as &dyn augmentagent_approval_discord::JournalOps), Some(web.store.as_ref()), &web.thread, "j", cmd).await;
    assert_eq!(reply, "saved a calm day");
}

/// #2886 — a command turn cancelled while it was queued runs nothing: the
/// command is recognized, the `queued → running` claim fails, and so no
/// journal entry is saved and no yolo thread is opened, with no reply
/// recorded for the turn. A still-queued turn is claimed and answered.
#[tokio::test]
async fn web_command_cancelled_while_queued_runs_nothing() {
    let Some(root) = isolated(
        "web_command_tests::web_command_cancelled_while_queued_runs_nothing",
        "WEB_COMMAND_CANCELLED_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    for (turn, text) in [("journal", "!journal a calm day"), ("yolo", "/yolo")] {
        web.store.web_submit_turn(&web.thread, turn, text).unwrap();
        assert_eq!(
            web.store.web_cancel_queued_turn(turn).unwrap(),
            WebTurnStatus::Cancelled
        );
        let reply = crate::web_commands::run(&web.discord, &web.thread, turn, text).await;
        assert!(reply.is_none(), "{text} ran for a cancelled turn: {reply:?}");
        assert_eq!(
            web.store.web_turn(turn).unwrap().status,
            WebTurnStatus::Cancelled,
            "{text}"
        );
        let answer: Option<String> = web
            .store
            .with_conn(|c| {
                c.query_row(
                    "SELECT text FROM web_chat_messages WHERE turn_id = ?1 AND role = 'jarvis'",
                    [turn],
                    |r| r.get(0),
                )
                .optional()
            })
            .unwrap();
        assert!(answer.is_none(), "{text} was answered: {answer:?}");
    }
    assert_eq!(web.store.web_threads().unwrap().len(), 1, "a thread was opened");
    // The same path on a queued turn claims it and answers.
    web.store.web_submit_turn(&web.thread, "queued", "!journal").unwrap();
    assert_eq!(
        crate::web_commands::run(&web.discord, &web.thread, "queued", "!journal").await,
        Some(augmentagent_approval_discord::JOURNAL_USAGE.to_string())
    );
    assert_eq!(
        web.store.web_turn("queued").unwrap().status,
        WebTurnStatus::Running
    );
    web.no_model_call();
}

/// Autoship workflows are bound to the owner's verified Discord DM; a web
/// thread is refused with that reason and nothing reaches the model.
#[tokio::test]
async fn web_autoship_is_refused_without_a_model_call() {
    let Some(root) = isolated(
        "web_command_tests::web_autoship_is_refused_without_a_model_call",
        "WEB_COMMAND_AUTOSHIP_ROOT",
    ) else {
        return;
    };
    let web = web(&root);
    for (turn, text) in [
        ("status", "!autoship status"),
        ("pause", "!autoship pause"),
        ("pr", "!autoship https://github.com/example/repo/pull/1"),
    ] {
        let reply = web.say(turn, text).await;
        assert_eq!(reply, crate::web_commands::AUTOSHIP_DM_ONLY, "{text}");
    }
    web.no_model_call();
}

fn ready_facts() -> crate::yolo_command::Facts {
    crate::yolo_command::Facts {
        readiness: Ok(()),
        model: "unfiltered-test".into(),
        zdr_requested: true,
        shell: false,
        web: None,
        web_caveat: None,
    }
}

/// `/yolo` with yolo not ready names the cause, as on Discord, and opens
/// nothing.
#[tokio::test]
async fn web_yolo_not_ready_opens_nothing() {
    let Some(root) = isolated(
        "web_command_tests::web_yolo_not_ready_opens_nothing",
        "WEB_COMMAND_YOLO_OFF_ROOT",
    ) else {
        return;
    };
    std::env::remove_var("AUGMENTAGENT_MODEL_YOLO_ENABLED");
    let web = web(&root);
    let reply = web.say("yolo", "/yolo").await;
    assert_eq!(
        reply,
        format!("Yolo is not available: {}", augmentagent_channel_core::yolo::NotReady::Disabled.sentence())
    );
    assert_eq!(web.store.web_threads().unwrap().len(), 1);
    web.no_model_call();
}

/// A ready `/yolo` creates a new web thread bound to the unfiltered model
/// and replies with a link to it. Turns there take the yolo path (here it
/// reports yolo not ready) and never the normal model; only `/yolo` and
/// `/search` run there, as in a Discord yolo thread.
#[tokio::test]
async fn web_yolo_opens_a_bound_thread_and_links_it() {
    let Some(root) = isolated(
        "web_command_tests::web_yolo_opens_a_bound_thread_and_links_it",
        "WEB_COMMAND_YOLO_ON_ROOT",
    ) else {
        return;
    };
    std::env::remove_var("AUGMENTAGENT_MODEL_YOLO_ENABLED");
    let web = web(&root);
    let reply = crate::web_commands::yolo(&web.store, &web.thread, "/yolo", &ready_facts()).unwrap();
    let threads = web.store.web_threads().unwrap();
    assert_eq!(threads.len(), 2);
    let yolo = threads.iter().find(|t| t.id != web.thread).unwrap();
    assert!(web.store.web_is_yolo_thread(&yolo.id).unwrap());
    assert!(!web.store.web_is_yolo_thread(&web.thread).unwrap());
    assert!(reply.contains(&format!("(/?thread={})", yolo.id)), "{reply}");
    assert!(reply.contains("unfiltered model"), "{reply}");

    let in_yolo = Web { thread: yolo.id.clone(), ..web };
    let answer = in_yolo.say("turn", "tell me anything").await;
    let tag = in_yolo.discord.yolo_tag();
    assert_eq!(
        answer,
        format!("{tag}\nnot available: {}", augmentagent_channel_core::yolo::NotReady::Disabled.sentence())
    );
    assert_eq!(
        in_yolo.say("model", "/model list").await,
        augmentagent_approval_discord::owner_text::NOT_IN_YOLO_THREAD
    );
    assert_eq!(in_yolo.say("loops", "!loops").await, augmentagent_approval_discord::owner_text::NOT_IN_YOLO_THREAD);
    assert_eq!(in_yolo.say("off", "/yolo off").await, crate::yolo_command::ALWAYS_YOLO);
    assert_eq!(in_yolo.say("search", "/search list").await, in_yolo.discord_owner_text("/search list").await);
    in_yolo.no_model_call();
}
