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
CREATE TABLE IF NOT EXISTS trust_conversation_facts (
    platform     TEXT NOT NULL,
    conversation TEXT NOT NULL,
    fingerprint  TEXT NOT NULL,
    PRIMARY KEY (platform, conversation));
CREATE TABLE IF NOT EXISTS trusted_handles (
    handle        TEXT PRIMARY KEY,
    slug          TEXT NOT NULL,
    name          TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL);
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
    // Stage 2 — the sender a verdict is about, so "the owner replied to X"
    // and "X became trusted" upgrade X's messages without re-reading them.
    let trust_has_sender: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('message_trust') WHERE name = 'sender'")?
        .exists([])?;
    if !trust_has_sender {
        conn.execute("ALTER TABLE message_trust ADD COLUMN sender TEXT", [])?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_message_trust_sender ON message_trust(platform, sender);
         CREATE INDEX IF NOT EXISTS idx_message_trust_version ON message_trust(classifier_version);",
    )?;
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

/// One stored verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredVerdict {
    pub level: String,
    pub reasons: Vec<String>,
    pub sender: Option<String>,
    pub classifier_version: i64,
    pub decided_at_ms: i64,
}

/// An owner override (D15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustOverride {
    pub platform: String,
    pub subject_kind: String,
    pub subject: String,
    pub level: String,
    pub set_at_ms: i64,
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

    /// Write a verdict. A row with a higher classifier version wins; at the
    /// same version the newer decision wins, so a slow sweep cannot
    /// overwrite a fresher live classification.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_message_trust(
        &self,
        platform: &str,
        message_id: &str,
        sender: &str,
        level: &str,
        reasons: &[String],
        classifier_version: i64,
        now_ms: i64,
    ) -> StoreResult<()> {
        let reasons = serde_json::to_string(reasons).unwrap_or_else(|_| "[]".into());
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO message_trust(platform, message_id, sender, level, reasons, classifier_version, decided_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(platform, message_id) DO UPDATE SET
                     sender = excluded.sender, level = excluded.level, reasons = excluded.reasons,
                     classifier_version = excluded.classifier_version, decided_at_ms = excluded.decided_at_ms
                 WHERE excluded.classifier_version > message_trust.classifier_version
                    OR (excluded.classifier_version = message_trust.classifier_version
                        AND excluded.decided_at_ms >= message_trust.decided_at_ms)",
                params![platform, message_id, sender, level, reasons, classifier_version, now_ms],
            )
        })?;
        Ok(())
    }

    pub fn message_trust(&self, platform: &str, message_id: &str) -> StoreResult<Option<StoredVerdict>> {
        Ok(self.with_conn(|c| {
            c.query_row(
                "SELECT level, reasons, sender, classifier_version, decided_at_ms FROM message_trust
                 WHERE platform = ?1 AND message_id = ?2",
                params![platform, message_id],
                |r| {
                    let reasons: String = r.get(1)?;
                    Ok(StoredVerdict {
                        level: r.get(0)?,
                        reasons: serde_json::from_str(&reasons).unwrap_or_default(),
                        sender: r.get(2)?,
                        classifier_version: r.get(3)?,
                        decided_at_ms: r.get(4)?,
                    })
                },
            )
            .optional()
        })?)
    }

    /// Forward-only upgrade of a sender's verdicts (D4): rows at one of
    /// `from_levels` become `to`, gaining `reason`. Returns rows changed.
    pub fn upgrade_sender_trust(
        &self,
        platform: &str,
        sender: &str,
        from_levels: &[&str],
        to: &str,
        reason: &str,
        now_ms: i64,
    ) -> StoreResult<usize> {
        if from_levels.is_empty() {
            return Ok(0);
        }
        let marks = (0..from_levels.len()).map(|i| format!("?{}", i + 6)).collect::<Vec<_>>().join(",");
        let sql = format!(
            "UPDATE message_trust SET level = ?3,
                 reasons = json_insert(reasons, '$[#]', ?4), decided_at_ms = ?5
             WHERE platform = ?1 AND sender = ?2 AND level IN ({marks})
               AND NOT EXISTS (SELECT 1 FROM json_each(message_trust.reasons) WHERE value = ?4)"
        );
        let mut values: Vec<rusqlite::types::Value> =
            vec![platform.to_string().into(), sender.to_string().into(), to.to_string().into(), reason.to_string().into(), now_ms.into()];
        values.extend(from_levels.iter().map(|l| rusqlite::types::Value::from(l.to_string())));
        Ok(self.with_conn(|c| c.execute(&sql, rusqlite::params_from_iter(values)))?)
    }

    pub fn trust_override(&self, platform: &str, subject_kind: &str, subject: &str) -> StoreResult<Option<String>> {
        Ok(self.with_conn(|c| {
            c.query_row(
                "SELECT level FROM trust_override WHERE platform = ?1 AND subject_kind = ?2 AND subject = ?3",
                params![platform, subject_kind, subject],
                |r| r.get(0),
            )
            .optional()
        })?)
    }

    /// Set (`Some`) or remove (`None`) an override, logging old → new with
    /// `actor`, atomically.
    pub fn set_trust_override(
        &self,
        platform: &str,
        subject_kind: &str,
        subject: &str,
        level: Option<&str>,
        actor: &str,
        now_ms: i64,
    ) -> StoreResult<()> {
        self.with_conn(|c| {
            let tx = c.unchecked_transaction()?;
            let old: Option<String> = tx
                .query_row(
                    "SELECT level FROM trust_override WHERE platform = ?1 AND subject_kind = ?2 AND subject = ?3",
                    params![platform, subject_kind, subject],
                    |r| r.get(0),
                )
                .optional()?;
            match level {
                Some(level) => tx.execute(
                    "INSERT INTO trust_override(platform, subject_kind, subject, level, set_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(platform, subject_kind, subject) DO UPDATE SET level = excluded.level,
                         set_at_ms = excluded.set_at_ms",
                    params![platform, subject_kind, subject, level, now_ms],
                )?,
                None => tx.execute(
                    "DELETE FROM trust_override WHERE platform = ?1 AND subject_kind = ?2 AND subject = ?3",
                    params![platform, subject_kind, subject],
                )?,
            };
            tx.execute(
                "INSERT INTO trust_override_log(platform, subject_kind, subject, old_level, new_level, at_ms, actor)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![platform, subject_kind, subject, old, level, now_ms, actor],
            )?;
            tx.commit()
        })?;
        Ok(())
    }

    /// Replace the active trusted-contact snapshot. Returns the handles that
    /// were added (for D4 upgrades); unchanged sets write nothing.
    pub fn replace_trusted_handles(&self, rows: &[(String, String, String)], now_ms: i64) -> StoreResult<Vec<String>> {
        self.with_conn(|c| {
            let current: std::collections::BTreeMap<String, (String, String)> = {
                let mut st = c.prepare("SELECT handle, slug, name FROM trusted_handles")?;
                let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?))))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            let next: std::collections::BTreeMap<String, (String, String)> =
                rows.iter().map(|(h, s, n)| (h.clone(), (s.clone(), n.clone()))).collect();
            if current == next {
                return Ok(Vec::new());
            }
            let added: Vec<String> = next.keys().filter(|h| !current.contains_key(*h)).cloned().collect();
            let tx = c.unchecked_transaction()?;
            tx.execute("DELETE FROM trusted_handles", [])?;
            for (handle, (slug, name)) in &next {
                tx.execute(
                    "INSERT INTO trusted_handles(handle, slug, name, updated_at_ms) VALUES (?1, ?2, ?3, ?4)",
                    params![handle, slug, name, now_ms],
                )?;
            }
            tx.commit()?;
            Ok(added)
        })
        .map_err(Into::into)
    }

    /// Record a conversation's trust facts; true when they changed since the
    /// last call (D4: re-classify that conversation). The first sighting is
    /// not a change.
    pub fn swap_conversation_facts(&self, platform: &str, conversation: &str, fingerprint: &str) -> StoreResult<bool> {
        self.with_conn(|c| {
            let old: Option<String> = c
                .query_row(
                    "SELECT fingerprint FROM trust_conversation_facts WHERE platform = ?1 AND conversation = ?2",
                    params![platform, conversation],
                    |r| r.get(0),
                )
                .optional()?;
            if old.as_deref() == Some(fingerprint) {
                return Ok(false);
            }
            c.execute(
                "INSERT INTO trust_conversation_facts(platform, conversation, fingerprint) VALUES (?1, ?2, ?3)
                 ON CONFLICT(platform, conversation) DO UPDATE SET fingerprint = excluded.fingerprint",
                params![platform, conversation, fingerprint],
            )?;
            Ok(old.is_some())
        })
        .map_err(Into::into)
    }

    /// `(handle, slug, name)` of every active trusted contact handle.
    pub fn trusted_handles(&self) -> StoreResult<Vec<(String, String, String)>> {
        Ok(self.with_conn(|c| {
            let mut st = c.prepare("SELECT handle, slug, name FROM trusted_handles ORDER BY slug, handle")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect()
        })?)
    }

    /// Record a link's domain for a session, keeping the lowest rank seen
    /// (D12). `rank` orders levels: scam 0 … trusted 5.
    #[allow(clippy::too_many_arguments)]
    pub fn record_link_provenance(
        &self,
        session_id: &str,
        domain: &str,
        platform: &str,
        message_id: &str,
        level: &str,
        rank: i64,
        now_ms: i64,
    ) -> StoreResult<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO link_provenance(session_id, domain, platform, message_id, level, recorded_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(session_id, domain) DO UPDATE SET platform = excluded.platform,
                     message_id = excluded.message_id, level = excluded.level, recorded_at_ms = excluded.recorded_at_ms
                 WHERE ?7 < (CASE link_provenance.level WHEN 'scam' THEN 0 WHEN 'junk' THEN 1 WHEN 'unknown' THEN 2
                                 WHEN 'bulk' THEN 3 WHEN 'known' THEN 4 ELSE 5 END)",
                params![session_id, domain, platform, message_id, level, now_ms, rank],
            )
        })?;
        Ok(())
    }

    /// The lowest level a domain was seen at in a session.
    pub fn link_provenance_level(&self, session_id: &str, domain: &str) -> StoreResult<Option<String>> {
        Ok(self.with_conn(|c| {
            c.query_row(
                "SELECT level FROM link_provenance WHERE session_id = ?1 AND domain = ?2",
                params![session_id, domain],
                |r| r.get(0),
            )
            .optional()
        })?)
    }

    /// `(junk, scam)` messages decided since `since_ms`, for the digest line
    /// (D15). Counts only; no text leaves the store.
    pub fn quarantined_counts_since(&self, since_ms: i64) -> StoreResult<(i64, i64)> {
        Ok(self.with_conn(|c| {
            c.query_row(
                "SELECT COALESCE(SUM(level = 'junk'), 0), COALESCE(SUM(level = 'scam'), 0)
                 FROM message_trust WHERE decided_at_ms >= ?1",
                [since_ms],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })?)
    }

    /// Drop provenance older than `cutoff_ms` (D12: 90 days).
    pub fn prune_link_provenance(&self, cutoff_ms: i64) -> StoreResult<usize> {
        Ok(self.with_conn(|c| c.execute("DELETE FROM link_provenance WHERE recorded_at_ms < ?1", [cutoff_ms]))?)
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

    #[test]
    fn verdicts_keep_the_newer_version_then_the_newer_decision() {
        let (_d, s) = store();
        let r = |x: &str| vec![x.to_string()];
        s.upsert_message_trust("gmail", "m", "email:a@x", "unknown", &r("first_contact"), 1, 100).unwrap();
        s.upsert_message_trust("gmail", "m", "email:a@x", "known", &r("owner_replied"), 1, 50).unwrap();
        assert_eq!(s.message_trust("gmail", "m").unwrap().unwrap().level, "unknown", "older decision loses");
        s.upsert_message_trust("gmail", "m", "email:a@x", "bulk", &r("list_id"), 2, 10).unwrap();
        let v = s.message_trust("gmail", "m").unwrap().unwrap();
        assert_eq!((v.level.as_str(), v.classifier_version, v.reasons), ("bulk", 2, r("list_id")));
        s.upsert_message_trust("gmail", "m", "email:a@x", "junk", &r("gmail_spam"), 1, 999).unwrap();
        assert_eq!(s.message_trust("gmail", "m").unwrap().unwrap().level, "bulk", "older version never wins");
    }

    #[test]
    fn sender_upgrades_are_forward_only_and_idempotent() {
        let (_d, s) = store();
        for (id, level) in [("a", "unknown"), ("b", "bulk"), ("c", "scam"), ("d", "junk")] {
            s.upsert_message_trust("imessage", id, "phone:+1", level, &["x".into()], 1, 1).unwrap();
        }
        s.upsert_message_trust("imessage", "e", "phone:+2", "unknown", &["x".into()], 1, 1).unwrap();
        let n = s.upgrade_sender_trust("imessage", "phone:+1", &["unknown", "bulk"], "known", "owner_replied", 5).unwrap();
        assert_eq!(n, 2);
        let level = |id: &str| s.message_trust("imessage", id).unwrap().unwrap().level;
        assert_eq!((level("a"), level("b"), level("c"), level("d"), level("e")),
            ("known".into(), "known".into(), "scam".into(), "junk".into(), "unknown".into()));
        assert_eq!(s.message_trust("imessage", "a").unwrap().unwrap().reasons, vec!["x".to_string(), "owner_replied".into()]);
        assert_eq!(s.upgrade_sender_trust("imessage", "phone:+1", &["known"], "known", "owner_replied", 6).unwrap(), 0);
    }

    #[test]
    fn overrides_are_logged_and_removable() {
        let (_d, s) = store();
        s.set_trust_override("gmail", "sender", "email:a@x", Some("known"), "owner", 1).unwrap();
        assert_eq!(s.trust_override("gmail", "sender", "email:a@x").unwrap().as_deref(), Some("known"));
        s.set_trust_override("gmail", "sender", "email:a@x", None, "owner", 2).unwrap();
        assert_eq!(s.trust_override("gmail", "sender", "email:a@x").unwrap(), None);
        let log: Vec<(Option<String>, Option<String>)> = s.with_conn(|c| {
            let mut st = c.prepare("SELECT old_level, new_level FROM trust_override_log ORDER BY id")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect()
        }).unwrap();
        assert_eq!(log, vec![(None, Some("known".into())), (Some("known".into()), None)]);
        assert!(s.set_trust_override("gmail", "sender", "x", Some("trusted"), "owner", 3).is_err(), "only known/bulk/junk");
    }

    #[test]
    fn trusted_handles_report_additions_and_skip_unchanged_writes() {
        let (_d, s) = store();
        let row = |h: &str| (h.to_string(), "jane".to_string(), "Jane Doe".to_string());
        assert_eq!(s.replace_trusted_handles(&[row("phone:+1")], 1).unwrap(), vec!["phone:+1".to_string()]);
        assert!(s.replace_trusted_handles(&[row("phone:+1")], 2).unwrap().is_empty());
        assert_eq!(s.replace_trusted_handles(&[row("phone:+1"), row("email:j@x")], 3).unwrap(), vec!["email:j@x".to_string()]);
        assert_eq!(s.trusted_handles().unwrap().len(), 2);
        assert!(s.replace_trusted_handles(&[], 4).unwrap().is_empty());
        assert!(s.trusted_handles().unwrap().is_empty());
    }

    #[test]
    fn link_provenance_keeps_the_lowest_rank_per_domain() {
        let (_d, s) = store();
        s.record_link_provenance("sess", "evil.com", "gmail", "m1", "known", 4, 1).unwrap();
        s.record_link_provenance("sess", "evil.com", "imessage", "m2", "unknown", 2, 2).unwrap();
        s.record_link_provenance("sess", "evil.com", "gmail", "m3", "trusted", 5, 3).unwrap();
        assert_eq!(s.link_provenance_level("sess", "evil.com").unwrap().as_deref(), Some("unknown"));
        assert_eq!(s.link_provenance_level("other", "evil.com").unwrap(), None);
        assert_eq!(s.prune_link_provenance(10).unwrap(), 1);
    }
}

