//! Concrete `ScheduledScan` impls.

pub mod drifting_digest;
pub mod event_reminder;
pub mod stale_commitment;
pub mod stale_contact;
pub mod weekly_review;

use std::sync::Arc;

use crate::scan::ScheduledScan;

pub use drifting_digest::DriftingDigestScan;
pub use event_reminder::EventReminderScan;
pub use stale_commitment::StaleCommitmentScan;
pub use stale_contact::StaleContactScan;
pub use weekly_review::WeeklyReviewScan;

/// The default rule set the runner enables.
pub fn default_scans() -> Vec<Arc<dyn ScheduledScan>> {
    vec![
        Arc::new(StaleContactScan),
        Arc::new(StaleCommitmentScan),
        Arc::new(EventReminderScan::default()),
        Arc::new(WeeklyReviewScan),
        Arc::new(DriftingDigestScan),
    ]
}
