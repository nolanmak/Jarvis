//! Inbound trust, stage 1 (docs/INBOUND-TRUST.md, D2 and D5): the tables the
//! classifier and gate read, and the signals recorded at ingest.
//!
//! Stage 1 only records. Nothing here classifies a message or changes what a
//! model sees; later stages read these tables.
//!
//! - `email_labels`: Gmail `labelIds` per fetched message (categories, SPAM).
//! - `email_sender_auth.dmarc_result` / `arc_result`: the raw `dmarc=` and
//!   `arc=` results from Google's own `Authentication-Results` header, so a
//!   real DMARC `fail` can be told apart from `none` (the existing
//!   `dmarc_pass` flag cannot), and forwarded mail (ARC pass) exempted.
//! - `owner_sent_recipients`: handles the owner has written to, with no
//!   content, for the `owner_replied` rule.
//! - `message_trust`, `trust_override`, `trust_override_log`,
//!   `link_provenance`: created now so later stages need no migration.

use rusqlite::{params, Connection, OptionalExtension};

use crate::{Store, StoreResult};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS email_labels (
    message_id     TEXT PRIMARY KEY,
    labels         TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS owner_sent_recipients (
    platform TEXT NOT NULL,
    handle   TEXT NOT NULL,
    first_ms INTEGER NOT NULL,
    last_ms  INTEGER NOT NULL,
    count    INTEGER NOT NULL,
    PRIMARY KEY (platform, handle));
CREATE TABLE IF NOT EXISTS message_trust (
    platform           TEXT NOT NULL,
    message_id         TEXT NOT NULL,
    level              TEXT NOT NULL CHECK (level IN ('trusted','known','bulk','unknown','junk','scam')),
    reasons            TEXT NOT NULL,
    classifier_version INTEGER NOT NULL,
    decided_at_ms      INTEGER NOT NULL,
    PRIMARY KEY (platform, message_id));
CREATE TABLE IF NOT EXISTS trust_override (
    platform     TEXT NOT NULL,
    subject_kind TEXT NOT NULL CHECK (subject_kind IN ('sender','message')),
    subject      TEXT NOT NULL,
    level        TEXT NOT NULL CHECK (level IN ('known','bulk','junk')),
    set_at_ms    INTEGER NOT NULL,
    PRIMARY KEY (platform, subject_kind, subject));
CREATE TABLE IF NOT EXISTS trust_override_log (
    id           INTEGER PRIMARY KEY,
    platform     TEXT NOT NULL,
    subject_kind TEXT NOT NULL,
    subject      TEXT NOT NULL,
    old_level    TEXT,
    new_level    TEXT,
    at_ms        INTEGER NOT NULL,
    actor        TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS link_provenance (
    session_id     TEXT NOT NULL,
    domain         TEXT NOT NULL,
    platform       TEXT NOT NULL,
    message_id     TEXT NOT NULL,
    level          TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    PRIMARY KEY (session_id, domain));
";

/// Runs after `autonomy::migrate`, which creates `email_sender_auth`.
pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    let has = |column: &str| -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare("SELECT 1 FROM pragma_table_info('email_sender_auth') WHERE name = ?1")?;
        stmt.exists([column])
    };
    for column in ["dmarc_result", "arc_result"] {
        if !has(column)? {
            conn.execute(&format!("ALTER TABLE email_sender_auth ADD COLUMN {column} TEXT"), [])?;
        }
    }
    Ok(())
}

/// Whether an owner message counts toward `owner_replied` (spec Appendix A,
/// R6): not a single word, and not an opt-out or "who is this" reply, so
/// answering a spammer once does not make them known.
pub fn qualifying_owner_message(body: &str) -> bool {
    let text = body.trim();
    if text.split_whitespace().count() < 2 {
        return false;
    }
    let normalized: String = text
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    !matches!(normalized.as_str(), "stop" | "unsubscribe" | "who is this" | "wrong number")
}

/// A handle the owner has written to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerSentRecipient {
    pub first_ms: i64,
    pub last_ms: i64,
    pub count: i64,
}

