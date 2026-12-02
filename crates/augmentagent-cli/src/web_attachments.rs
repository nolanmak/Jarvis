//! Files the owner attaches in the Jarvis Dashboard composer.
//!
//! The dashboard (`src/web/uploads.ts`) stages each file owner-only as
//! `<socket dir>/web-uploads/<id>` with `{name, mime, size}` in `<id>.json`,
//! and `turn.submit` names the ids. Here they go through the same
//! transport-neutral policy as Discord and Slack (`augmentagent_docs::inbound`):
//! [`load`] classifies each one when the turn is submitted, so the owner's
//! message records what was attached or skipped; [`prepare`] then writes the
//! accepted files to the opaque `/tmp/aa-{img,txt,doc}-<n>-<i>.<ext>` names the
//! ask agent may read, converts documents to text, and builds the prompt.
//! The staged upload is deleted once read, and the `/tmp` copies when the
//! turn ends. #995 — like Discord's, each file is also archived to S3 and
//! indexed (`owner_images`), so `augmentagent uploads` finds it in any later turn.

use std::path::{Path, PathBuf};

use augmentagent_docs::inbound::{self, InboundKind, RejectReason, Rejected, TextAttachment};
use augmentagent_docs::DocKind;
use augmentagent_store::web_chat::WebChatError;
use serde::Deserialize;

/// Files per message; the dashboard enforces the same.
pub const MAX_ATTACHMENTS: usize = 10;
pub const UPLOAD_DIR_NAME: &str = "web-uploads";
const MAX_META_BYTES: u64 = 4 * 1024;

/// Where the dashboard stages uploads: beside the web socket.
pub fn upload_dir(socket: &Path) -> PathBuf {
    socket
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .join(UPLOAD_DIR_NAME)
}

/// A staged upload id: a lowercase random (v4) UUID, so it is one safe path
/// component.
fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
        && uuid::Uuid::parse_str(id).is_ok_and(|u| u.get_version_num() == 4)
}

#[derive(Deserialize)]
struct Meta {
    name: String,
    #[serde(default)]
    mime: Option<String>,
}

/// One staged upload, classified.
#[derive(Debug, Clone)]
pub struct WebAttachment {
    pub id: String,
    pub name: String,
    pub mime: Option<String>,
    pub size: u64,
    pub kind: Result<InboundKind, RejectReason>,
}

/// An owner-only regular file of ours (never a symlink).
fn private_file(path: &Path) -> Option<std::fs::Metadata> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    let ours = meta.file_type().is_file()
        && meta.uid() == unsafe { libc::geteuid() }
        && meta.mode() & 0o077 == 0;
    ours.then_some(meta)
}

fn bad(message: &str) -> WebChatError {
    WebChatError::BadRequest(message.to_string())
}

/// Read and classify the staged uploads `ids`, in order, without consuming
/// them. Any id that is malformed, missing or not ours is a bad request.
pub fn load(dir: Option<&Path>, ids: &[String]) -> Result<Vec<WebAttachment>, WebChatError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let dir = dir.ok_or_else(|| bad("attachments are not available"))?;
    if ids.len() > MAX_ATTACHMENTS {
        return Err(bad(&format!("at most {MAX_ATTACHMENTS} files per message")));
    }
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if !valid_id(id) || out.iter().any(|a: &WebAttachment| &a.id == id) {
            return Err(bad("attachments must be distinct upload ids"));
        }
        let unavailable = || bad("an attached file is no longer available; attach it again");
        let data = private_file(&dir.join(id)).ok_or_else(unavailable)?;
        let meta_path = dir.join(format!("{id}.json"));
        let meta_len = private_file(&meta_path).ok_or_else(unavailable)?.len();
        if meta_len > MAX_META_BYTES {
            return Err(unavailable());
        }
        let meta: Meta = std::fs::read(&meta_path)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .ok_or_else(unavailable)?;
        let name = inbound::display_filename(&meta.name).ok_or_else(unavailable)?;
        let size = data.len();
        let kind = inbound::classify(&name, meta.mime.as_deref(), size);
        out.push(WebAttachment {
            id: id.clone(),
            name,
            mime: meta.mime,
            size,
            kind,
        });
    }
    Ok(out)
}

