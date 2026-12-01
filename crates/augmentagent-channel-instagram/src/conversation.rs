//! Conversation view live source for Instagram DMs (#3111).
//!
//! Reads one exact thread through [`InstagramApi::fetch_thread`], the owner's
//! own items included, so an approval card shows the whole conversation the
//! draft answers. It goes through the same gates as the DM poller: a
//! governor halt means no request at all, and a soft-block / 429 or a
//! checkpoint / dead session records the same halt the poller would, so the
//! poller backs off too. Nothing is retried; the view falls back to the
//! stored window with a reason.

use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_channel_core::conversation_view::{
    ConversationSource, ConversationViewMessage, SourceError, SourceRequest,
};
use augmentagent_channel_core::{HaltReason, Platform, RateGovernor};
use tracing::warn;

use crate::api::{InstagramApi, InstagramError};
use crate::channel::SOFT_BLOCK_PAUSE_MS;
use crate::failure::FailureKind;
use crate::types::{ThreadMessage, ACCOUNT_PREFIX};

/// At most this many thread pages per view read.
pub const MAX_PAGES: usize = 3;

pub struct InstagramConversationSource {
    api: Arc<dyn InstagramApi>,
    /// The signed-in account's pk; only `instagram:<pk>` rows are served.
    ds_user_id: String,
    governor: Option<Arc<dyn RateGovernor>>,
}

impl InstagramConversationSource {
    pub fn new(
        api: Arc<dyn InstagramApi>,
        ds_user_id: impl Into<String>,
        governor: Option<Arc<dyn RateGovernor>>,
    ) -> Self {
        Self {
            api,
            ds_user_id: ds_user_id.into(),
            governor,
        }
    }

    /// The poller's reaction to the same failure (#18): a soft-block pauses
    /// the channel 1h; a challenge or dead session halts it until a human
    /// acts.
    async fn record_halt(&self, error: &InstagramError) {
        let Some(governor) = &self.governor else {
            return;
        };
        let now = chrono::Utc::now().timestamp_millis();
        let (reason, until) = if error.is_soft_block() {
            (HaltReason::RateLimitToast, now + SOFT_BLOCK_PAUSE_MS)
        } else if error.is_challenge() {
            (
                HaltReason::LoginChallenge,
                now + FailureKind::Challenge.pause_ms(),
            )
        } else {
            return;
        };
        if let Err(e) = governor
            .record_halt(Platform::Instagram, reason, until)
            .await
        {
            warn!("conversation view: failed to persist instagram halt: {e:#}");
        }
    }
}

fn source_error(error: &InstagramError) -> SourceError {
    match error {
        InstagramError::AuthExpired | InstagramError::Challenged(_) => SourceError::AuthExpired,
        InstagramError::RateLimited(_) => SourceError::RateLimited,
        InstagramError::Http(e) if e.is_timeout() => SourceError::Unavailable("timed out".into()),
        InstagramError::Http(_) => SourceError::Unavailable("network error".into()),
        InstagramError::Api { status, .. } => SourceError::Unavailable(format!("HTTP {status}")),
        InstagramError::Decode(_) => {
            SourceError::Other("unexpected response from Instagram".into())
        }
        InstagramError::Config(m) => SourceError::Other(m.clone()),
    }
}

fn view_message(m: ThreadMessage) -> ConversationViewMessage {
    ConversationViewMessage {
        message_id: m.item_id,
        sender: m.sender_name,
        body: m.body,
        timestamp_ms: m.timestamp_ms,
        from_me: m.from_me,
        is_trigger: false,
    }
}

