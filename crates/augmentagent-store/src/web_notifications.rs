//! #2873 — Jarvis Dashboard notifications inbox. Every owner notification the
//! daemon sends to Discord is also written here once; the dashboard reads the
//! table on its own read-only connection and acts through socket ops. A
//! keyed row (autoship progress, an owner alert) is updated in place. All
//! timestamps are epoch milliseconds.
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::{Store, StoreResult};

const MAX_BODY_CHARS: usize = 8_000;
const MAX_TITLE_CHARS: usize = 200;
pub const MAX_PAGE: i64 = 100;

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS web_notifications (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            dedupe_key TEXT UNIQUE,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            actions TEXT NOT NULL DEFAULT '[]',
            link TEXT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            changed_at INTEGER NOT NULL,
            read_at INTEGER NULL,
            acted_verb TEXT NULL,
            acted_summary TEXT NULL,
            acted_at INTEGER NULL);
        CREATE INDEX IF NOT EXISTS web_notifications_order ON web_notifications(updated_at, id);
        CREATE INDEX IF NOT EXISTS web_notifications_changed ON web_notifications(changed_at);",
    )
}

/// One button on a notification: `verb` is what `notifications.act` names,
/// `control` the existing handler's control id (`oa:ack:<id>`, `au:undo:<id>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebNotificationAction {
    pub verb: String,
    pub label: String,
    pub control: String,
}

impl WebNotificationAction {
    pub fn new(verb: &str, label: &str, control: &str) -> Self {
        Self {
            verb: verb.into(),
            label: label.into(),
            control: control.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewWebNotification<'a> {
    /// Rows with the same key are one notification, updated in place.
    pub key: Option<&'a str>,
    pub kind: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub actions: Vec<WebNotificationAction>,
    /// The Discord message, when there is one.
    pub link: Option<&'a str>,
    /// An update to a keyed row makes it unread again (a re-escalation);
    /// otherwise an update keeps its read state (a progress edit).
    pub reopen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebNotification {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub actions: Vec<WebNotificationAction>,
    pub link: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub changed_at: i64,
    pub read_at: Option<i64>,
    pub acted_verb: Option<String>,
    pub acted_summary: Option<String>,
    pub acted_at: Option<i64>,
}

impl WebNotification {
    pub fn action(&self, verb: &str) -> Option<&WebNotificationAction> {
        self.actions.iter().find(|a| a.verb == verb)
    }
}

const COLUMNS: &str = "id, kind, title, body, actions, link, created_at, updated_at, changed_at,
    read_at, acted_verb, acted_summary, acted_at";

fn row(r: &Row<'_>) -> rusqlite::Result<WebNotification> {
    let actions: String = r.get(4)?;
    Ok(WebNotification {
        id: r.get(0)?,
        kind: r.get(1)?,
        title: r.get(2)?,
        body: r.get(3)?,
        actions: serde_json::from_str(&actions).unwrap_or_default(),
        link: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
        changed_at: r.get(8)?,
        read_at: r.get(9)?,
        acted_verb: r.get(10)?,
        acted_summary: r.get(11)?,
        acted_at: r.get(12)?,
    })
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

impl Store {
    /// Write a notification, or update the row with the same key in place.
    /// Returns the row id.
    pub fn web_notify(&self, n: &NewWebNotification<'_>, now: i64) -> StoreResult<i64> {
        let actions = serde_json::to_string(&n.actions).unwrap_or_else(|_| "[]".into());
        let title = clip(n.title.trim(), MAX_TITLE_CHARS);
        let body = clip(n.body.trim(), MAX_BODY_CHARS);
        self.with_conn(|c| {
            c.query_row(
                "INSERT INTO web_notifications
                    (dedupe_key, kind, title, body, actions, link, created_at, updated_at, changed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7)
                 ON CONFLICT(dedupe_key) DO UPDATE SET
                    kind = excluded.kind, title = excluded.title, body = excluded.body,
                    actions = excluded.actions, link = COALESCE(excluded.link, link),
                    updated_at = excluded.updated_at, changed_at = excluded.changed_at,
                    read_at = CASE WHEN ?8 THEN NULL ELSE read_at END,
                    acted_verb = CASE WHEN ?8 THEN NULL ELSE acted_verb END,
                    acted_summary = CASE WHEN ?8 THEN NULL ELSE acted_summary END,
                    acted_at = CASE WHEN ?8 THEN NULL ELSE acted_at END
                 RETURNING id",
                params![n.key, n.kind, title, body, actions, n.link, now, n.reopen],
                |r| r.get(0),
            )
        })
    }

    /// Newest first (by last update), `limit` (at most [`MAX_PAGE`]) from `offset`.
    pub fn web_notifications(&self, limit: i64, offset: i64) -> StoreResult<Vec<WebNotification>> {
        let limit = limit.clamp(1, MAX_PAGE);
        self.with_conn(|c| {
            c.prepare(&format!(
                "SELECT {COLUMNS} FROM web_notifications
                 ORDER BY updated_at DESC, id DESC LIMIT ?1 OFFSET ?2"
            ))?
            .query_map(params![limit, offset.max(0)], row)?
            .collect()
        })
    }

    pub fn web_notification(&self, id: i64) -> StoreResult<Option<WebNotification>> {
        self.with_conn(|c| {
            c.query_row(
                &format!("SELECT {COLUMNS} FROM web_notifications WHERE id = ?1"),
                [id],
                row,
            )
            .optional()
        })
    }

    pub fn web_notifications_unread(&self) -> StoreResult<i64> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM web_notifications WHERE read_at IS NULL",
                [],
                |r| r.get(0),
            )
        })
    }

    /// Mark `ids` (or every unread row when `None`) read. Returns how many
    /// were unread.
    pub fn web_notifications_mark_read(&self, ids: Option<&[i64]>, now: i64) -> StoreResult<usize> {
        let ids = ids.map(|ids| serde_json::to_string(ids).unwrap_or_else(|_| "[]".into()));
        self.with_conn(|c| {
            c.execute(
                "UPDATE web_notifications SET read_at = ?1, changed_at = ?1
                 WHERE read_at IS NULL
                   AND (?2 IS NULL OR id IN (SELECT value FROM json_each(?2)))",
                params![now, ids],
            )
        })
    }

    /// Record that the owner acted on `id` from the dashboard (also marks it
    /// read). `false` when there is no such row.
    pub fn web_notification_acted(
        &self,
        id: i64,
        verb: &str,
        summary: &str,
        now: i64,
    ) -> StoreResult<bool> {
        let summary = clip(summary, 400);
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE web_notifications SET acted_verb = ?2, acted_summary = ?3, acted_at = ?4,
                    read_at = COALESCE(read_at, ?4), changed_at = ?4
                 WHERE id = ?1",
                params![id, verb, summary, now],
            )? == 1)
        })
    }
}
