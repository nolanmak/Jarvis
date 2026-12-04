//! #3237 — `!journal` and `/crm` typed in a Jarvis Dashboard thread:
//! answered before the model by the same code the Discord commands run.
//! The dashboard is owner-authenticated, so `/crm` replies with the owner
//! audience, as it does in the owner's private Discord channel.
use std::path::PathBuf;
use std::sync::Arc;

use augmentagent_approval_discord::{
    parse_journal_command, web_crm_reply, JournalCmd, JournalOps, JOURNAL_NOT_CONFIGURED,
    JOURNAL_USAGE,
};
use augmentagent_store::Store;

use crate::web_turn_runner::WebCommand;

/// Shown when `!journal done` finds nothing earlier in the thread.
pub const JOURNAL_NO_HISTORY: &str = "I couldn't read any recent conversation to compose from — \
     write the entry directly with `!journal <text>`.";

pub struct WebOwnerCommands {
    store: Arc<Store>,
    wiki_root: Option<PathBuf>,
    journal: Option<Arc<dyn JournalOps>>,
}

impl WebOwnerCommands {
    pub fn new(
        store: Arc<Store>,
        wiki_root: Option<PathBuf>,
        journal: Option<Arc<dyn JournalOps>>,
    ) -> Self {
        Self { store, wiki_root, journal }
    }

    async fn journal(&self, thread_id: &str, text: &str, cmd: JournalCmd) -> String {
        let ops = match (&self.journal, cmd) {
            (_, JournalCmd::Usage) => return JOURNAL_USAGE.to_string(),
            (None, _) => return JOURNAL_NOT_CONFIGURED.to_string(),
            (Some(ops), cmd) => (Arc::clone(ops), cmd),
        };
        match ops {
            (ops, JournalCmd::Text(entry)) => ops.save_text(None, &entry).await.unwrap_or_else(|e| e),
            (ops, JournalCmd::Done { title }) => {
                let history = self.history_before(thread_id, text);
                if history.trim().is_empty() {
                    return JOURNAL_NO_HISTORY.to_string();
                }
                ops.compose_and_save(&history, title).await.unwrap_or_else(|e| e)
            }
            (_, JournalCmd::Usage) => unreachable!("usage answered above"),
        }
    }

    /// The thread's history without the `!journal done` message itself,
    /// which is already stored as the newest owner message.
    fn history_before(&self, thread_id: &str, text: &str) -> String {
        let history = match self.store.web_fallback_history(thread_id, "") {
            Ok(history) => history,
            Err(error) => {
                tracing::warn!(thread_id, error = %error, "web journal: history unreadable");
                return String::new();
            }
        };
        let command = format!("Owner: {text}");
        match history.strip_suffix(&command) {
            Some(rest) => rest.strip_suffix('\n').unwrap_or(rest).to_string(),
            None => history,
        }
    }
}

#[async_trait::async_trait]
impl WebCommand for WebOwnerCommands {
    async fn reply(&self, thread_id: &str, text: &str) -> Option<String> {
        let trimmed = text.trim();
        if let Some(cmd) = parse_journal_command(trimmed) {
            return Some(self.journal(thread_id, text, cmd).await);
        }
        web_crm_reply(self.wiki_root.clone(), trimmed, chrono::Local::now().date_naive()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeJournal {
        calls: Mutex<Vec<(String, Option<String>, String)>>,
    }

    #[async_trait::async_trait]
    impl JournalOps for FakeJournal {
        async fn save_text(&self, title: Option<String>, text: &str) -> Result<String, String> {
            self.calls.lock().unwrap().push(("text".into(), title, text.into()));
            Ok("Saved.".into())
        }
        async fn compose_and_save(&self, history: &str, title: Option<String>) -> Result<String, String> {
            self.calls.lock().unwrap().push(("done".into(), title, history.into()));
            Ok("Composed.".into())
        }
    }

    fn store(dir: &tempfile::TempDir) -> Arc<Store> {
        Arc::new(Store::open(dir.path().join("s.db")).unwrap())
    }

    fn say(store: &Store, thread: &str, turn: &str, owner: &str, jarvis: Option<&str>) {
        store.web_submit_turn(thread, turn, owner).unwrap();
        if let Some(reply) = jarvis {
            store.web_start_turn(turn).unwrap();
            store
                .web_end_turn(turn, augmentagent_store::web_chat::WebTurnEnd::Done(reply))
                .unwrap();
        }
    }

    #[tokio::test]
    async fn journal_text_and_usage_and_unconfigured() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeJournal::default());
        let web = WebOwnerCommands::new(store(&dir), None, Some(fake.clone()));
        assert_eq!(web.reply("t", "!journal").await.as_deref(), Some(JOURNAL_USAGE));
        assert_eq!(web.reply("t", "!journal had a good day").await.as_deref(), Some("Saved."));
        assert_eq!(
            fake.calls.lock().unwrap().as_slice(),
            &[("text".to_string(), None, "had a good day".to_string())]
        );
        let bare = WebOwnerCommands::new(store(&dir), None, None);
        assert_eq!(bare.reply("t", "!journal hi").await.as_deref(), Some(JOURNAL_NOT_CONFIGURED));
        assert_eq!(bare.reply("t", "what's up").await, None);
        assert_eq!(bare.reply("t", "!journals").await, None);
    }

    #[tokio::test]
    async fn journal_done_composes_from_the_thread_without_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let thread = store.web_create_thread(Some("Day")).unwrap().id;
        say(&store, &thread, "turn-1", "climbed with Sam", Some("Nice."));
        say(&store, &thread, "turn-2", "!journal done Friday", None);
        let fake = Arc::new(FakeJournal::default());
        let web = WebOwnerCommands::new(Arc::clone(&store), None, Some(fake.clone()));
        assert_eq!(web.reply(&thread, "!journal done Friday").await.as_deref(), Some("Composed."));
        assert_eq!(
            fake.calls.lock().unwrap().as_slice(),
            &[(
                "done".to_string(),
                Some("Friday".to_string()),
                "Owner: climbed with Sam\nJarvis: Nice.".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn journal_done_on_an_empty_thread_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let thread = store.web_create_thread(None).unwrap().id;
        say(&store, &thread, "turn-1", "!journal done", None);
        let fake = Arc::new(FakeJournal::default());
        let web = WebOwnerCommands::new(store, None, Some(fake.clone()));
        assert_eq!(web.reply(&thread, "!journal done").await.as_deref(), Some(JOURNAL_NO_HISTORY));
        assert!(fake.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn crm_is_answered_from_the_wiki() {
        let dir = tempfile::tempdir().unwrap();
        let wiki = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(wiki.path().join("people")).unwrap();
        std::fs::write(
            wiki.path().join("people/jordan-fixture.md"),
            "---\nkind: person\ntags_user: [friend]\n---\n\n# Jordan Fixture\n",
        )
        .unwrap();
        let web = WebOwnerCommands::new(store(&dir), Some(wiki.path().to_path_buf()), None);
        let who = web.reply("t", "/crm who Jordan").await.unwrap();
        assert!(who.contains("Jordan Fixture"), "{who}");
        let usage = web.reply("t", "/crm").await.unwrap();
        assert!(usage.contains("/crm who"), "{usage}");
    }
}
