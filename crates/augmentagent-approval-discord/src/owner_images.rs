//! #2914 — owner Discord images: archive each one to S3 under
//! `owner-uploads/discord/<YYYY-MM-DD>/<msg_id>-<idx>.<ext>` (so a later "keep this"
//! has the original, not just a transcription), and delete the turn's
//! `aa-img-<msg_id>-*` temp files (images and `.name` sidecars) when the turn ends.
//!
//! #995 — every owner file is kept, not only images, and on every surface
//! (Discord and the Jarvis Dashboard): text files and document originals go
//! under `owner-uploads/<surface>/<day>/<turn>-<kind>-<NN-name>`. Each archived
//! file is also appended to a local index ([`UploadRecord`], one JSON line
//! per file), so `augmentagent uploads list` can find a file from any later
//! turn, after the `/tmp` copy and the chat session are gone, and
//! `augmentagent uploads fetch` brings it back.
//!
//! The upload itself is the S3 signer in `augmentagent-channel-journal`, which sits above
//! this crate (it depends on channel-core, which depends on us), so the daemon installs
//! it with [`set_owner_upload_archive`] when a bucket is configured.

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Upload `body` to `key` with `content_type`; resolves to the object's `s3://` URI.
pub type OwnerImageUploader = Box<
    dyn Fn(String, Vec<u8>, &'static str) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

struct Archive {
    upload: OwnerImageUploader,
    /// The JSON-lines index of archived files; `None` keeps no index.
    index: Option<PathBuf>,
}

static ARCHIVE: OnceLock<Archive> = OnceLock::new();

/// Install the process's owner-upload archive (once; later calls are ignored).
/// Never installed (no bucket configured) means archiving is a silent no-op.
pub fn set_owner_upload_archive(uploader: OwnerImageUploader, index: Option<PathBuf>) -> bool {
    ARCHIVE.set(Archive { upload: uploader, index }).is_ok()
}

/// The installed archive's index file, if any.
pub fn archive_index() -> Option<&'static Path> {
    ARCHIVE.get().and_then(|a| a.index.as_deref())
}

/// Where `download_images` writes `aa-img-<msg_id>-<idx>.<ext>`.
pub(crate) const IMAGE_TMP_DIR: &str = "/tmp";
/// An upload that hangs must not hold the owner's turn: past this, the file is unarchived.
const UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// What an owner file is, for its key and the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    Image,
    Text,
    Document,
}

impl FileKind {
    fn as_str(self) -> &'static str {
        match self {
            FileKind::Image => "image",
            FileKind::Text => "text",
            FileKind::Document => "document",
        }
    }
}

/// One file of a turn to archive: where it is on disk and the owner's name for it.
#[derive(Debug, Clone)]
pub struct OwnerFile {
    pub path: PathBuf,
    pub name: String,
    pub kind: FileKind,
}

/// Which turn the files came from.
#[derive(Debug, Clone)]
pub struct TurnSource<'a> {
    /// `discord` or `web`.
    pub surface: &'a str,
    /// The conversation key: the Discord channel id, or `web:<thread id>`.
    pub conversation: &'a str,
    /// The turn's number in `/tmp` names: the Discord message id, or the web turn's.
    pub turn: u64,
    pub date: NaiveDate,
}

/// One archived file in the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadRecord {
    /// Unix milliseconds.
    pub at: i64,
    pub surface: String,
    pub conversation: String,
    pub turn: String,
    pub kind: FileKind,
    pub name: String,
    pub size: u64,
    pub uri: String,
}

/// A key-safe form of `name`: `[A-Za-z0-9._-]` only, at most 80 bytes.
fn key_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        let c = if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' };
        if !(c == '_' && out.ends_with('_')) {
            out.push(c);
        }
    }
    let out = out.trim_start_matches('.').to_string();
    let mut out: String = out.chars().take(80).collect();
    if out.is_empty() {
        out.push_str("file");
    }
    out
}

