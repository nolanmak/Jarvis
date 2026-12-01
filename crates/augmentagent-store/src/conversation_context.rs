//! Read-only, source-preserving conversation windows for drafting (#1691).
//! This layer selects stored messages; it neither decides relevance nor sends.

use crate::{
    rusqlite::{params, OptionalExtension},
    Email, Store, StoreResult,
};
use serde::{Deserialize, Serialize};

use chrono::{DateTime, NaiveDate, NaiveDateTime};

/// Common timestamp formats shared with message indexing.
pub fn parse_source_timestamp_ms(raw: &str) -> Option<i64> {
    let r = raw.trim();
    if r.is_empty() {
        return None;
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(r) {
        return Some(t.timestamp_millis());
    }
    if let Ok(t) = DateTime::parse_from_rfc2822(r) {
        return Some(t.timestamp_millis());
    }
    if let Ok(t) = NaiveDateTime::parse_from_str(r, "%Y-%m-%d %H:%M:%S") {
        return Some(t.and_utc().timestamp_millis());
    }
    if let Ok(d) = NaiveDate::parse_from_str(r, "%Y-%m-%d") {
        return d
            .and_hms_opt(12, 0, 0)
            .map(|t| t.and_utc().timestamp_millis());
    }
    r.parse::<i64>().ok().filter(|n| *n > 1_000_000_000_000)
}

pub fn conversation_timestamp_ms(platform: &str, raw: &str) -> Option<i64> {
    parse_source_timestamp_ms(raw).or_else(|| {
        matches!(platform, "slack" | "telegram")
            .then(|| crate::slack_ingest::ts_to_ms(raw.trim()))
            .flatten()
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationMessage {
    pub message_id: String,
    pub platform: String,
    pub account_id: Option<String>,
    pub thread_id: String,
    pub sender: String,
    pub subject: String,
    pub body: String,
    pub timestamp: Option<String>,
    pub timestamp_ms: i64,
    /// Set only by [`Store::unanswered_inbound_tail`]: this message belongs to
    /// the run that still owes a reply (#2176). A plain window read says
    /// nothing about it and leaves it false.
    #[serde(default)]
    pub awaiting_reply: bool,
}

/// Account is an exact scope: None means legacy rows with no account, not all
/// accounts. Callers must not broaden a failed lookup to another account.
pub struct ConversationScope<'a> {
    pub platform: &'a str,
    pub account_id: Option<&'a str>,
    pub thread_id: &'a str,
}

fn register_timestamp_fn(conn: &crate::rusqlite::Connection) -> crate::rusqlite::Result<()> {
    conn.create_scalar_function(
        "aa_context_timestamp_ms",
        2,
        crate::rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | crate::rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            // NULL platform: an action whose source row is missing.
            let platform: Option<String> = ctx.get(0)?;
            let raw: Option<String> = ctx.get(1)?;
            Ok(raw
                .as_deref()
                .and_then(|raw| conversation_timestamp_ms(platform.as_deref().unwrap_or(""), raw)))
        },
    )
}

/// The conversation an approval card answers (#3106), read without the
/// owner-decision guard: a read never acts on the action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionConversation {
    pub action_id: String,
    pub status: String,
    pub trigger_message_id: String,
    /// `None` when the action has no ingested source row (rare orphans).
    pub platform: Option<String>,
    pub account_id: Option<String>,
    pub thread_id: Option<String>,
    pub trigger_kind: Option<String>,
    pub trigger_ts_ms: Option<i64>,
    pub counterpart: String,
    pub subject: String,
    pub original_body: Option<String>,
    pub draft_body: Option<String>,
}

impl ActionConversation {
    /// A compose card starts a conversation; it answers nothing.
    pub fn is_compose(&self) -> bool {
        self.trigger_kind.as_deref() == Some("compose")
    }

    pub fn scope(&self) -> Option<ConversationScope<'_>> {
        Some(ConversationScope {
            platform: self.platform.as_deref()?,
            account_id: self.account_id.as_deref(),
            thread_id: self.thread_id.as_deref().filter(|t| !t.is_empty())?,
        })
    }
}

