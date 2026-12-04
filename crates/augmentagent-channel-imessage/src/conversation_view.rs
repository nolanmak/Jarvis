//! Conversation view source over an OKF conversation bundle (#3110).
//!
//! The bundle holds the whole chat, the owner's own messages (`me`) included,
//! so an approval card can show what was said on both sides before the owner
//! approves a draft. iMessage reads it here; the WhatsApp archive (#1764,
//! #3113) shares the same reader through its own [`BundleFlavor`].
//!
//! The bundle may lag the live chat (the exporter runs on a timer). A stale
//! bundle is not an error: it returns what it has and the view merges the
//! stored rows on top.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use augmentagent_channel_core::conversation_view::{
    ConversationSource, SourceError, SourceRequest,
};
use augmentagent_store::conversation_context::{parse_source_timestamp_ms, ViewMessage};

use crate::bundle::{parse_entries, Conversation, MessageEntry};

/// Parsed conversations kept in memory; a chat file can be megabytes of
/// history, so only the few most recently opened stay cached.
const CACHED_CONVERSATIONS: usize = 8;

/// How one bundle-backed channel names its rows. Ids must match the ones the
/// channel's ingest writes, so live and stored copies of a message merge.
#[derive(Clone, Copy)]
pub struct BundleFlavor {
    /// `emails.accountEntityId` of the channel's rows; any other account is
    /// outside this source's scope.
    pub account: &'static str,
    /// `emails.threadId` = prefix + conversation identifier.
    pub thread_prefix: &'static str,
    /// Which index entries belong to this channel.
    pub accepts: fn(&Conversation) -> bool,
    /// Display name of a non-owner sender, as the stored rows write it.
    pub sender: fn(&Conversation, &str) -> String,
}

impl BundleFlavor {
    /// iMessage plus SMS/RCS (green-bubble) chats: every conversation the
    /// iMessage ingest reads, which is all but WhatsApp's.
    pub const IMESSAGE: Self = Self {
        account: "imessage",
        thread_prefix: crate::target::THREAD_PREFIX,
        accepts: |c| c.service != "WhatsApp",
        sender: imessage_sender,
    };
}

/// The iMessage ingest stores the raw handle as the sender, so the view does
/// too; a group member the exporter could name shows as `Name <handle>`.
fn imessage_sender(conv: &Conversation, sender: &str) -> String {
    match conv.participant_names.get(sender) {
        Some(name) if !name.trim().is_empty() && name != sender => format!("{name} <{sender}>"),
        _ => sender.to_string(),
    }
}

type Stamp = (SystemTime, u64);

#[derive(Default)]
struct Cache {
    index: Option<(Stamp, Arc<BTreeMap<String, Conversation>>)>,
    /// messages.md path → (file stamp, entries), most recently used last.
    entries: VecDeque<(PathBuf, Stamp, Arc<Vec<MessageEntry>>)>,
}

/// Reads one conversation of a bundle at `root` (the folder that holds
/// `conversations/`). Parsed files are cached by modification time.
pub struct BundleConversationSource {
    root: PathBuf,
    flavor: BundleFlavor,
    cache: Arc<Mutex<Cache>>,
}

impl BundleConversationSource {
    pub fn new(root: impl Into<PathBuf>, flavor: BundleFlavor) -> Self {
        Self {
            root: root.into(),
            flavor,
            cache: Arc::default(),
        }
    }
}

#[async_trait]
impl ConversationSource for BundleConversationSource {
    async fn fetch(&self, request: &SourceRequest) -> Result<Vec<ViewMessage>, SourceError> {
        if request.account_id.as_deref() != Some(self.flavor.account) {
            return Ok(Vec::new());
        }
        let Some(identifier) = request
            .thread_id
            .strip_prefix(self.flavor.thread_prefix)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
        else {
            return Ok(Vec::new());
        };
        let root = self.root.clone();
        let flavor = self.flavor;
        let cache = Arc::clone(&self.cache);
        let (before_ms, limit) = (request.before_ms, request.limit);
        tokio::task::spawn_blocking(move || {
            read_conversation(&root, flavor, &cache, &identifier, before_ms, limit)
        })
        .await
        .map_err(|e| SourceError::Other(format!("bundle read task failed: {e}")))?
        .map_err(|e| SourceError::Unavailable(format!("{e:#}")))
    }
}

