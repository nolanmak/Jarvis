//! #2838 — approved WhatsApp messages waiting for the Mac sender, which
//! types them into WhatsApp Desktop.
//!
//! Approve moves the action to the same `approved` + [`MANUAL_SEND_PENDING`]
//! state a manual paste uses and queues one row here, in one transaction.
//! The sender claims the row, sends, and reports `dispatched` (the keystroke
//! fired), `failed` (nothing was sent) or `unknown`. Dispatch is not proof:
//! the action becomes `sent` only when the WhatsApp archive shows the message
//! (`confirm_manual_send`), exactly as for a paste, and otherwise expires to
//! [`AUTO_SEND_UNCONFIRMED`]. One row per action, claimed at most once, so a
//! message is never typed twice.

use rusqlite::{params, Connection, OptionalExtension};

use crate::{Store, StoreResult, MANUAL_SEND_PENDING};

/// Set when the archive never showed an automatically typed message.
pub const AUTO_SEND_UNCONFIRMED: &str =
    "WhatsApp send not confirmed in the archive; check WhatsApp, nothing is resent";
/// Prefix of `actions.errorMessage` when the sender could not send.
pub const AUTO_SEND_FAILED: &str = "WhatsApp Desktop on the Mac could not send this";

pub(crate) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS whatsapp_outbox (\
             action_id       TEXT PRIMARY KEY,\
             phone           TEXT NOT NULL,\
             body            TEXT NOT NULL,\
             status          TEXT NOT NULL CHECK(status IN ('queued','claimed','dispatched','failed','unknown')),\
             queued_at_ms    INTEGER NOT NULL,\
             claimed_at_ms   INTEGER,\
             completed_at_ms INTEGER,\
             detail          TEXT);\
         CREATE TABLE IF NOT EXISTS whatsapp_sender_health (\
             singleton       INTEGER PRIMARY KEY CHECK(singleton = 1),\
             heartbeat_at_ms INTEGER,\
             error           TEXT);\
         INSERT OR IGNORE INTO whatsapp_sender_health(singleton) VALUES(1);",
    )?;
    Ok(())
}

/// One message for the sender.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WhatsappOutboxItem {
    pub action_id: String,
    /// Digits only, country code first (what `whatsapp://send?phone=` takes).
    pub phone: String,
    pub body: String,
}

/// The sender's verdict on a claimed row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhatsappDispatch {
    /// The message was typed and Return pressed; the archive confirms it.
    Dispatched,
    /// Nothing was sent (WhatsApp not running, no Accessibility permission,
    /// …). The action fails with the reason so the owner sends it by hand.
    Failed(String),
    /// The sender cannot tell (interrupted mid-send). Never retried; the
    /// archive still confirms it if it went out.
    Unknown(String),
}

