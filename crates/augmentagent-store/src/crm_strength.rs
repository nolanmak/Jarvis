//! Materialized relationship strength.
use super::*;

#[derive(Debug, Clone, PartialEq)]
pub struct CrmStrengthRow {
    pub person_key: String,
    pub score: f64,
    pub msgs_365d: i64,
    pub dm: i64,
    pub email: i64,
    pub group_msgs: i64,
    pub shared_groups: i64,
    pub days_since_their_last: i64,
    pub responsiveness: Option<f64>,
    pub unanswered_days: i64,
    pub channels: Vec<String>,
    pub computed_ms: i64,
}

/// `days_since_their_last` when nothing was ever received: unknown, not quiet.
/// Mirrored by the dashboard's `NEVER_HEARD` guard.
pub const NEVER_HEARD_DAYS: i64 = 9999;

pub(super) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS crm_strength (
            person_key TEXT PRIMARY KEY,
            score REAL NOT NULL,
            msgs_365d INTEGER NOT NULL,
            dm INTEGER NOT NULL,
            email INTEGER NOT NULL,
            group_msgs INTEGER NOT NULL,
            shared_groups INTEGER NOT NULL,
            days_since_their_last INTEGER NOT NULL,
            responsiveness REAL,
            unanswered_days INTEGER NOT NULL,
            channels TEXT NOT NULL,
            computed_ms INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_crm_strength_score ON crm_strength(score);",
    )?;
    Ok(())
}

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<CrmStrengthRow> {
    let channels: String = r.get(10)?;
    Ok(CrmStrengthRow {
        person_key: r.get(0)?,
        score: r.get(1)?,
        msgs_365d: r.get(2)?,
        dm: r.get(3)?,
        email: r.get(4)?,
        group_msgs: r.get(5)?,
        shared_groups: r.get(6)?,
        days_since_their_last: r.get(7)?,
        responsiveness: r.get(8)?,
        unanswered_days: r.get(9)?,
        channels: channels
            .split(',')
            .filter(|c| !c.is_empty())
            .map(str::to_string)
            .collect(),
        computed_ms: r.get(11)?,
    })
}

impl Store {
    /// Replace the whole view in one transaction: readers see the previous
    /// run or this one, never a half-written table.
    pub fn replace_crm_strength(&self, rows: &[CrmStrengthRow]) -> StoreResult<usize> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM crm_strength", [])?;
        {
            let mut ins = tx.prepare(
                "INSERT INTO crm_strength (person_key, score, msgs_365d, dm, email, group_msgs, \
                 shared_groups, days_since_their_last, responsiveness, unanswered_days, channels, \
                 computed_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            for r in rows {
                ins.execute(params![
                    r.person_key,
                    r.score,
                    r.msgs_365d,
                    r.dm,
                    r.email,
                    r.group_msgs,
                    r.shared_groups,
                    r.days_since_their_last,
                    r.responsiveness,
                    r.unanswered_days,
                    r.channels.join(","),
                    r.computed_ms,
                ])?;
            }
        }
        tx.commit()?;
        Ok(rows.len())
    }

    pub fn crm_strength(&self, person_key: &str) -> StoreResult<Option<CrmStrengthRow>> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Ok(conn
            .query_row(
                "SELECT person_key, score, msgs_365d, dm, email, group_msgs, shared_groups, \
                 days_since_their_last, responsiveness, unanswered_days, channels, computed_ms \
                 FROM crm_strength WHERE person_key = ?1",
                [person_key],
                row_from,
            )
            .optional()?)
    }

    /// Every scored person, strongest first.
    pub fn crm_strength_all(&self) -> StoreResult<Vec<CrmStrengthRow>> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT person_key, score, msgs_365d, dm, email, group_msgs, shared_groups, \
             days_since_their_last, responsiveness, unanswered_days, channels, computed_ms \
             FROM crm_strength ORDER BY score DESC, person_key",
        )?;
        Ok(stmt
            .query_map([], row_from)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

