//! Content-free evidence for the one documented nonfatal provider command
//! rejection. Correlation is retained so audio appends, result appends and
//! lost delegation references stay distinguishable without provider text.
use super::*;

const CATEGORIES: &[&str] = &["delegation_reference"];
const COMMANDS: &[&str] = &["audio", "commentary", "unknown"];
const PER_CALL: i64 = 64;

pub struct LiveRejectionRecord<'a> {
    pub category: &'a str,
    pub event_id: Option<&'a str>,
    pub command: &'a str,
    pub delegated: bool,
    pub command_bytes: Option<usize>,
    pub command_age_ms: Option<u64>,
}
// No Debug or Serialize: correlation IDs are for private operator inspection.
pub struct PhoneLiveRejection {
    pub call_id: String,
    pub category: String,
    pub event_id: Option<String>,
    pub command: String,
    pub delegated: bool,
    pub command_bytes: Option<i64>,
    pub command_age_ms: Option<i64>,
}
const FIELDS: &str = "call_id,category,event_id,command,delegated,command_bytes,command_age_ms";
fn rejection_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PhoneLiveRejection> {
    Ok(PhoneLiveRejection {
        call_id: r.get(0)?,
        category: r.get(1)?,
        event_id: r.get(2)?,
        command: r.get(3)?,
        delegated: r.get(4)?,
        command_bytes: r.get(5)?,
        command_age_ms: r.get(6)?,
    })
}
impl Store {
    /// Record one rejection observation. Returns false when the same command
    /// was already recorded or the per-call bound is exhausted; neither is a
    /// session failure, because this evidence never gates the call.
    pub fn phone_record_live_rejection(
        &self,
        call_id: &str,
        session_id: &str,
        record: &LiveRejectionRecord<'_>,
    ) -> PhoneResult<bool> {
        if !CATEGORIES.contains(&record.category)
            || !COMMANDS.contains(&record.command)
            || record.command_bytes.is_some_and(|bytes| bytes > 16_000)
            || record.command_age_ms.is_some_and(|ms| ms > 86_400_000)
            || (record.delegated && (record.command != "commentary" || record.event_id.is_none()))
            || record
                .event_id
                .is_some_and(|id| identifier(id).is_err() || id.len() > 256)
            || (record.event_id.is_none()
                && (record.command != "unknown" || record.command_bytes.is_some()))
        {
            return Err(PhoneError::InvalidInput);
        }
        transaction(self, |tx| {
            if !live_binding(tx, call_id, session_id)? {
                return Err(PhoneError::Conflict);
            }
            let seq: i64 = tx.query_row(
                "SELECT COUNT(*) FROM phone_live_rejections WHERE call_id=?1",
                [call_id],
                |r| r.get(0),
            )?;
            if seq >= PER_CALL {
                return Ok(false);
            }
            let inserted=tx.execute(&format!("INSERT INTO phone_live_rejections(seq,{FIELDS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT DO NOTHING"),
                params![seq,call_id,record.category,record.event_id,record.command,record.delegated,
                    record.command_bytes.map(|bytes|bytes as i64),record.command_age_ms.map(|ms|ms as i64)])?;
            Ok(inserted == 1)
        })
    }
    pub fn phone_live_rejections(&self, last_calls: usize) -> PhoneResult<Vec<PhoneLiveRejection>> {
        if !(1..=1000).contains(&last_calls) {
            return Err(PhoneError::InvalidInput);
        }
        transaction(self, |tx| {
            let mut statement=tx.prepare(&format!("SELECT {FIELDS} FROM phone_live_rejections WHERE call_id IN (SELECT id FROM phone_calls ORDER BY created_ms DESC,id DESC LIMIT ?1) ORDER BY call_id,seq"))?;
            let rows = statement
                .query_map([last_calls as i64], rejection_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }
}