impl Store {
    /// Gmail `labelIds` for a fetched message; the latest fetch wins.
    pub fn record_email_labels(&self, message_id: &str, labels: &[String], now_ms: i64) -> StoreResult<()> {
        let json = serde_json::to_string(labels).unwrap_or_else(|_| "[]".into());
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO email_labels(message_id, labels, recorded_at_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(message_id) DO UPDATE SET labels = excluded.labels,
                     recorded_at_ms = excluded.recorded_at_ms",
                params![message_id, json, now_ms],
            )
        })?;
        Ok(())
    }

    /// The recorded labels, or `None` when the message was never fetched with them.
    pub fn email_labels(&self, message_id: &str) -> StoreResult<Option<Vec<String>>> {
        let raw: Option<String> = self.with_conn(|c| {
            c.query_row("SELECT labels FROM email_labels WHERE message_id = ?1", [message_id], |r| r.get(0))
                .optional()
        })?;
        Ok(raw.map(|r| serde_json::from_str(&r).unwrap_or_default()))
    }

    /// The raw `dmarc=` / `arc=` results beside an existing sender-auth row.
    /// A message with no Google verdict has no row, and gets none here.
    pub fn record_email_auth_results(
        &self,
        message_id: &str,
        dmarc: Option<&str>,
        arc: Option<&str>,
    ) -> StoreResult<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE email_sender_auth SET dmarc_result = ?2, arc_result = ?3 WHERE message_id = ?1",
                params![message_id, dmarc, arc],
            )
        })?;
        Ok(())
    }

    /// `(dmarc_result, arc_result)` when a sender-auth row exists.
    pub fn email_auth_results(&self, message_id: &str) -> StoreResult<Option<(Option<String>, Option<String>)>> {
        Ok(self.with_conn(|c| {
            c.query_row(
                "SELECT dmarc_result, arc_result FROM email_sender_auth WHERE message_id = ?1",
                [message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })?)
    }

    /// Record that the owner wrote to `handle` at `at_ms`. Re-recording the
    /// same message (same or older time) does not count twice.
    pub fn record_owner_sent(&self, platform: &str, handle: &str, at_ms: i64) -> StoreResult<()> {
        let handle = handle.trim();
        if handle.is_empty() {
            return Ok(());
        }
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO owner_sent_recipients(platform, handle, first_ms, last_ms, count)
                 VALUES (?1, ?2, ?3, ?3, 1)
                 ON CONFLICT(platform, handle) DO UPDATE SET
                     first_ms = min(first_ms, excluded.first_ms),
                     count    = count + (excluded.last_ms > last_ms),
                     last_ms  = max(last_ms, excluded.last_ms)",
                params![platform, handle, at_ms],
            )
        })?;
        Ok(())
    }

    pub fn owner_sent_recipient(&self, platform: &str, handle: &str) -> StoreResult<Option<OwnerSentRecipient>> {
        Ok(self.with_conn(|c| {
            c.query_row(
                "SELECT first_ms, last_ms, count FROM owner_sent_recipients WHERE platform = ?1 AND handle = ?2",
                params![platform, handle.trim()],
                |r| Ok(OwnerSentRecipient { first_ms: r.get(0)?, last_ms: r.get(1)?, count: r.get(2)? }),
            )
            .optional()
        })?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn stage_one_tables_and_columns_exist_after_open() {
        let (_d, s) = store();
        for t in ["email_labels", "owner_sent_recipients", "message_trust", "trust_override",
                  "trust_override_log", "link_provenance"] {
            let n: i64 = s.with_conn(|c| c.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1", [t], |r| r.get(0))).unwrap();
            assert_eq!(n, 1, "{t}");
        }
        let cols: Vec<String> = s.with_conn(|c| {
            let mut st = c.prepare("SELECT name FROM pragma_table_info('email_sender_auth')")?;
            let rows = st.query_map([], |r| r.get(0))?;
            rows.collect()
        }).unwrap();
        assert!(cols.contains(&"dmarc_result".to_string()) && cols.contains(&"arc_result".to_string()));
    }

    #[test]
    fn reopening_an_existing_database_keeps_the_migration_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        drop(Store::open(&path).unwrap());
        let s = Store::open(&path).unwrap();
        s.record_email_labels("m", &["INBOX".into()], 1).unwrap();
        assert_eq!(s.email_labels("m").unwrap(), Some(vec!["INBOX".to_string()]));
    }

    #[test]
    fn auth_results_attach_only_to_an_existing_verdict() {
        let (_d, s) = store();
        s.record_email_auth_results("none", Some("fail"), None).unwrap();
        assert_eq!(s.email_auth_results("none").unwrap(), None, "no verdict row, nothing invented");
        s.record_email_sender_auth("m", crate::autonomy::SenderAuth { dmarc_pass: false, dkim_aligned: false }, 1).unwrap();
        s.record_email_auth_results("m", Some("fail"), Some("pass")).unwrap();
        assert_eq!(s.email_auth_results("m").unwrap(), Some((Some("fail".into()), Some("pass".into()))));
    }

    #[test]
    fn owner_sent_counts_each_newer_message_once() {
        let (_d, s) = store();
        s.record_owner_sent("gmail", "jane@example.com", 100).unwrap();
        s.record_owner_sent("gmail", "jane@example.com", 100).unwrap(); // same message again
        s.record_owner_sent("gmail", "jane@example.com", 50).unwrap(); // an older one seen late
        s.record_owner_sent("gmail", "jane@example.com", 200).unwrap();
        assert_eq!(
            s.owner_sent_recipient("gmail", "jane@example.com").unwrap(),
            Some(OwnerSentRecipient { first_ms: 50, last_ms: 200, count: 2 })
        );
        s.record_owner_sent("gmail", "   ", 1).unwrap();
        assert_eq!(s.owner_sent_recipient("gmail", "").unwrap(), None);
    }

    #[test]
    fn brush_off_replies_do_not_qualify() {
        for no in ["ok", "STOP", "Stop.", "who is this?", "Who is this", "wrong number", "unsubscribe", "  "] {
            assert!(!qualifying_owner_message(no), "{no:?}");
        }
        for yes in ["sounds good, see you then", "running late", "stop by later?"] {
            assert!(qualifying_owner_message(yes), "{yes:?}");
        }
    }
}