fn stamp(path: &Path) -> Result<Stamp> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    Ok((
        meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        meta.len(),
    ))
}

fn read_conversation(
    root: &Path,
    flavor: BundleFlavor,
    cache: &Mutex<Cache>,
    identifier: &str,
    before_ms: i64,
    limit: usize,
) -> Result<Vec<ViewMessage>> {
    let index = load_index(root, cache)?;
    // An unknown chat (not exported yet, or another channel's) has no
    // bundle history; the stored rows still answer.
    let Some(conv) = index
        .get(identifier)
        .filter(|c| c.identifier == identifier && (flavor.accepts)(c))
    else {
        return Ok(Vec::new());
    };
    let entries = load_entries(root, conv, cache)?;
    let mut messages: Vec<ViewMessage> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let timestamp_ms = parse_source_timestamp_ms(&entry.timestamp)?;
            (timestamp_ms < before_ms).then(|| view_message(flavor, conv, idx, entry, timestamp_ms))
        })
        .collect();
    // Entries are append-only, so file order is send order; keep the newest.
    messages.sort_by_key(|m| m.timestamp_ms);
    let start = messages.len().saturating_sub(limit);
    Ok(messages.split_off(start))
}

fn view_message(
    flavor: BundleFlavor,
    conv: &Conversation,
    idx: usize,
    entry: &MessageEntry,
    timestamp_ms: i64,
) -> ViewMessage {
    let from_me = entry.sender == "me";
    let mut body = entry.body.clone();
    for attachment in &entry.attachments {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(attachment_placeholder(attachment));
    }
    ViewMessage {
        message_id: format!("{}{}:{idx}", flavor.thread_prefix, conv.identifier),
        sender: if from_me {
            "me".to_string()
        } else {
            (flavor.sender)(conv, &entry.sender)
        },
        body,
        timestamp_ms,
        from_me,
        is_trigger: false,
    }
}

/// `[attachment: image/jpeg IMG_1.jpeg s3://…]` → `[photo]`. The file name
/// and storage location never reach the view.
fn attachment_placeholder(line: &str) -> &'static str {
    let mime = line
        .strip_prefix("[attachment: ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or("");
    match mime.split('/').next().unwrap_or("") {
        "image" => "[photo]",
        "video" => "[video]",
        "audio" => "[audio]",
        _ => "[attachment]",
    }
}

fn load_index(root: &Path, cache: &Mutex<Cache>) -> Result<Arc<BTreeMap<String, Conversation>>> {
    let path = root.join("conversations").join("index.json");
    let current = stamp(&path)?;
    if let Some((seen, index)) = &cache.lock().unwrap().index {
        if *seen == current {
            return Ok(Arc::clone(index));
        }
    }
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let index: Arc<BTreeMap<String, Conversation>> = Arc::new(
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?,
    );
    cache.lock().unwrap().index = Some((current, Arc::clone(&index)));
    Ok(index)
}

/// `messages.md` of one conversation, refusing a `dir` that would leave the
/// bundle (the index is written by another program).
fn messages_path(root: &Path, conv: &Conversation) -> Result<PathBuf> {
    let dir = Path::new(&conv.dir);
    let mut parts = dir.components();
    if !matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    ) {
        bail!("invalid conversation directory");
    }
    let base = root.join("conversations").canonicalize()?;
    let path = base.join(dir).join("messages.md").canonicalize()?;
    if !path.starts_with(&base) {
        bail!("conversation path escapes bundle");
    }
    Ok(path)
}

