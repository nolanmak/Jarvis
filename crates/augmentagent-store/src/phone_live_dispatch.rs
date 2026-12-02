//! Durable delegation identity. A provider may re-deliver a delegation event;
//! the binding written with the native task is the only truth about whether
//! that event has already been accepted.
use super::*;

impl Store {
    /// The native task already bound to this provider delegation event. `Some`
    /// marks an exact replay, which must not consume transcript context, create
    /// a second task, or be acknowledged again.
    pub fn phone_live_dispatch_task(
        &self,
        call_id: &str,
        delegation_id: &str,
    ) -> PhoneResult<Option<String>> {
        Ok(self.with_conn(|conn| {
            conn.query_row(
                "SELECT task_id FROM phone_live_dispatches WHERE call_id=?1 AND delegation_id=?2",
                params![call_id, delegation_id],
                |r| r.get(0),
            )
            .optional()
        })?)
    }
}