#[async_trait]
impl ConversationSource for InstagramConversationSource {
    async fn fetch(
        &self,
        request: &SourceRequest,
    ) -> Result<Vec<ConversationViewMessage>, SourceError> {
        let account = format!("{ACCOUNT_PREFIX}{}", self.ds_user_id);
        if request.account_id.as_deref() != Some(account.as_str()) {
            return Err(SourceError::Unavailable(
                "the conversation belongs to another Instagram account".into(),
            ));
        }
        if let Some(governor) = &self.governor {
            if governor.is_halted(Platform::Instagram).await.is_some() {
                return Err(SourceError::RateLimited);
            }
        }
        let mut out: Vec<ConversationViewMessage> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let (page, next) = match self
                .api
                .fetch_thread(&request.thread_id, cursor.as_deref())
                .await
            {
                Ok(v) => v,
                Err(error) => {
                    self.record_halt(&error).await;
                    warn!(
                        kind = error.kind_tag(),
                        "conversation view: instagram thread read failed"
                    );
                    // A failed older page keeps the newer ones already read;
                    // the stored window covers what lies past them.
                    return if out.is_empty() {
                        Err(source_error(&error))
                    } else {
                        Ok(out)
                    };
                }
            };
            out.extend(page.into_iter().map(view_message));
            let enough = out
                .iter()
                .filter(|m| m.timestamp_ms < request.before_ms)
                .count()
                >= request.limit;
            match next {
                Some(next) if !enough && cursor.as_deref() != Some(next.as_str()) => {
                    cursor = Some(next)
                }
                _ => break,
            }
        }
        Ok(out)
    }

    fn open_link(&self, request: &SourceRequest) -> Option<String> {
        request
            .thread_id
            .chars()
            .all(|c| c.is_ascii_digit())
            .then(|| format!("https://www.instagram.com/direct/t/{}/", request.thread_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use augmentagent_channel_core::{SqliteGovernor, SystemClock};
    use augmentagent_store::Store;

    use crate::types::{Dm, FeedPost};

    /// Pages served newest first, as the wire does; records each cursor asked for.
    struct FakeApi {
        pages: Vec<Result<(Vec<ThreadMessage>, Option<String>), &'static str>>,
        calls: Mutex<Vec<(String, Option<String>)>>,
    }

    #[async_trait]
    impl InstagramApi for FakeApi {
        async fn fetch_inbox(
            &self,
            _: Option<&str>,
        ) -> Result<(Vec<Dm>, Option<String>), InstagramError> {
            unreachable!("the view never reads the inbox")
        }
        async fn fetch_thread(
            &self,
            thread_id: &str,
            cursor: Option<&str>,
        ) -> Result<(Vec<ThreadMessage>, Option<String>), InstagramError> {
            let mut calls = self.calls.lock().unwrap();
            calls.push((thread_id.to_string(), cursor.map(str::to_string)));
            match &self.pages[calls.len() - 1] {
                Ok(page) => Ok(page.clone()),
                Err("429") => Err(InstagramError::RateLimited(FailureKind::RateLimit)),
                Err("checkpoint") => Err(InstagramError::Challenged(FailureKind::Challenge)),
                Err(other) => Err(InstagramError::Api {
                    status: 500,
                    body: other.to_string(),
                }),
            }
        }
        async fn send_dm(&self, _: &str, _: &str) -> Result<String, InstagramError> {
            unreachable!("the view never sends")
        }
        async fn fetch_user_feed(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<(Vec<FeedPost>, Option<String>), InstagramError> {
            unreachable!()
        }
        async fn post_comment(&self, _: &str, _: &str) -> Result<String, InstagramError> {
            unreachable!()
        }
    }

    fn msg(id: &str, ts: i64, from_me: bool) -> ThreadMessage {
        ThreadMessage {
            item_id: id.into(),
            sender_pk: if from_me { "456" } else { "123" }.into(),
            sender_name: if from_me { "me" } else { "Tony" }.into(),
            body: format!("body {id}"),
            timestamp_ms: ts,
            from_me,
        }
    }

    fn request(before_ms: i64, limit: usize) -> SourceRequest {
        SourceRequest {
            platform: "instagram".into(),
            account_id: Some("instagram:456".into()),
            thread_id: "340282".into(),
            trigger_message_id: "i4".into(),
            before_ms,
            limit,
        }
    }

    fn fake(
        pages: Vec<Result<(Vec<ThreadMessage>, Option<String>), &'static str>>,
    ) -> Arc<FakeApi> {
        Arc::new(FakeApi {
            pages,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn governor() -> (Arc<dyn RateGovernor>, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = Arc::new(Store::open(file.path()).unwrap());
        (
            Arc::new(SqliteGovernor::new(store, Arc::new(SystemClock))),
            file,
        )
    }

    #[tokio::test]
    async fn reads_the_thread_with_owner_messages() {
        let api = fake(vec![Ok((
            vec![msg("i4", 40, true), msg("i3", 30, false)],
            None,
        ))]);
        let source = InstagramConversationSource::new(api.clone(), "456", None);
        let rows = source.fetch(&request(i64::MAX, 10)).await.unwrap();
        let got: Vec<_> = rows
            .iter()
            .map(|m| (m.message_id.as_str(), m.from_me))
            .collect();
        assert_eq!(got, [("i4", true), ("i3", false)]);
        assert_eq!(*api.calls.lock().unwrap(), [("340282".to_string(), None)]);
        assert_eq!(
            source.open_link(&request(0, 1)).as_deref(),
            Some("https://www.instagram.com/direct/t/340282/")
        );
    }

    /// Paging via `before`: older pages are read until `limit` messages lie
    /// before it, and never more than [`MAX_PAGES`].
    #[tokio::test]
    async fn pages_back_to_before_and_caps_pages() {
        let api = fake(vec![
            Ok((
                vec![msg("i6", 60, false), msg("i5", 50, true)],
                Some("c1".into()),
            )),
            Ok((
                vec![msg("i4", 40, false), msg("i3", 30, true)],
                Some("c2".into()),
            )),
            Ok((vec![msg("i2", 20, false)], Some("c3".into()))),
        ]);
        let source = InstagramConversationSource::new(api.clone(), "456", None);
        let rows = source.fetch(&request(45, 2)).await.unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(
            api.calls.lock().unwrap().len(),
            2,
            "stops once 2 lie before 45"
        );

        let api = fake(vec![
            Ok((vec![msg("i6", 60, false)], Some("c1".into()))),
            Ok((vec![msg("i5", 50, false)], Some("c2".into()))),
            Ok((vec![msg("i4", 40, false)], Some("c3".into()))),
        ]);
        let source = InstagramConversationSource::new(api.clone(), "456", None);
        source.fetch(&request(10, 50)).await.unwrap();
        let cursors: Vec<_> = api
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.1.clone())
            .collect();
        assert_eq!(cursors, [None, Some("c1".into()), Some("c2".into())]);
    }

    #[tokio::test]
    async fn another_account_is_never_read() {
        let api = fake(vec![]);
        let source = InstagramConversationSource::new(api.clone(), "456", None);
        let mut req = request(i64::MAX, 10);
        req.account_id = Some("instagram:789".into());
        assert!(matches!(
            source.fetch(&req).await,
            Err(SourceError::Unavailable(_))
        ));
        req.account_id = None;
        assert!(source.fetch(&req).await.is_err());
        assert!(api.calls.lock().unwrap().is_empty());
    }

    /// A soft-block is not retried, and halts the channel like the poller.
    #[tokio::test]
    async fn rate_limit_halts_the_channel_without_retry() {
        let (gov, _file) = governor();
        let api = fake(vec![Err("429")]);
        let source = InstagramConversationSource::new(api.clone(), "456", Some(gov.clone()));
        assert_eq!(
            source.fetch(&request(i64::MAX, 10)).await,
            Err(SourceError::RateLimited)
        );
        assert_eq!(api.calls.lock().unwrap().len(), 1);
        assert!(gov.is_halted(Platform::Instagram).await.is_some());

        // Halted: the next read makes no request at all.
        assert_eq!(
            source.fetch(&request(i64::MAX, 10)).await,
            Err(SourceError::RateLimited)
        );
        assert_eq!(api.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn checkpoint_is_auth_expired_and_halts() {
        let (gov, _file) = governor();
        let api = fake(vec![Err("checkpoint")]);
        let source = InstagramConversationSource::new(api, "456", Some(gov.clone()));
        assert_eq!(
            source.fetch(&request(i64::MAX, 10)).await,
            Err(SourceError::AuthExpired)
        );
        assert!(gov.is_halted(Platform::Instagram).await.is_some());
    }

    #[tokio::test]
    async fn failed_older_page_keeps_the_newer_one() {
        let api = fake(vec![
            Ok((vec![msg("i6", 60, false)], Some("c1".into()))),
            Err("boom"),
        ]);
        let source = InstagramConversationSource::new(api, "456", None);
        let rows = source.fetch(&request(i64::MAX, 10)).await.unwrap();
        assert_eq!(rows.len(), 1);
    }
}
