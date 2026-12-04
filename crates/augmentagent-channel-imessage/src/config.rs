//! Feature gate + settings. Per the `JournalConfig::load` contract:
//! `None` = config absent → feature off; the daemon must start cleanly.

use std::path::PathBuf;

use tracing::warn;

#[derive(Debug, Clone)]
pub struct ImessageConfig {
    /// Canonicalized root of the bundle repo (holds `conversations/`).
    /// Canonicalize-early per the #337 relative-path lesson.
    pub repo_dir: PathBuf,
    /// Optional S3 bucket/prefix for attachment fetch (stretch, #888).
    pub s3_bucket: Option<String>,
    pub s3_prefix: Option<String>,
}

impl ImessageConfig {
    pub fn load() -> Option<Self> {
        let raw = std::env::var("AUGMENTAGENT_IMESSAGE_REPO_DIR").ok()?;
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let repo_dir = match std::fs::canonicalize(raw) {
            Ok(p) => p,
            Err(e) => {
                warn!(dir = raw, error = %e, "AUGMENTAGENT_IMESSAGE_REPO_DIR set but unusable; imessage ingest disabled");
                return None;
            }
        };
        Some(Self {
            repo_dir,
            s3_bucket: std::env::var("AUGMENTAGENT_IMESSAGE_S3_BUCKET")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            s3_prefix: std::env::var("AUGMENTAGENT_IMESSAGE_S3_PREFIX")
                .ok()
                .filter(|s| !s.trim().is_empty()),
        })
    }
}

/// Opt-in: send each new batch of history messages through the LLM wiki
/// ingest. Off by default — every changed conversation per poll is one
/// Haiku call on the owner's subscription, and the rows are already
/// searchable without it.
pub const ENV_HISTORY_WIKI_CAPTURE: &str = "AUGMENTAGENT_HISTORY_WIKI_CAPTURE";

pub fn history_wiki_capture_enabled() -> bool {
    parse_flag(std::env::var(ENV_HISTORY_WIKI_CAPTURE).ok().as_deref())
}

/// Global kill-switch for iMessage sends (#1301). Off unless set; approve
/// refuses and the outbox hands nothing to the sender while it is off.
pub const ENV_SEND_ENABLED: &str = "AUGMENTAGENT_IMESSAGE_SEND_ENABLED";

pub fn send_enabled() -> bool {
    parse_flag(std::env::var(ENV_SEND_ENABLED).ok().as_deref())
}

/// #2283 — opt-in for SMS and RCS conversations. The Mac relays them
/// through the paired iPhone, which needs Text Message Forwarding turned on
/// for that Mac. Off unless set; SMS/RCS threads are then refused with a
/// message naming this setting.
pub const ENV_SMS_ENABLED: &str = "AUGMENTAGENT_IMESSAGE_SMS_ENABLED";

pub fn sms_enabled() -> bool {
    parse_flag(std::env::var(ENV_SMS_ENABLED).ok().as_deref())
}

/// Opt-in for SMS relay sends, separate from the global iMessage switch and
/// SMS/RCS conversation support.
pub const ENV_SMS_SEND_ENABLED: &str = "AUGMENTAGENT_IMESSAGE_SMS_SEND_ENABLED";

pub fn sms_send_enabled() -> bool {
    parse_flag(std::env::var(ENV_SMS_SEND_ENABLED).ok().as_deref())
}

/// How often the daemon polls the bundle and drafts reply cards (#1306).
pub const ENV_POLL_SECS: &str = "AUGMENTAGENT_IMESSAGE_POLL_SECS";
pub const DEFAULT_POLL_SECS: u64 = 30 * 60;

pub fn poll_interval() -> std::time::Duration {
    poll_interval_from(std::env::var(ENV_POLL_SECS).ok().as_deref())
}

fn poll_interval_from(raw: Option<&str>) -> std::time::Duration {
    let secs = raw
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_POLL_SECS);
    std::time::Duration::from_secs(secs)
}

fn parse_flag(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wiki_capture_is_off_unless_explicitly_enabled() {
        assert!(!parse_flag(None));
        assert!(!parse_flag(Some("")));
        assert!(!parse_flag(Some("0")));
        assert!(!parse_flag(Some("false")));
        assert!(parse_flag(Some("1")));
        assert!(parse_flag(Some(" TRUE ")));
    }

    #[test]
    fn send_kill_switch_is_off_unless_explicitly_enabled() {
        let _guard = ENV_LOCK.lock().unwrap();
        let cases: [(Option<&str>, bool); 10] = [
            (None, false),
            (Some(""), false),
            (Some("0"), false),
            (Some("false"), false),
            (Some("no"), false),
            (Some("1"), true),
            (Some("true"), true),
            (Some(" Yes "), true),
            (Some("ON"), true),
            (Some("enabled"), false),
        ];
        for (raw, want) in cases {
            match raw {
                Some(v) => std::env::set_var(ENV_SEND_ENABLED, v),
                None => std::env::remove_var(ENV_SEND_ENABLED),
            }
            assert_eq!(send_enabled(), want, "{raw:?}");
        }
        std::env::remove_var(ENV_SEND_ENABLED);
    }

    #[test]
    fn sms_send_switch_is_off_unless_explicitly_enabled() {
        let _guard = ENV_LOCK.lock().unwrap();
        for (raw, want) in [(None, false), (Some("0"), false), (Some("yes"), true)] {
            match raw {
                Some(v) => std::env::set_var(ENV_SMS_SEND_ENABLED, v),
                None => std::env::remove_var(ENV_SMS_SEND_ENABLED),
            }
            assert_eq!(sms_send_enabled(), want, "{raw:?}");
        }
        std::env::remove_var(ENV_SMS_SEND_ENABLED);
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn poll_interval_is_configurable_with_a_safe_default() {
        use std::time::Duration;
        assert_eq!(poll_interval_from(Some("60")), Duration::from_secs(60));
        assert_eq!(poll_interval_from(Some(" 120 ")), Duration::from_secs(120));
        for bad in [None, Some(""), Some("0"), Some("-5"), Some("soon")] {
            assert_eq!(poll_interval_from(bad), Duration::from_secs(1800), "{bad:?}");
        }
    }
}
