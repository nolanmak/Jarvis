//! Wiki page touches (#3094). Read/write/search call sites report which page
//! they touched through an injected [`TouchSink`]; the daemon wires the sink
//! to the store's `wiki_touches` table. Touches are best effort: a failing or
//! panicking sink never fails the read, write or search that emitted it.
use std::path::Path;
use std::time::SystemTime;

use augmentagent_store::Store;

/// Search hits reported per query.
pub const SEARCH_HIT_TOUCH_CAP: usize = 10;
/// Pages reported per ingest pass, so a bulk rewrite stays bounded.
pub const INGEST_WRITE_TOUCH_CAP: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchKind {
    Read,
    Write,
    SearchHit,
}

impl TouchKind {
    /// Value stored in `wiki_touches.kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::SearchHit => "search_hit",
        }
    }
}

/// One touch: a wiki-relative page path and a short actor code (`ingest`,
/// `wiki_ask`, `phone_memory`, `loop:<id>`, ...). Never message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TouchEvent {
    pub path: String,
    pub kind: TouchKind,
    pub actor: String,
}

impl TouchEvent {
    pub fn new(path: impl Into<String>, kind: TouchKind, actor: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind,
            actor: actor.into(),
        }
    }
}

/// Injected touch callback, same shape as [`crate::index::FirstSeenResolver`].
pub type TouchSink<'a> = &'a (dyn Fn(TouchEvent) + 'a);

/// Deliver `event`, swallowing a panicking sink.
pub fn emit(sink: TouchSink, event: TouchEvent) {
    let delivered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(event)));
    if delivered.is_err() {
        tracing::debug!(target: "wiki.touch", "wiki touch sink panicked; touch dropped");
    }
}

/// Record `event` in the store, logging (never returning) a failure. The
/// daemon's sinks are closures over this.
pub fn record(store: &Store, event: TouchEvent) {
    if let Err(error) = store.record_wiki_touch(&event.path, event.kind.as_str(), &event.actor) {
        tracing::debug!(target: "wiki.touch", %error, "wiki touch not recorded");
    }
}

/// Wiki-relative `.md` pages under `root` modified at or after `since`,
/// skipping `index.md`/`log.md`, dot directories and symlinks. Bounded by
/// [`INGEST_WRITE_TOUCH_CAP`]; used to attribute an ingest pass's writes.
pub fn pages_modified_since(root: &Path, since: SystemTime) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    let mut visited = 0;
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 20_000 || out.len() >= INGEST_WRITE_TOUCH_CAP {
                return out;
            }
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if meta.file_type().is_symlink() || name.starts_with('.') {
                continue;
            }
            if meta.is_dir() {
                pending.push(path);
            } else if name.ends_with(".md")
                && !matches!(name.as_ref(), "index.md" | "log.md")
                && meta.modified().is_ok_and(|m| m >= since)
            {
                if let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_string_lossy().into_owned());
                }
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panicking_sink_is_swallowed() {
        let sink = |_: TouchEvent| panic!("sink down");
        emit(
            &sink,
            TouchEvent::new("people/a.md", TouchKind::Read, "wiki_ask"),
        );
    }

    #[test]
    fn finds_recently_modified_pages_only() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("people")).unwrap();
        std::fs::write(root.path().join("people/old.md"), "old").unwrap();
        let since = SystemTime::now() + std::time::Duration::from_secs(3600);
        assert!(pages_modified_since(root.path(), since).is_empty());
        let since = SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::write(root.path().join("people/new.md"), "new").unwrap();
        std::fs::write(root.path().join("index.md"), "idx").unwrap();
        assert_eq!(
            pages_modified_since(root.path(), since),
            ["people/new.md", "people/old.md"]
        );
    }
}
