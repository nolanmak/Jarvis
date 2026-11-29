//! `!journal` command parsing (#428).
//!
//! Kept as a pure function so the grammar is unit-testable without a
//! serenity harness; the event handler owns dispatch and I/O.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalCmd {
    /// `!journal` / `!journal help` — print usage.
    Usage,
    /// `!journal done [title]` — compose an entry from the recent
    /// conversation and save it.
    Done { title: Option<String> },
    /// `!journal <text>` — save the text verbatim as an entry.
    Text(String),
}

pub const JOURNAL_USAGE: &str = "\
**!journal** — save a ShadowNote journal entry\n\
`!journal <text>` — save the text as today's entry\n\
`!journal done [title]` — compose an entry from our recent conversation and save it\n\
Entries are encrypted like the app's own and show up in ShadowNote + the wiki.";

pub const JOURNAL_NOT_CONFIGURED: &str = "\
Journal write-back isn't configured on this box (SHADOWNOTE_* keys missing — see epic #425). \
Nothing was saved. Until it's set up, just reply normally and the regular wiki ingest will \
capture what you write.";

/// `None` = not a `!journal` command (word-bounded: `!journals` doesn't match).
pub fn parse_journal_command(text: &str) -> Option<JournalCmd> {
    let rest = text.strip_prefix("!journal")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let arg = rest.trim();
    Some(if arg.is_empty() || arg.eq_ignore_ascii_case("help") {
        JournalCmd::Usage
    } else if arg.eq_ignore_ascii_case("done") {
        JournalCmd::Done { title: None }
    } else if let Some((_, title)) = arg
        .split_once(char::is_whitespace)
        .filter(|(word, _)| word.eq_ignore_ascii_case("done"))
    {
        // The keyword is case-insensitive in every form: `DONE Friday` is a
        // titled done, not an entry whose text starts with "DONE".
        JournalCmd::Done {
            title: Some(title.trim().to_string()).filter(|t| !t.is_empty()),
        }
    } else {
        JournalCmd::Text(arg.to_string())
    })
}

/// `!journal done` with no readable conversation to compose from.
pub const JOURNAL_NO_HISTORY: &str = "I couldn't read any recent conversation to compose from — \
     write the entry directly with `!journal <text>`.";

/// #2874 — run a parsed `!journal` command and return the reply. Shared by
/// Discord and Jarvis Dashboard threads; each passes `ops` (`None` when
/// write-back is not configured) and how to read its own recent
/// conversation, which is read only for `done`.
pub async fn execute<F, Fut>(
    ops: Option<&dyn crate::JournalOps>,
    cmd: JournalCmd,
    history: F,
) -> String
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = String>,
{
    match (ops, cmd) {
        (_, JournalCmd::Usage) => JOURNAL_USAGE.to_string(),
        (None, _) => JOURNAL_NOT_CONFIGURED.to_string(),
        (Some(ops), JournalCmd::Text(text)) => ops
            .save_text(None, &text)
            .await
            .unwrap_or_else(|user_facing_err| user_facing_err),
        (Some(ops), JournalCmd::Done { title }) => {
            let history = history().await;
            if history.trim().is_empty() {
                JOURNAL_NO_HISTORY.to_string()
            } else {
                ops.compose_and_save(&history, title)
                    .await
                    .unwrap_or_else(|user_facing_err| user_facing_err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_and_help_are_usage() {
        assert_eq!(parse_journal_command("!journal"), Some(JournalCmd::Usage));
        assert_eq!(
            parse_journal_command("!journal help"),
            Some(JournalCmd::Usage)
        );
    }

    #[test]
    fn done_with_and_without_title() {
        assert_eq!(
            parse_journal_command("!journal done"),
            Some(JournalCmd::Done { title: None })
        );
        assert_eq!(
            parse_journal_command("!journal done Friday review"),
            Some(JournalCmd::Done {
                title: Some("Friday review".into())
            })
        );
        // Keyword case never matters (#438 codex review).
        assert_eq!(
            parse_journal_command("!journal DONE Friday"),
            Some(JournalCmd::Done {
                title: Some("Friday".into())
            })
        );
        assert_eq!(
            parse_journal_command("!journal Done\tweekly"),
            Some(JournalCmd::Done {
                title: Some("weekly".into())
            })
        );
        assert_eq!(
            parse_journal_command("!journal DONE"),
            Some(JournalCmd::Done { title: None })
        );
    }

    #[test]
    fn free_text_is_saved_verbatim() {
        assert_eq!(
            parse_journal_command("!journal today was calm and productive"),
            Some(JournalCmd::Text("today was calm and productive".into()))
        );
    }

    /// Records every call; answers with what it was asked to do.
    #[derive(Default)]
    struct FakeOps(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl crate::JournalOps for FakeOps {
        async fn save_text(&self, _title: Option<String>, text: &str) -> Result<String, String> {
            self.0.lock().unwrap().push(format!("text:{text}"));
            Ok(format!("saved {text}"))
        }
        async fn compose_and_save(&self, history: &str, title: Option<String>) -> Result<String, String> {
            self.0.lock().unwrap().push(format!("done:{history}:{title:?}"));
            Err(format!("compose failed for {history}"))
        }
    }

    async fn run(ops: Option<&FakeOps>, text: &str, history: &str) -> String {
        let ops = ops.map(|ops| ops as &dyn crate::JournalOps);
        let history = history.to_string();
        execute(ops, parse_journal_command(text).unwrap(), || async move { history }).await
    }

    /// #2874 — the one executor Discord and web threads share. The replies
    /// are the strings Discord has always posted.
    #[tokio::test]
    async fn execute_answers_every_journal_command() {
        let ops = FakeOps::default();
        assert_eq!(run(Some(&ops), "!journal", "h").await, JOURNAL_USAGE);
        assert_eq!(run(None, "!journal help", "h").await, JOURNAL_USAGE);
        assert_eq!(run(None, "!journal hi", "h").await, JOURNAL_NOT_CONFIGURED);
        assert_eq!(run(None, "!journal done", "h").await, JOURNAL_NOT_CONFIGURED);
        assert_eq!(run(Some(&ops), "!journal calm day", "h").await, "saved calm day");
        assert_eq!(
            run(Some(&ops), "!journal done", "  \n").await,
            "I couldn't read any recent conversation to compose from — write the entry directly with `!journal <text>`."
        );
        assert_eq!(run(Some(&ops), "!journal done Fri", "Owner: hi").await, "compose failed for Owner: hi");
        assert_eq!(
            *ops.0.lock().unwrap(),
            vec!["text:calm day".to_string(), "done:Owner: hi:Some(\"Fri\")".to_string()]
        );
    }

    #[test]
    fn word_boundary_and_non_commands() {
        assert_eq!(parse_journal_command("!journals list"), None);
        assert_eq!(parse_journal_command("journal me"), None);
        // "done" embedded in text is text, not the done command
        assert_eq!(
            parse_journal_command("!journal donezo day"),
            Some(JournalCmd::Text("donezo day".into()))
        );
    }
}