/// Images keep #2914's `<turn>-<idx>.<ext>`; text and documents carry their kind
/// and the owner's (key-safe) name, so a listing is readable.
pub(crate) fn file_key(src: &TurnSource<'_>, idx: usize, file: &OwnerFile) -> String {
    let day = src.date.format("%Y-%m-%d");
    let (surface, turn) = (src.surface, src.turn);
    match file.kind {
        FileKind::Image => {
            let ext = file.path.extension().and_then(|e| e.to_str()).unwrap_or("bin").to_ascii_lowercase();
            format!("owner-uploads/{surface}/{day}/{turn}-{idx}.{ext}")
        }
        kind => format!("owner-uploads/{surface}/{day}/{turn}-{}-{idx:02}-{}", kind.as_str(), key_name(&file.name)),
    }
}

/// Upload this turn's files and index each one that landed. No archive installed
/// is a silent no-op. Returns `(path, s3 URI)` per archived file; failures are logged.
pub async fn archive_owner_files(src: &TurnSource<'_>, files: &[OwnerFile]) -> Vec<(PathBuf, String)> {
    let Some(archive) = ARCHIVE.get() else { return Vec::new() };
    let archived = archive_files(src, files, &archive.upload).await;
    if let Some(index) = &archive.index {
        append_records(index, &records(src, files, &archived));
    }
    archived
}

async fn archive_files<F, Fut>(src: &TurnSource<'_>, files: &[OwnerFile], upload: F) -> Vec<(PathBuf, String)>
where
    F: Fn(String, Vec<u8>, &'static str) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let mut archived = Vec::new();
    for (idx, file) in files.iter().enumerate() {
        let ext = Path::new(&file.name)
            .extension()
            .or_else(|| file.path.extension())
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        // Images are numbered among images, as on Discord; the rest by position.
        let idx = match file.kind {
            FileKind::Image => files[..idx].iter().filter(|f| f.kind == FileKind::Image).count(),
            _ => idx,
        };
        let key = file_key(src, idx, file);
        if let Some(uri) = upload_one(&file.path, key, content_type(&ext), &upload).await {
            archived.push((file.path.clone(), uri));
        }
    }
    archived
}

async fn upload_one<F, Fut>(path: &Path, key: String, content_type: &'static str, upload: &F) -> Option<String>
where
    F: Fn(String, Vec<u8>, &'static str) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let body = match tokio::fs::read(path).await {
        Ok(body) => body,
        Err(e) => {
            warn!("not archiving {}: {e}", path.display());
            return None;
        }
    };
    match tokio::time::timeout(UPLOAD_TIMEOUT, upload(key, body, content_type)).await {
        Ok(Ok(uri)) => Some(uri),
        Ok(Err(e)) => {
            warn!("archiving {} failed: {e}", path.display());
            None
        }
        Err(_) => {
            warn!("archiving {} timed out", path.display());
            None
        }
    }
}

fn records(src: &TurnSource<'_>, files: &[OwnerFile], archived: &[(PathBuf, String)]) -> Vec<UploadRecord> {
    let at = chrono::Utc::now().timestamp_millis();
    archived
        .iter()
        .filter_map(|(path, uri)| {
            let file = files.iter().find(|f| &f.path == path)?;
            Some(UploadRecord {
                at,
                surface: src.surface.to_string(),
                conversation: src.conversation.to_string(),
                turn: src.turn.to_string(),
                kind: file.kind,
                name: file.name.clone(),
                size: std::fs::metadata(path).map(|m| m.len()).unwrap_or_default(),
                uri: uri.clone(),
            })
        })
        .collect()
}

/// Append `records` to the index, owner-only. Best-effort: a failure is logged.
pub fn append_records(index: &Path, records: &[UploadRecord]) {
    if records.is_empty() {
        return;
    }
    let mut lines = String::new();
    for r in records {
        if let Ok(line) = serde_json::to_string(r) {
            lines.push_str(&line);
            lines.push('\n');
        }
    }
    let write = || -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(parent) = index.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(index)?;
        f.write_all(lines.as_bytes())
    };
    if let Err(e) = write() {
        warn!("owner upload index {} not updated: {e}", index.display());
    }
}