/// The owner message the thread log shows: their text, then one line naming
/// the attached files, then the shared "skipped" footer for refused ones.
pub fn owner_text(text: &str, attachments: &[WebAttachment]) -> String {
    if attachments.is_empty() {
        return text.to_string();
    }
    let mut lines: Vec<String> = Vec::new();
    let accepted: Vec<&str> = attachments
        .iter()
        .filter(|a| a.kind.is_ok())
        .map(|a| a.name.as_str())
        .collect();
    if !accepted.is_empty() {
        lines.push(format!("\u{1F4CE} {}", accepted.join(" \u{B7} ")));
    }
    let rejected: Vec<Rejected> = attachments
        .iter()
        .filter_map(|a| {
            a.kind.clone().err().map(|reason| Rejected {
                filename: a.name.clone(),
                reason,
            })
        })
        .collect();
    lines.extend(inbound::format_rejection_footer(&rejected));
    let footer = lines.join("\n");
    let text = text.trim_end();
    if text.trim().is_empty() {
        footer
    } else {
        format!("{text}\n\n{footer}")
    }
}

/// A turn's attachments on disk; dropping it deletes them.
#[derive(Default)]
pub struct Prepared {
    pub prompt: String,
    files: Vec<tempfile::TempPath>,
}

impl Prepared {
    #[cfg(test)]
    pub fn paths(&self) -> Vec<PathBuf> {
        self.files.iter().map(|p| p.to_path_buf()).collect()
    }
}

/// The number in this turn's `/tmp/aa-*-<n>-<i>` names: the UUIDv7 turn id's
/// first 64 bits (timestamp and randomness), so turns never share a name.
pub fn turn_seq(turn_id: &str) -> u64 {
    let hex: String = turn_id.chars().filter(|c| *c != '-').take(16).collect();
    u64::from_str_radix(&hex, 16).unwrap_or_else(|_| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or_default()
    })
}

async fn write_owned(prepared: &mut Prepared, path: &Path, bytes: &[u8], original: &str) -> std::io::Result<()> {
    inbound::write_private_attachment(path, bytes).await?;
    prepared.files.push(tempfile::TempPath::try_from_path(path)?);
    if inbound::record_original_name(path, original).await.is_ok() {
        let sidecar = inbound::original_name_sidecar(path);
        if sidecar.exists() {
            prepared.files.push(tempfile::TempPath::try_from_path(sidecar)?);
        }
    }
    Ok(())
}

fn doc_ext(kind: DocKind) -> &'static str {
    match kind {
        DocKind::Pdf => "pdf",
        DocKind::Docx => "docx",
        DocKind::Doc => "doc",
    }
}