/// One message of the conversation view, tagged with who sent it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewMessage {
    pub message_id: String,
    pub sender: String,
    pub body: String,
    pub timestamp_ms: i64,
    pub from_me: bool,
    #[serde(default)]
    pub is_trigger: bool,
}

impl Store {
    /// Resolve an approval to its exact conversation scope (#3106).
    pub fn action_conversation(&self, action_id: &str) -> StoreResult<Option<ActionConversation>> {
        self.with_conn(|conn| {
            register_timestamp_fn(conn)?;
            conn.query_row(
                "SELECT a.id, a.status, a.messageId, e.platform, e.accountEntityId,
                        COALESCE(NULLIF(a.threadId, ''), e.threadId), e.kind,
                        COALESCE(aa_context_timestamp_ms(e.platform, e.receivedAt), e.firstSeenAt),
                        a.fromEmail, a.subject, a.originalBody, a.draftBody
                 FROM actions a LEFT JOIN emails e ON a.messageId = e.messageId
                 WHERE a.id = ?1",
                [action_id],
                |r| {
                    Ok(ActionConversation {
                        action_id: r.get(0)?,
                        status: r.get(1)?,
                        trigger_message_id: r.get(2)?,
                        platform: r.get(3)?,
                        account_id: r.get(4)?,
                        thread_id: r.get(5)?,
                        trigger_kind: r.get(6)?,
                        trigger_ts_ms: r.get(7)?,
                        counterpart: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                        subject: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                        original_body: r.get(10)?,
                        draft_body: r.get(11)?,
                    })
                },
            )
            .optional()
        })
    }

