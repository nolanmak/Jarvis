//! Inbound trust (docs/INBOUND-TRUST.md): classify iMessage and Gmail
//! senders from platform signals, and gate the message text models see.
pub mod classify;
pub mod gate;
pub mod handle;
pub mod hook;
pub mod record;
pub mod urls;

pub use classify::{classify, Level, Signals, Verdict, CLASSIFIER_VERSION};
pub use gate::{classified, gate_json, low_trust_link, view, Purpose, TrustedView};