/// Consume the staged uploads and build the turn's prompt: `text` plus the
/// shared attachment block, with notes for documents and anything that
/// could not be read. Reads from `dir`, writes to `tmp` (`/tmp` in serve).
pub async fn prepare(
    dir: &Path,
    tmp: &Path,
    thread_id: &str,
    seq: u64,
    text: &str,
    attachments: &[WebAttachment],
) -> Prepared {
    use augmentagent_approval_discord::owner_images::{FileKind, OwnerFile};
    let mut owner_files: Vec<OwnerFile> = Vec::new();
    let mut prepared = Prepared::default();
    let mut images = Vec::new();
    let mut texts: Vec<TextAttachment> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    let ocr = attachments
        .iter()
        .any(|a| matches!(a.kind, Ok(InboundKind::Doc(_))))
        .then(augmentagent_docs::OcrClient::from_env)
        .flatten();
    for (idx, att) in attachments.iter().enumerate() {
        let staged = dir.join(&att.id);
        let bytes = tokio::fs::read(&staged).await;
        let _ = tokio::fs::remove_file(&staged).await;
        let _ = tokio::fs::remove_file(dir.join(format!("{}.json", att.id))).await;
        let Ok(kind) = att.kind.clone() else { continue };
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!(error = %e, "web attachment could not be read");
                notices.push(format!("The attached file {:?} could not be read; ask the owner to attach it again.", att.name));
                continue;
            }
        };
        let ext = inbound::extension_for(&att.name, att.mime.as_deref());
        let result = match kind {
            InboundKind::Image => {
                let path = tmp.join(format!("aa-img-{seq}-{idx}.{ext}"));
                let r = write_owned(&mut prepared, &path, &bytes, &att.name).await;
                if r.is_ok() {
                    owner_files.push(OwnerFile { path: path.clone(), name: att.name.clone(), kind: FileKind::Image });
                    images.push(path);
                }
                r
            }
            InboundKind::Text => {
                let path = tmp.join(format!("aa-txt-{seq}-{idx}.{ext}"));
                let (head, truncated) = inbound::truncate_text_bytes(&bytes);
                let r = write_owned(&mut prepared, &path, head, &att.name).await;
                if r.is_ok() {
                    owner_files.push(OwnerFile { path: path.clone(), name: att.name.clone(), kind: FileKind::Text });
                    texts.push(TextAttachment {
                        path,
                        truncated,
                        original_size: bytes.len() as u64,
                        note: None,
                    });
                }
                r
            }
            InboundKind::Doc(doc) => {
                let original = tmp.join(format!("aa-doc-{seq}-{idx}.{}", doc_ext(doc)));
                let r = write_owned(&mut prepared, &original, &bytes, &att.name).await;
                if r.is_ok() {
                    owner_files.push(OwnerFile { path: original.clone(), name: att.name.clone(), kind: FileKind::Document });
                    notices.push(format!(
                        "Owner-supplied original {:?}: {}. Pass this original path directly to gmail --attach; never re-render the extraction.",
                        att.name,
                        original.display()
                    ));
                    match augmentagent_docs::extract_text(doc, &original, ocr.as_ref()).await {
                        Ok(extracted) => {
                            let out = tmp.join(format!("aa-doc-{seq}-{idx}.txt"));
                            let (head, truncated) = inbound::truncate_text_bytes(extracted.text.as_bytes());
                            match write_owned(&mut prepared, &out, head, &att.name).await {
                                Ok(()) => texts.push(TextAttachment {
                                    path: out,
                                    truncated,
                                    original_size: extracted.text.len() as u64,
                                    note: extracted.ocr.note(),
                                }),
                                Err(e) => notices.push(format!("Text extraction could not be saved: {e}. The original remains readable.")),
                            }
                        }
                        Err(e) => notices.push(format!(
                            "Text extraction failed for {:?}: {e:#}. The original remains readable.",
                            att.name
                        )),
                    }
                }
                r
            }
        };
        if let Err(e) = result {
            tracing::warn!(error = %e, "web attachment could not be written");
            notices.push(format!("The attached file {:?} could not be saved for reading.", att.name));
        }
    }
    let conversation = format!("web:{thread_id}");
    let source = augmentagent_approval_discord::owner_images::TurnSource {
        surface: "web",
        conversation: &conversation,
        turn: seq,
        date: chrono::Utc::now()
            .with_timezone(&augmentagent_approval_discord::timeparse::owner_zone())
            .date_naive(),
    };
    let archived = augmentagent_approval_discord::owner_images::archive_owner_files(&source, &owner_files).await;
    let mut prompt = augmentagent_approval_discord::owner_images::annotate_archived(
        &inbound::build_prompt(text, &images, &texts),
        &archived,
    );
    if !notices.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&notices.join("\n"));
    }
    prepared.prompt = prompt;
    prepared
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const A: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
    const B: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
    const C: &str = "16fd2706-8baf-433b-82eb-8c7fada847da";

    fn stage(dir: &Path, id: &str, name: &str, mime: &str, bytes: &[u8]) {
        let write = |p: PathBuf, b: &[u8]| {
            std::fs::write(&p, b).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        write(dir.join(id), bytes);
        write(
            dir.join(format!("{id}.json")),
            serde_json::json!({"name": name, "mime": mime, "size": bytes.len()}).to_string().as_bytes(),
        );
    }

    #[test]
    fn upload_dir_sits_beside_the_socket() {
        assert_eq!(upload_dir(Path::new("/run/jarvis/web.sock")), PathBuf::from("/run/jarvis/web-uploads"));
    }

    #[test]
    fn load_classifies_and_refuses_bad_ids() {
        let dir = tempfile::tempdir().unwrap();
        stage(dir.path(), A, "shot.png", "image/png", b"png");
        stage(dir.path(), B, "notes.md", "text/markdown", b"# hi");
        stage(dir.path(), C, "id_rsa.pem", "application/x-pem-file", b"k");
        let ids = [A, B, C].map(String::from);
        let got = load(Some(dir.path()), &ids).unwrap();
        assert_eq!(got.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["shot.png", "notes.md", "id_rsa.pem"]);
        assert_eq!(got[0].kind, Ok(InboundKind::Image));
        assert_eq!(got[1].kind, Ok(InboundKind::Text));
        assert_eq!(got[2].kind, Err(RejectReason::SecurityDenylist));
        assert_eq!(got[1].size, 4);

        for bad_ids in [
            vec!["../etc/passwd".to_string()],
            vec!["0193a000-0000-7000-8000-000000000000".to_string()], // v7, not an upload id
            vec![A.to_string(), A.to_string()],
            vec!["9b2d1e4c-1a7f-4c3e-8d2b-5f6a7b8c9d0e".to_string()], // well-formed but missing
        ] {
            assert!(matches!(load(Some(dir.path()), &bad_ids), Err(WebChatError::BadRequest(_))), "{bad_ids:?}");
        }
        assert!(matches!(load(None, &ids), Err(WebChatError::BadRequest(_))));
        assert!(load(None, &[]).unwrap().is_empty());
    }

    #[test]
    fn load_refuses_a_file_others_can_read() {
        let dir = tempfile::tempdir().unwrap();
        stage(dir.path(), A, "a.png", "image/png", b"png");
        std::fs::set_permissions(dir.path().join(A), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(Some(dir.path()), &[A.to_string()]).is_err());
    }

    #[test]
    fn owner_text_lists_files_and_skips() {
        let att = |name: &str, kind| WebAttachment { id: A.into(), name: name.into(), mime: None, size: 1, kind };
        let atts = [
            att("a.png", Ok(InboundKind::Image)),
            att("b.pdf", Ok(InboundKind::Doc(DocKind::Pdf))),
            att("k.pem", Err(RejectReason::SecurityDenylist)),
        ];
        assert_eq!(owner_text("look", &atts), "look\n\n\u{1F4CE} a.png \u{B7} b.pdf\n\u{26A0}\u{FE0F} skipped: k.pem (security)");
        assert_eq!(owner_text("  ", &atts[..1]), "\u{1F4CE} a.png");
        assert_eq!(owner_text("plain", &[]), "plain");
    }

    #[test]
    fn turn_seq_is_the_turn_ids_leading_bits() {
        assert_eq!(turn_seq("0193a000-0000-7000-8000-000000000001"), 0x0193_a000_0000_7000);
    }

    #[tokio::test]
    async fn prepare_builds_the_shared_prompt_and_cleans_up() {
        let staging = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        stage(staging.path(), A, "shot.png", "image/png", b"png");
        stage(staging.path(), B, "notes.md", "text/markdown", b"# hi");
        stage(staging.path(), C, "k.pem", "application/x-pem-file", b"k");
        let atts = load(Some(staging.path()), &[A, B, C].map(String::from)).unwrap();
        let prepared = prepare(staging.path(), tmp.path(), "t1", 42, "what is this?", &atts).await;

        let img = tmp.path().join("aa-img-42-0.png");
        let txt = tmp.path().join("aa-txt-42-1.md");
        assert_eq!(std::fs::read(&img).unwrap(), b"png");
        assert_eq!(std::fs::read(&txt).unwrap(), b"# hi");
        assert_eq!(inbound::recorded_original_name(&img).as_deref(), Some("shot.png"));
        assert!(prepared.prompt.starts_with("what is this?\n\n"));
        assert!(prepared.prompt.contains(&format!("IMAGE: {}", img.display())));
        assert!(prepared.prompt.contains(&format!("- {}", txt.display())));
        assert!(!prepared.prompt.contains("k.pem"), "a refused file never reaches the model");
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0, "staged uploads are consumed");

        let written = prepared.paths();
        assert!(written.contains(&img) && written.contains(&txt));
        drop(prepared);
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "turn files are deleted with the turn");
    }

    #[tokio::test]
    async fn prepare_notes_an_upload_that_vanished() {
        let staging = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        stage(staging.path(), A, "shot.png", "image/png", b"png");
        let atts = load(Some(staging.path()), &[A.to_string()]).unwrap();
        std::fs::remove_file(staging.path().join(A)).unwrap();
        let prepared = prepare(staging.path(), tmp.path(), "t1", 7, "", &atts).await;
        assert!(prepared.prompt.contains("\"shot.png\" could not be read"), "{}", prepared.prompt);
    }
}