    /// Stored messages of one exact conversation strictly before `before_ms`
    /// (newest `limit`, returned oldest first), sender-tagged: an ingested
    /// row is the owner's when `message_index` says so; a reply Jarvis sent
    /// on this thread (a sent action) is the owner's too.
    pub fn conversation_view_stored(
        &self,
        scope: &ConversationScope<'_>,
        before_ms: i64,
        limit: usize,
    ) -> StoreResult<Vec<ViewMessage>> {
        let limit = limit.min(200) as i64;
        self.with_conn(|conn| {
            register_timestamp_fn(conn)?;
            let mut stmt = conn.prepare(
                "SELECT id, sender, body, ts, from_me FROM (
                   SELECT e.messageId AS id, e.fromEmail AS sender, COALESCE(e.body, '') AS body,
                          COALESCE(aa_context_timestamp_ms(e.platform, e.receivedAt), e.firstSeenAt, 0) AS ts,
                          COALESCE((SELECT mi.from_me FROM message_index mi WHERE mi.message_id = e.messageId), 0)
                            OR EXISTS (SELECT 1 FROM self_sent_messages s WHERE s.message_id = e.messageId) AS from_me
                   FROM emails e
                   WHERE e.platform = ?1 AND e.accountEntityId IS ?2 AND e.threadId = ?3
                     AND e.kind != 'compose'
                   UNION ALL
                   SELECT 'action:' || a.id, '', a.draftBody, a.updatedAt, 1
                   FROM actions a JOIN emails e ON a.messageId = e.messageId
                   WHERE e.platform = ?1 AND e.accountEntityId IS ?2
                     AND COALESCE(NULLIF(a.threadId, ''), e.threadId) = ?3
                     AND a.status = 'sent' AND COALESCE(a.draftBody, '') != ''
                 ) WHERE ts < ?4 ORDER BY ts DESC, id DESC LIMIT ?5",
            )?;
            let mut rows = stmt
                .query_map(
                    params![scope.platform, scope.account_id, scope.thread_id, before_ms, limit],
                    |r| {
                        Ok(ViewMessage {
                            message_id: r.get(0)?,
                            sender: r.get(1)?,
                            body: r.get(2)?,
                            timestamp_ms: r.get(3)?,
                            from_me: r.get::<_, i64>(4)? != 0,
                            is_trigger: false,
                        })
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            rows.reverse();
            Ok(rows)
        })
    }

    /// Read an exact source for owner-requested context preparation. Restore
    /// persisted envelope/attachment metadata when available.
    pub fn context_source(&self, message_id: &str) -> StoreResult<Option<Email>> {
        let mut source = self.with_conn(|c| c.query_row(
            "SELECT messageId,threadId,fromEmail,subject,COALESCE(body,''),COALESCE(receivedAt,''),accountEntityId,platform,kind FROM emails WHERE messageId=?1",
            [message_id], |r| Ok(Email {
                message_id:r.get(0)?,thread_id:r.get(1)?,from:r.get(2)?,subject:r.get(3)?,body:r.get(4)?,
                date:r.get(5)?,account_entity_id:r.get(6)?,platform:r.get(7)?,kind:r.get(8)?,
                to:String::new(),cc:String::new(),attachments:Vec::new(),
            })).optional())?;
        if let Some(email) = source.as_mut() {
            if let Some((to, cc, attachments)) = self.email_retry_guard_context(message_id)? {
                email.to = to;
                email.cc = cc;
                email.attachments = attachments;
            }
            if let Some(recipients) = self.email_recipients(message_id)? {
                email.to = recipients.to.join(", ");
                email.cc = recipients.cc.join(", ");
            }
        }
        Ok(source)
    }

    /// Latest real messages at or before a trigger, returned oldest first.
    /// Synthetic compose rows are intentions, even when their action is sent;
    /// the transport's ingested message is the authoritative history record.
    pub fn conversation_window(
        &self,
        scope: &ConversationScope<'_>,
        at_ms: i64,
        limit: usize,
    ) -> StoreResult<Vec<ConversationMessage>> {
        self.with_conn(|conn| {
            register_timestamp_fn(conn)?;
            let mut stmt = conn.prepare(
                "SELECT messageId, platform, accountEntityId, threadId, fromEmail,
                        subject, COALESCE(body, ''), receivedAt,
                        COALESCE(aa_context_timestamp_ms(platform, receivedAt), firstSeenAt) AS ts
                 FROM emails
                 WHERE platform = ?1 AND accountEntityId IS ?2 AND threadId = ?3
                   AND kind != 'compose'
                   AND COALESCE(aa_context_timestamp_ms(platform, receivedAt), firstSeenAt) <= ?4
                 ORDER BY ts DESC, messageId DESC LIMIT ?5",
            )?;
            let mut rows = stmt
                .query_map(
                    params![
                        scope.platform,
                        scope.account_id,
                        scope.thread_id,
                        at_ms,
                        limit.min(100) as i64
                    ],
                    |r| {
                        Ok(ConversationMessage {
                            message_id: r.get(0)?,
                            platform: r.get(1)?,
                            account_id: r.get(2)?,
                            thread_id: r.get(3)?,
                            sender: r.get(4)?,
                            subject: r.get(5)?,
                            body: r.get(6)?,
                            timestamp: r.get(7)?,
                            timestamp_ms: r.get(8)?,
                            awaiting_reply: false,
                        })
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            rows.reverse();
            Ok(rows)
        })
    }

    /// The messages from `sender` that still owe an answer: the trailing run
    /// of [`Self::conversation_window`], oldest first, bounded by the newest
    /// turn that is not theirs — the owner's own ingested reply above all
    /// (#2176). A burst of messages is one reply target, not just its last
    /// entry.
    ///
    /// Another participant's turn ends the run as well: storage knows which
    /// contact is being answered, not whether a third member of a group is
    /// still owed something.
    pub fn unanswered_inbound_tail(
        &self,
        scope: &ConversationScope<'_>,
        sender: &str,
        at_ms: i64,
        limit: usize,
    ) -> StoreResult<Vec<ConversationMessage>> {
        let mut window = self.conversation_window(scope, at_ms, limit)?;
        let start = window
            .iter()
            .rposition(|m| m.sender != sender)
            .map_or(0, |answered| answered + 1);
        let mut tail = window.split_off(start);
        for message in &mut tail {
            message.awaiting_reply = true;
        }
        Ok(tail)
    }
}