impl Store {
    /// Approve `action_id` and queue `body` for the Mac sender, atomically.
    /// Returns false (and queues nothing) when the action is no longer
    /// pending, so a second Approve can never queue a second send.
    pub fn queue_whatsapp_send(&self, action_id: &str, phone: &str, body: &str) -> StoreResult<bool> {
        let now = crate::store::now_millis();
        self.with_conn(|c| {
            let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
            let n = tx.execute(
                "UPDATE actions SET status = 'approved', errorMessage = ?2, draftBody = ?3, updatedAt = ?4 \
                  WHERE id = ?1 AND status = 'pending'",
                params![action_id, MANUAL_SEND_PENDING, body, now],
            )?;
            if n != 1 {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO whatsapp_outbox(action_id, phone, body, status, queued_at_ms) \
                 VALUES(?1, ?2, ?3, 'queued', ?4)",
                params![action_id, phone, body, now],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Hand the oldest queued row to one sender (single UPDATE … RETURNING,
    /// so two senders cannot both get it). Rows whose action left the
    /// awaiting state (skipped, confirmed by a paste) are never handed out.
    pub fn claim_whatsapp_outbox(&self) -> StoreResult<Option<WhatsappOutboxItem>> {
        self.with_conn(|c| {
            c.query_row(
                "UPDATE whatsapp_outbox SET status = 'claimed', claimed_at_ms = ?1 \
                  WHERE action_id = (SELECT w.action_id FROM whatsapp_outbox w \
                                       JOIN actions a ON a.id = w.action_id \
                                      WHERE w.status = 'queued' AND a.status = 'approved' \
                                        AND a.errorMessage = ?2 \
                                      ORDER BY w.queued_at_ms, w.action_id LIMIT 1) \
                    AND status = 'queued' \
                 RETURNING action_id, phone, body",
                params![crate::store::now_millis(), MANUAL_SEND_PENDING],
                |r| Ok(WhatsappOutboxItem { action_id: r.get(0)?, phone: r.get(1)?, body: r.get(2)? }),
            )
            .optional()
        })
    }

    /// Record the sender's verdict on a claimed row. A second report is a
    /// no-op (returns false). `Failed` also fails the action with the reason,
    /// unless the archive already confirmed it.
    pub fn complete_whatsapp_outbox(&self, action_id: &str, outcome: &WhatsappDispatch) -> StoreResult<bool> {
        let now = crate::store::now_millis();
        let (status, detail) = match outcome {
            WhatsappDispatch::Dispatched => ("dispatched", None),
            WhatsappDispatch::Failed(reason) => ("failed", Some(reason.as_str())),
            WhatsappDispatch::Unknown(reason) => ("unknown", Some(reason.as_str())),
        };
        self.with_conn(|c| {
            let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
            let n = tx.execute(
                "UPDATE whatsapp_outbox SET status = ?2, detail = ?3, completed_at_ms = ?4 \
                  WHERE action_id = ?1 AND status = 'claimed'",
                params![action_id, status, detail, now],
            )?;
            if n == 1 {
                if let WhatsappDispatch::Failed(reason) = outcome {
                    let message: String = format!(
                        "{AUTO_SEND_FAILED} ({}); nothing was sent. Send it by hand.",
                        reason.chars().take(200).collect::<String>()
                    );
                    tx.execute(
                        "UPDATE actions SET status = 'error', errorMessage = ?2, updatedAt = ?3 \
                          WHERE id = ?1 AND status = 'approved' AND errorMessage = ?4",
                        params![action_id, message, now, MANUAL_SEND_PENDING],
                    )?;
                }
            }
            tx.commit()?;
            Ok(n == 1)
        })
    }

    /// The outbox row's status for an action, if it was queued.
    pub fn whatsapp_outbox_status(&self, action_id: &str) -> StoreResult<Option<String>> {
        self.with_conn(|c| {
            c.query_row("SELECT status FROM whatsapp_outbox WHERE action_id = ?1", [action_id], |r| r.get(0))
                .optional()
        })
    }

    /// The sender checked in; `error` is a fixed diagnostic (for example a
    /// missing Accessibility permission) or None when healthy.
    pub fn record_whatsapp_sender_heartbeat(&self, error: Option<&str>) -> StoreResult<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE whatsapp_sender_health SET heartbeat_at_ms = ?1, error = ?2 WHERE singleton = 1",
                params![crate::store::now_millis(), error.map(|e| e.chars().take(300).collect::<String>())],
            )
        })?;
        Ok(())
    }

    /// `(last heartbeat ms, last error)` of the Mac sender.
    pub fn whatsapp_sender_health(&self) -> StoreResult<(Option<i64>, Option<String>)> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT heartbeat_at_ms, error FROM whatsapp_sender_health WHERE singleton = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Email;

    fn store_with_pending(id_hint: &str) -> (tempfile::TempDir, Store, String) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("d.db")).unwrap();
        let email = Email {
            message_id: format!("whatsapp-compose:{id_hint}"),
            thread_id: Some("whatsapp-history:15555550100@s.whatsapp.net".into()), // pii-ok synthetic
            from: "Me <+15555550100>".into(), // pii-ok synthetic
            to: String::new(),
            cc: String::new(),
            attachments: Vec::new(),
            subject: "buy milk".into(),
            body: "buy milk".into(),
            date: "2026-11-28T12:00:00Z".into(),
            account_entity_id: Some("whatsapp-history".into()),
            platform: "whatsapp".into(),
            kind: "compose".into(),
        };
        let (id, _) = store.create_whatsapp_compose(&email, "buy milk").unwrap();
        (dir, store, id)
    }

    #[test]
    fn approve_queues_once_and_the_sender_claims_once() {
        let (_d, store, id) = store_with_pending("a");
        assert!(store.queue_whatsapp_send(&id, "15555550100", "buy milk").unwrap());
        assert!(!store.queue_whatsapp_send(&id, "15555550100", "buy milk").unwrap(), "second approve queues nothing");
        let row = store.get_action_with_email(&id).unwrap().unwrap();
        assert_eq!((row.action.status.as_str(), row.action.error_message.as_deref()), ("approved", Some(MANUAL_SEND_PENDING)));
        let item = store.claim_whatsapp_outbox().unwrap().unwrap();
        assert_eq!(item, WhatsappOutboxItem { action_id: id.clone(), phone: "15555550100".into(), body: "buy milk".into() });
        assert_eq!(store.claim_whatsapp_outbox().unwrap(), None);
        assert!(store.complete_whatsapp_outbox(&id, &WhatsappDispatch::Dispatched).unwrap());
        assert!(!store.complete_whatsapp_outbox(&id, &WhatsappDispatch::Dispatched).unwrap(), "second report is a no-op");
        // Dispatch is not proof: the action still waits for the archive.
        let row = store.get_action_with_email(&id).unwrap().unwrap();
        assert_eq!(row.action.status, "approved");
        assert!(store.confirm_manual_send(&id).unwrap());
        assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, "sent");
    }

    #[test]
    fn a_failed_send_fails_the_action_with_the_reason() {
        let (_d, store, id) = store_with_pending("b");
        store.queue_whatsapp_send(&id, "15555550100", "buy milk").unwrap();
        store.claim_whatsapp_outbox().unwrap().unwrap();
        store.complete_whatsapp_outbox(&id, &WhatsappDispatch::Failed("Accessibility permission missing".into())).unwrap();
        let row = store.get_action_with_email(&id).unwrap().unwrap();
        assert_eq!(row.action.status, "error");
        let msg = row.action.error_message.unwrap();
        assert!(msg.starts_with(AUTO_SEND_FAILED) && msg.contains("Accessibility"), "{msg}");
        assert_eq!(store.whatsapp_outbox_status(&id).unwrap().as_deref(), Some("failed"));
    }

    #[test]
    fn rows_for_actions_no_longer_awaiting_are_never_claimed() {
        let (_d, store, id) = store_with_pending("c");
        store.queue_whatsapp_send(&id, "15555550100", "buy milk").unwrap();
        // The owner pasted it by hand and the archive confirmed it first.
        assert!(store.confirm_manual_send(&id).unwrap());
        assert_eq!(store.claim_whatsapp_outbox().unwrap(), None);
    }

    #[test]
    fn unconfirmed_auto_sends_expire_with_their_own_wording_and_still_confirm_late() {
        let (_d, store, id) = store_with_pending("d");
        store.queue_whatsapp_send(&id, "15555550100", "buy milk").unwrap();
        assert_eq!(store.expire_manual_sends(i64::MAX).unwrap(), vec![id.clone()]);
        let row = store.get_action_with_email(&id).unwrap().unwrap();
        assert_eq!((row.action.status.as_str(), row.action.error_message.as_deref()), ("error", Some(AUTO_SEND_UNCONFIRMED)));
        let thread = "whatsapp-history:15555550100@s.whatsapp.net"; // pii-ok synthetic
        assert_eq!(store.manual_sends_pending_for_thread(thread).unwrap().len(), 1);
        assert!(store.confirm_manual_send(&id).unwrap(), "a late archive still confirms");
    }

    #[test]
    fn heartbeat_records_health() {
        let (_d, store, _) = store_with_pending("e");
        assert_eq!(store.whatsapp_sender_health().unwrap(), (None, None));
        store.record_whatsapp_sender_heartbeat(Some("Accessibility permission missing")).unwrap();
        let (at, err) = store.whatsapp_sender_health().unwrap();
        assert!(at.is_some());
        assert_eq!(err.as_deref(), Some("Accessibility permission missing"));
    }
}
