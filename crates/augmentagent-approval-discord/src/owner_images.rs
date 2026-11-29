//! #2914 — owner Discord images: archive each one to S3 under
//! `owner-uploads/discord/<YYYY-MM-DD>/<msg_id>-<idx>.<ext>` (so a later "keep this"
//! has the original, not just a transcription), and delete the turn's
//! `aa-img-<msg_id>-*` temp files (images and `.name` sidecars) when the turn ends.
//!
//! The upload itself is the S3 signer in `augmentagent-channel-journal`, which sits above
//! this crate (it depends on channel-core, which depends on us), so the daemon installs
//! it with [`set_owner_image_uploader`] when a bucket is configured.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;

use chrono::NaiveDate;
use tracing::warn;

/// Upload `body` to `key` with `content_type`; resolves to the object's `s3://` URI.
pub type OwnerImageUploader = Box<
    dyn Fn(String, Vec<u8>, &'static str) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

static UPLOADER: OnceLock<OwnerImageUploader> = OnceLock::new();

/// Install the process's owner-image uploader (once; later calls are ignored).
/// Never installed (no bucket configured) means archiving is a silent no-op.
pub fn set_owner_image_uploader(uploader: OwnerImageUploader) -> bool {
    UPLOADER.set(uploader).is_ok()
}

/// Where `download_images` writes `aa-img-<msg_id>-<idx>.<ext>`.
pub(crate) const IMAGE_TMP_DIR: &str = "/tmp";
/// An upload that hangs must not hold the owner's turn: past this, the image is unarchived.
const UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) fn archive_key(msg_id: u64, idx: usize, ext: &str, date: NaiveDate) -> String {
    format!("owner-uploads/discord/{}/{msg_id}-{idx}.{ext}", date.format("%Y-%m-%d"))
}

/// Upload this turn's downloaded images. No uploader installed is a silent no-op.
/// Returns `(image path, s3 URI)` for each image that landed; failures are logged.
pub(crate) async fn archive_turn_images(images: &[PathBuf], msg_id: u64, date: NaiveDate) -> Vec<(PathBuf, String)> {
    archive_with(UPLOADER.get(), images, msg_id, date).await
}

async fn archive_with(
    uploader: Option<&OwnerImageUploader>,
    images: &[PathBuf],
    msg_id: u64,
    date: NaiveDate,
) -> Vec<(PathBuf, String)> {
    let Some(upload) = uploader else { return Vec::new() };
    archive_images(images, msg_id, date, upload).await
}

async fn archive_images<F, Fut>(images: &[PathBuf], msg_id: u64, date: NaiveDate, upload: F) -> Vec<(PathBuf, String)>
where
    F: Fn(String, Vec<u8>, &'static str) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let mut archived = Vec::new();
    for path in images {
        let Some((idx, ext)) = image_index_and_ext(path, msg_id) else {
            warn!("not archiving {}: not a turn image name", path.display());
            continue;
        };
        let body = match tokio::fs::read(path).await {
            Ok(body) => body,
            Err(e) => {
                warn!("not archiving {}: {e}", path.display());
                continue;
            }
        };
        let upload = upload(archive_key(msg_id, idx, &ext, date), body, content_type(&ext));
        match tokio::time::timeout(UPLOAD_TIMEOUT, upload).await {
            Ok(Ok(uri)) => archived.push((path.clone(), uri)),
            Ok(Err(e)) => warn!("archiving {} failed: {e}", path.display()),
            Err(_) => warn!("archiving {} timed out", path.display()),
        }
    }
    archived
}

/// `ARCHIVED: <uri>` on the line right after each archived image's `IMAGE: <path>` line.
pub(crate) fn annotate_archived(prompt: &str, archived: &[(PathBuf, String)]) -> String {
    let mut lines = Vec::new();
    for line in prompt.split('\n') {
        lines.push(line.to_string());
        let uri = line.strip_prefix("IMAGE: ").and_then(|p| archived.iter().find(|(path, _)| path.as_os_str() == p));
        if let Some((_, uri)) = uri {
            lines.push(format!("ARCHIVED: {uri}"));
        }
    }
    lines.join("\n")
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

fn image_index_and_ext(path: &Path, msg_id: u64) -> Option<(usize, String)> {
    let name = path.file_name()?.to_str()?;
    let (idx, ext) = name.strip_prefix(&format!("aa-img-{msg_id}-"))?.split_once('.')?;
    Some((idx.parse().ok()?, ext.to_string()))
}

fn content_type(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 29).unwrap()
    }

    #[test]
    fn archive_key_is_dated_message_index_and_extension() {
        assert_eq!(archive_key(42, 0, "jpg", date()), "owner-uploads/discord/2026-11-29/42-0.jpg");
    }

    #[tokio::test]
    async fn each_image_is_uploaded_under_its_key_and_a_failure_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let (ok, bad) = (dir.path().join("aa-img-42-0.jpg"), dir.path().join("aa-img-42-1.png"));
        std::fs::write(&ok, b"jpeg").unwrap();
        std::fs::write(&bad, b"png").unwrap();
        let calls = std::sync::Mutex::new(Vec::new());
        let got = archive_images(&[ok.clone(), bad.clone()], 42, date(), |key, body, ct| {
            calls.lock().unwrap().push((key.clone(), body, ct));
            async move {
                if key.ends_with(".png") { Err("503".into()) } else { Ok(format!("s3://b/{key}")) }
            }
        })
        .await;
        assert_eq!(got, vec![(ok, "s3://b/owner-uploads/discord/2026-11-29/42-0.jpg".to_string())]);
        let calls = calls.into_inner().unwrap();
        assert_eq!(calls[0], ("owner-uploads/discord/2026-11-29/42-0.jpg".into(), b"jpeg".to_vec(), "image/jpeg"));
        assert_eq!(calls[1].2, "image/png");
    }

    /// No bucket configured: the daemon installs no uploader, so nothing is read or
    /// uploaded and the prompt is unchanged.
    #[tokio::test]
    async fn without_a_bucket_nothing_is_uploaded_and_the_prompt_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("aa-img-42-0.jpg");
        std::fs::write(&image, b"jpeg").unwrap();
        let archived = archive_with(None, std::slice::from_ref(&image), 42, date()).await;
        assert!(archived.is_empty());
        let prompt = format!("look\n\nIMAGE: {}\n\nUse the Read tool.", image.display());
        assert_eq!(annotate_archived(&prompt, &archived), prompt);

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&calls);
        let installed: OwnerImageUploader = Box::new(move |key, _, _| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { Ok(format!("s3://b/{key}")) })
        });
        let archived = archive_with(Some(&installed), std::slice::from_ref(&image), 42, date()).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "an installed uploader is used");
        assert_eq!(archived[0].1, "s3://b/owner-uploads/discord/2026-11-29/42-0.jpg");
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
