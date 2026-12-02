//! #995 — `augmentagent uploads list|fetch`: files the owner sent Jarvis on
//! Discord or the Jarvis Dashboard, archived to S3 and indexed by the daemon
//! (`augmentagent_approval_discord::owner_images`). `list` reads the index;
//! `fetch` downloads one archived file into the ask session's own directory,
//! the one `/tmp` place the agent's Read admits, like `imessage fetch-attachment`.

use std::path::PathBuf;

use anyhow::Result;
use augmentagent_approval_discord::owner_images::{read_records, UploadRecord};
use chrono::TimeZone;
use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub enum Op {
    /// List archived owner files, newest first.
    List {
        /// Only this conversation: a Discord channel id or `web:<thread id>`.
        #[arg(long)]
        conversation: Option<String>,
        /// Only `discord` or `web`.
        #[arg(long)]
        surface: Option<String>,
        /// Only files whose name contains this text (case ignored).
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Download one archived file by its `s3://…/owner-uploads/…` URI into the
    /// ask session's `/tmp/aa-imsg/<session>/` and print the path.
    Fetch { s3_uri: String },
}

/// The index the daemon appends to: `<state dir>/owner-uploads.jsonl`.
pub fn index_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    augmentagent_channel_core::state_dir::state_dir_or(&home).join("owner-uploads.jsonl")
}

/// The records `list` prints: newest first, filtered, at most `limit`.
pub fn select(
    records: Vec<UploadRecord>,
    conversation: Option<&str>,
    surface: Option<&str>,
    query: Option<&str>,
    limit: usize,
) -> Vec<UploadRecord> {
    let query = query.map(str::to_lowercase);
    records
        .into_iter()
        .rev()
        .filter(|r| conversation.is_none_or(|c| r.conversation == c))
        .filter(|r| surface.is_none_or(|s| r.surface == s))
        .filter(|r| query.as_deref().is_none_or(|q| r.name.to_lowercase().contains(q)))
        .take(limit)
        .collect()
}

fn line(r: &UploadRecord) -> String {
    let when = chrono::Utc
        .timestamp_millis_opt(r.at)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default();
    let kind = serde_json::to_value(r.kind).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
    format!(
        "{when}  {}  {kind}  {:?}  {}  {}",
        r.conversation,
        r.name,
        augmentagent_docs::inbound::format_size(r.size),
        r.uri
    )
}

pub async fn run(op: Op) -> Result<()> {
    match op {
        Op::List { conversation, surface, query, limit } => {
            let found = select(
                read_records(&index_path()),
                conversation.as_deref(),
                surface.as_deref(),
                query.as_deref(),
                limit,
            );
            if found.is_empty() {
                println!("no archived owner files match");
            }
            for r in &found {
                println!("{}", line(r));
            }
            Ok(())
        }
        Op::Fetch { s3_uri } => {
            let source = augmentagent_channel_journal::s3::AttachmentSource::from_owner_upload_env()?;
            crate::run_fetch_attachment(source, &s3_uri).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_approval_discord::owner_images::FileKind;

    fn rec(at: i64, conversation: &str, surface: &str, name: &str) -> UploadRecord {
        UploadRecord {
            at,
            surface: surface.into(),
            conversation: conversation.into(),
            turn: "1".into(),
            kind: FileKind::Document,
            name: name.into(),
            size: 2048,
            uri: format!("s3://b/owner-uploads/{surface}/2026-11-29/1-document-00-{name}"),
        }
    }

    #[test]
    fn list_is_newest_first_and_filters() {
        let all = vec![
            rec(1, "web:t1", "web", "Deck.pdf"),
            rec(2, "123", "discord", "notes.md"),
            rec(3, "web:t1", "web", "deck-v2.pdf"),
        ];
        let names = |v: Vec<UploadRecord>| v.into_iter().map(|r| r.name).collect::<Vec<_>>();
        assert_eq!(names(select(all.clone(), None, None, None, 20)), ["deck-v2.pdf", "notes.md", "Deck.pdf"]);
        assert_eq!(names(select(all.clone(), Some("web:t1"), None, Some("DECK"), 20)), ["deck-v2.pdf", "Deck.pdf"]);
        assert_eq!(names(select(all.clone(), None, Some("discord"), None, 20)), ["notes.md"]);
        assert_eq!(names(select(all, None, None, None, 1)), ["deck-v2.pdf"]);
    }

    #[test]
    fn a_line_shows_when_where_what_and_the_uri() {
        let l = line(&rec(1_764_400_000_000, "web:t1", "web", "deck.pdf"));
        assert!(l.starts_with("2025-11-29 "), "{l}");
        assert!(l.contains("web:t1  document  \"deck.pdf\"  2 KB  s3://b/owner-uploads/web/"), "{l}");
    }
}