/// Every record in the index, oldest first; unreadable lines are skipped.
pub fn read_records(index: &Path) -> Vec<UploadRecord> {
    let Ok(raw) = std::fs::read_to_string(index) else { return Vec::new() };
    raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// The archived copy of `name` from `surface` turn `turn`, if one was indexed.
pub fn find_archived(index: &Path, surface: &str, turn: u64, name: &str) -> Option<String> {
    let turn = turn.to_string();
    read_records(index)
        .into_iter()
        .rev()
        .find(|r| r.surface == surface && r.turn == turn && r.name == name)
        .map(|r| r.uri)
}

/// `ARCHIVED: <uri>` on the line right after each archived file's prompt line
/// (`IMAGE: <path>` or `- <path>…`); a file the prompt does not name (a document
/// original) gets `ARCHIVED: <uri> (original of <path>)` at the end.
pub fn annotate_archived(prompt: &str, archived: &[(PathBuf, String)]) -> String {
    let mut lines = Vec::new();
    let mut named = Vec::new();
    for line in prompt.split('\n') {
        lines.push(line.to_string());
        let path = line
            .strip_prefix("IMAGE: ")
            .or_else(|| line.strip_prefix("- ").map(|rest| rest.split("  (").next().unwrap_or(rest)));
        let hit = path.and_then(|p| archived.iter().find(|(path, _)| path.as_os_str() == p));
        if let Some((path, uri)) = hit {
            lines.push(format!("ARCHIVED: {uri}"));
            named.push(path.clone());
        }
    }
    let mut out = lines.join("\n");
    for (path, uri) in archived.iter().filter(|(p, _)| !named.contains(p)) {
        out.push_str(&format!("\nARCHIVED: {uri} (original of {})", path.display()));
    }
    out
}

/// Deletes the turn's `aa-img-<msg_id>-*` files under `dir` when dropped, so every exit
/// of the turn (answer, error, early return, panic) cleans up.
pub(crate) struct TurnImageCleanup {
    dir: PathBuf,
    msg_id: u64,
}

impl TurnImageCleanup {
    pub(crate) fn new(dir: impl Into<PathBuf>, msg_id: u64) -> Self {
        Self { dir: dir.into(), msg_id }
    }
}

impl Drop for TurnImageCleanup {
    fn drop(&mut self) {
        remove_turn_images(&self.dir, self.msg_id);
    }
}

fn remove_turn_images(dir: &Path, msg_id: u64) {
    let prefix = format!("aa-img-{msg_id}-");
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(|n| n.starts_with(&prefix)) {
            // `remove_file` unlinks a symlink itself, never its target.
            if let Err(e) = std::fs::remove_file(entry.path()) {
                warn!("failed to remove tempfile {}: {e}", entry.path().display());
            }
        }
    }
}