fn load_entries(
    root: &Path,
    conv: &Conversation,
    cache: &Mutex<Cache>,
) -> Result<Arc<Vec<MessageEntry>>> {
    let path = messages_path(root, conv)?;
    let current = stamp(&path)?;
    {
        let mut guard = cache.lock().unwrap();
        if let Some(pos) = guard
            .entries
            .iter()
            .position(|(p, s, _)| *p == path && *s == current)
        {
            let hit = guard.entries.remove(pos).expect("position is in range");
            let entries = Arc::clone(&hit.2);
            guard.entries.push_back(hit);
            return Ok(entries);
        }
    }
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let entries = Arc::new(parse_entries(&raw));
    let mut guard = cache.lock().unwrap();
    guard.entries.retain(|(p, _, _)| *p != path);
    guard
        .entries
        .push_back((path, current, Arc::clone(&entries)));
    while guard.entries.len() > CACHED_CONVERSATIONS {
        guard.entries.pop_front();
    }
    Ok(entries)
}

/// How many parsed conversations the cache holds (tests).
#[doc(hidden)]
pub fn cached_conversations(source: &BundleConversationSource) -> usize {
    source.cache.lock().unwrap().entries.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const DM: &str = "+15555550100";
    const GROUP: &str = "chat0001";
    const SMS: &str = "+15555550199";

    fn write_bundle(dir: &TempDir) {
        let conv = dir.path().join("conversations");
        for (sub, md) in [
            (
                "Friend",
                "---\ntitle: Friend\n---\n\n\
                 ### [2026-11-01T10:00:00-04:00] +15555550100\nare we still on?\n\n\
                 ### [2026-11-01T10:05:00-04:00] me\nyes, 7pm\n\n\
                 ### [2026-11-01T10:06:00-04:00] +15555550100\n[attachment: image/jpeg IMG_1.jpeg s3://bucket/key]\n\n\
                 ### [2026-11-01T10:07:00-04:00] me\nsee you then\n",
            ),
            (
                "Group",
                "### [2026-11-02T09:00:00+00:00] +15555550101\nwho is driving?\n\n\
                 ### [2026-11-02T09:01:00+00:00] +15555550102\nnot me\n\n\
                 ### [2026-11-02T09:02:00+00:00] me\nI can\n",
            ),
            ("Sms", "### [2026-11-03T12:00:00+00:00] +15555550199\ncode is ready\n"),
        ] {
            std::fs::create_dir_all(conv.join(sub)).unwrap();
            std::fs::write(conv.join(sub).join("messages.md"), md).unwrap();
        }
        std::fs::write(
            conv.join("index.json"),
            r#"{
              "+15555550100": {"identifier": "+15555550100", "dir": "Friend", "title": "Friend",
                               "participants": ["+15555550100"], "service": "iMessage"},
              "chat0001": {"identifier": "chat0001", "dir": "Group", "title": "Trip",
                           "participants": ["+15555550101", "+15555550102"], "service": "iMessage",
                           "participant_names": {"+15555550101": "Avery"}},
              "+15555550199": {"identifier": "+15555550199", "dir": "Sms", "title": "Shop",
                               "participants": ["+15555550199"], "service": "SMS"},
              "evil": {"identifier": "evil", "dir": "../outside", "title": "x", "service": "iMessage"}
            }"#,
        )
        .unwrap();
    }

    fn request(thread: &str, before_ms: i64, limit: usize) -> SourceRequest {
        SourceRequest {
            platform: "imessage".into(),
            account_id: Some("imessage".into()),
            thread_id: format!("imessage:{thread}"),
            trigger_message_id: String::new(),
            before_ms,
            limit,
        }
    }

    fn source(dir: &TempDir) -> BundleConversationSource {
        BundleConversationSource::new(dir.path(), BundleFlavor::IMESSAGE)
    }

    #[tokio::test]
    async fn full_dm_with_owner_side_oldest_first() {
        let dir = TempDir::new().unwrap();
        write_bundle(&dir);
        let got = source(&dir)
            .fetch(&request(DM, i64::MAX, 50))
            .await
            .unwrap();
        let ids: Vec<_> = got.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "imessage:+15555550100:0",
                "imessage:+15555550100:1",
                "imessage:+15555550100:2",
                "imessage:+15555550100:3"
            ]
        );
        assert_eq!(
            got.iter().map(|m| m.from_me).collect::<Vec<_>>(),
            [false, true, false, true]
        );
        assert_eq!(got[1].sender, "me");
        assert_eq!(got[0].sender, DM);
        assert_eq!(got[2].body, "[photo]", "attachment location never leaks");
        assert_eq!(
            got[0].timestamp_ms,
            parse_source_timestamp_ms("2026-11-01T14:00:00Z").unwrap()
        );
    }

    #[tokio::test]
    async fn pages_by_before_and_keeps_the_newest() {
        let dir = TempDir::new().unwrap();
        write_bundle(&dir);
        let before = parse_source_timestamp_ms("2026-11-01T10:07:00-04:00").unwrap();
        let got = source(&dir).fetch(&request(DM, before, 2)).await.unwrap();
        let bodies: Vec<_> = got.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["yes, 7pm", "[photo]"]);
    }

    #[tokio::test]
    async fn group_names_members_the_exporter_knows() {
        let dir = TempDir::new().unwrap();
        write_bundle(&dir);
        let got = source(&dir)
            .fetch(&request(GROUP, i64::MAX, 50))
            .await
            .unwrap();
        let senders: Vec<_> = got.iter().map(|m| m.sender.as_str()).collect();
        assert_eq!(senders, ["Avery <+15555550101>", "+15555550102", "me"]);
    }

    #[tokio::test]
    async fn sms_chats_are_included() {
        let dir = TempDir::new().unwrap();
        write_bundle(&dir);
        let got = source(&dir)
            .fetch(&request(SMS, i64::MAX, 50))
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].body, "code is ready");
    }

    #[tokio::test]
    async fn scope_is_exact() {
        let dir = TempDir::new().unwrap();
        write_bundle(&dir);
        let src = source(&dir);
        let mut other_account = request(DM, i64::MAX, 50);
        other_account.account_id = Some("someone-else".into());
        assert!(src.fetch(&other_account).await.unwrap().is_empty());
        let mut other_prefix = request(DM, i64::MAX, 50);
        other_prefix.thread_id = DM.into();
        assert!(src.fetch(&other_prefix).await.unwrap().is_empty());
        assert!(src
            .fetch(&request("+15555550000", i64::MAX, 50))
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_directory_outside_the_bundle_is_refused() {
        let dir = TempDir::new().unwrap();
        write_bundle(&dir);
        let err = source(&dir)
            .fetch(&request("evil", i64::MAX, 50))
            .await
            .unwrap_err();
        assert!(matches!(err, SourceError::Unavailable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn missing_bundle_is_unavailable_not_a_panic() {
        let dir = TempDir::new().unwrap();
        let err = source(&dir)
            .fetch(&request(DM, i64::MAX, 50))
            .await
            .unwrap_err();
        assert!(matches!(err, SourceError::Unavailable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn rereads_a_conversation_only_after_it_changes() {
        let dir = TempDir::new().unwrap();
        write_bundle(&dir);
        let src = source(&dir);
        assert_eq!(
            src.fetch(&request(SMS, i64::MAX, 50)).await.unwrap().len(),
            1
        );
        assert_eq!(cached_conversations(&src), 1);
        assert_eq!(
            src.fetch(&request(SMS, i64::MAX, 50)).await.unwrap().len(),
            1
        );
        assert_eq!(cached_conversations(&src), 1);
        // The exporter appends; the new size invalidates the cached parse.
        let path = dir.path().join("conversations/Sms/messages.md");
        let mut md = std::fs::read_to_string(&path).unwrap();
        md.push_str("\n### [2026-11-03T12:05:00+00:00] me\nthanks\n");
        std::fs::write(&path, md).unwrap();
        let got = src.fetch(&request(SMS, i64::MAX, 50)).await.unwrap();
        assert_eq!(got.len(), 2);
        assert!(got[1].from_me);
        assert_eq!(cached_conversations(&src), 1);
    }
}