fn content_type(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "doc" => "application/msword",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "txt" | "log" | "rst" | "yaml" | "yml" | "toml" | "xml" | "tsv" => "text/plain",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 29).unwrap()
    }

    fn src(surface: &str) -> TurnSource<'_> {
        TurnSource { surface, conversation: "c1", turn: 42, date: date() }
    }

    fn file(path: &Path, name: &str, kind: FileKind) -> OwnerFile {
        OwnerFile { path: path.to_path_buf(), name: name.into(), kind }
    }

    #[test]
    fn keys_keep_the_image_shape_and_name_other_files() {
        let img = file(Path::new("/tmp/aa-img-42-0.jpg"), "IMG 1.JPG", FileKind::Image);
        assert_eq!(file_key(&src("discord"), 0, &img), "owner-uploads/discord/2026-11-29/42-0.jpg");
        let doc = file(Path::new("/tmp/aa-doc-42-9.pdf"), "../Q3 board/deck ü.pdf", FileKind::Document);
        assert_eq!(file_key(&src("web"), 1, &doc), "owner-uploads/web/2026-11-29/42-document-01-_Q3_board_deck_.pdf");
        assert_eq!(key_name("..."), "file");
    }

    #[tokio::test]
    async fn every_kind_is_uploaded_with_its_type_and_a_failure_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ["aa-img-42-0.jpg", "aa-txt-42-0.md", "aa-doc-42-7.pdf", "aa-img-42-1.png"].map(|n| dir.path().join(n));
        for p in &paths {
            std::fs::write(p, b"x").unwrap();
        }
        let files = vec![
            file(&paths[0], "a.jpg", FileKind::Image),
            file(&paths[1], "notes.md", FileKind::Text),
            file(&paths[2], "deck.pdf", FileKind::Document),
            file(&paths[3], "b.png", FileKind::Image),
        ];
        let calls = std::sync::Mutex::new(Vec::new());
        let got = archive_files(&src("discord"), &files, |key, _body, ct| {
            calls.lock().unwrap().push((key.clone(), ct));
            async move { if key.ends_with(".png") { Err("503".into()) } else { Ok(format!("s3://b/{key}")) } }
        })
        .await;
        let calls = calls.into_inner().unwrap();
        assert_eq!(calls, vec![
            ("owner-uploads/discord/2026-11-29/42-0.jpg".to_string(), "image/jpeg"),
            ("owner-uploads/discord/2026-11-29/42-text-01-notes.md".to_string(), "text/markdown"),
            ("owner-uploads/discord/2026-11-29/42-document-02-deck.pdf".to_string(), "application/pdf"),
            ("owner-uploads/discord/2026-11-29/42-1.png".to_string(), "image/png"),
        ]);
        assert_eq!(got.len(), 3, "the failed upload is skipped");
    }

    #[test]
    fn the_index_round_trips_and_finds_a_turns_file() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("state/owner-uploads.jsonl");
        let p = dir.path().join("aa-doc-42-0.pdf");
        std::fs::write(&p, b"pdf!").unwrap();
        let files = [file(&p, "deck.pdf", FileKind::Document)];
        let recs = records(&src("discord"), &files, &[(p.clone(), "s3://b/k".into())]);
        append_records(&index, &recs);
        append_records(&index, &[]);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&index).unwrap().permissions().mode() & 0o777, 0o600);
        let back = read_records(&index);
        assert_eq!(back, recs);
        assert_eq!((back[0].size, back[0].kind, back[0].turn.as_str()), (4, FileKind::Document, "42"));
        assert_eq!(find_archived(&index, "discord", 42, "deck.pdf").as_deref(), Some("s3://b/k"));
        assert_eq!(find_archived(&index, "web", 42, "deck.pdf"), None);
        assert!(read_records(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn archived_uris_follow_their_prompt_lines_and_originals_go_last() {
        let archived = vec![
            (PathBuf::from("/tmp/aa-img-42-0.jpg"), "s3://b/i".to_string()),
            (PathBuf::from("/tmp/aa-txt-42-0.md"), "s3://b/t".to_string()),
            (PathBuf::from("/tmp/aa-doc-42-9.pdf"), "s3://b/d".to_string()),
        ];
        let prompt = "look\nIMAGE: /tmp/aa-img-42-0.jpg\n- /tmp/aa-txt-42-0.md  (TRUNCATED)\nend";
        assert_eq!(
            annotate_archived(prompt, &archived),
            "look\nIMAGE: /tmp/aa-img-42-0.jpg\nARCHIVED: s3://b/i\n- /tmp/aa-txt-42-0.md  (TRUNCATED)\nARCHIVED: s3://b/t\nend\nARCHIVED: s3://b/d (original of /tmp/aa-doc-42-9.pdf)"
        );
        assert_eq!(annotate_archived(prompt, &[]), prompt, "nothing archived, prompt unchanged");
    }

    /// No bucket configured: nothing is installed, so nothing is uploaded.
    #[tokio::test]
    async fn without_an_archive_nothing_is_uploaded() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("aa-img-42-0.jpg");
        std::fs::write(&image, b"jpeg").unwrap();
        assert!(archive_owner_files(&src("discord"), &[file(&image, "a.jpg", FileKind::Image)]).await.is_empty());
    }

    #[test]
    fn a_turn_s_image_files_and_sidecars_are_removed_on_success_and_on_error() {
        fn turn(dir: &Path, msg_id: u64, fail: bool) -> Result<(), String> {
            let _cleanup = TurnImageCleanup::new(dir, msg_id);
            if fail { Err("reasoner failed".into()) } else { Ok(()) }
        }
        let dir = tempfile::tempdir().unwrap();
        let names = ["aa-img-42-0.jpg", "aa-img-42-0.jpg.name", "aa-img-42-1.png", "aa-img-7-0.jpg", "aa-img-7-0.jpg.name"];
        for n in names.iter().chain(&["aa-img-420-0.jpg", "aa-txt-42-0.md"]) {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        turn(dir.path(), 42, false).unwrap();
        turn(dir.path(), 7, true).unwrap_err();
        for n in names {
            assert!(!dir.path().join(n).exists(), "{n} should be removed");
        }
        assert!(dir.path().join("aa-img-420-0.jpg").exists(), "another turn's image stays");
        assert!(dir.path().join("aa-txt-42-0.md").exists(), "only image files are this guard's");
    }
}
