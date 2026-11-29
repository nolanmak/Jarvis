//! #888 — allowlisted, size-capped download of one iMessage attachment (the
//! `s3://<bucket>/conversations/<dir>/attachments/<id>-<name>` pointer on a bundle
//! `[attachment: …]` line) by `augmentagent imessage fetch-attachment` into the ask
//! session's own dir under [`ATTACHMENT_TMP_ROOT`]. Enforced here: the pre-network bucket/prefix
//! allowlist, the streamed [`MAX_ATTACHMENT_BYTES`] cap, private (verified) temp dirs, the cleanup.
//!
//! #1061 — Apple Notes attachments (`s3://<bucket>/notes/<uuid>/<att>-<name>`) ride the same
//! machinery via [`AttachmentSource::from_notes_env`]: only the env prefix and the default key
//! prefix differ. [`ATTACHMENT_TMP_ROOT`] is the shared per-ask-session scratch dir for both
//! channels on purpose — it is the one `/tmp` root the scope guard admits for `Read`, so a second
//! root would need a second carve-out in the guard and in the Codex bridge for no benefit.
//!
//! #2914 — the one write: [`AttachmentSource::put`] archives an owner upload under
//! [`OWNER_UPLOAD_PREFIX`], behind the same pre-network allowlist as reads, SSE-S3 at rest.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_sigv4::http_request::{
    sign, PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest,
    SigningSettings, UriPathNormalizationMode,
};
use aws_sigv4::sign::v4;
use md5::{Digest, Md5};
use thiserror::Error;
use tokio::io::AsyncWriteExt;

/// One `<pid>-<nanos>` dir per ask session (`ask_opts` mints it as
/// `$AUGMENTAGENT_IMESSAGE_TMP_DIR`; the scope guard admits Reads only there).
pub const ATTACHMENT_TMP_ROOT: &str = "/tmp/aa-imsg";
pub const SESSION_DIR_ENV: &str = "AUGMENTAGENT_IMESSAGE_TMP_DIR";
pub const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
/// Session dirs untouched this long are crash leftovers: a live ask session is
/// bounded by the reasoner watchdog (2 h default), so a day-old dir is nobody's.
pub const GC_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Key prefix the exporter writes under (`scripts/imessage/imessage_sync.py`).
pub const DEFAULT_PREFIX: &str = "conversations/";
/// Env prefix + key prefix of the Apple Notes exporter (`scripts/apple-notes/apple_notes_sync.py`).
pub const NOTES_ENV_PREFIX: &str = "AUGMENTAGENT_APPLE_NOTES_S3";
pub const NOTES_DEFAULT_PREFIX: &str = "notes/";
const IMESSAGE_ENV_PREFIX: &str = "AUGMENTAGENT_IMESSAGE_S3";
/// #2914 — owner uploads (Discord images) are archived under this fixed prefix.
pub const OWNER_UPLOAD_PREFIX: &str = "owner-uploads/";
const OWNER_IMAGE_ENV_PREFIX: &str = "AUGMENTAGENT_OWNER_IMAGE_S3";
/// WhatsApp media (WhatsAppSync #5): its own env prefix, falling back to the
/// iMessage bucket, always confined to the `whatsapp/conversations/` prefix.
pub const WHATSAPP_ENV_PREFIX: &str = "AUGMENTAGENT_WHATSAPP_S3";
pub const WHATSAPP_DEFAULT_PREFIX: &str = "whatsapp/conversations/";

#[derive(Debug, Error)]
pub enum S3FetchError {
    #[error("attachment fetch is not configured: set {0}_BUCKET")]
    NotConfigured(String),
    #[error("refused: {0}")]
    Refused(String),
    #[error("signing: {0}")]
    Sign(String),
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("s3 returned {status}: {body}")]
    Status { status: u16, body: String },
    #[error("attachment exceeds the {MAX_ATTACHMENT_BYTES}-byte cap")]
    TooLarge,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// The one bucket/prefix an ask-mode fetch may touch.
#[derive(Debug, Clone)]
pub struct AttachmentSource {
    bucket: String,
    /// Always ends in `/`.
    prefix: String,
    region: String,
    /// Path-style base URL for tests/S3-compatible servers; AWS S3 when `None`.
    endpoint: Option<String>,
    http: reqwest::Client,
}

/// S3's canonical key encoding: RFC 3986 unreserved plus `/` survive, the rest
/// is `%XX` (conversation dirs contain spaces, `+` and `@`).
fn encode_key(key: &str) -> String {
    key.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).into(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Local file name for `key`: basename sanitized to `[A-Za-z0-9._-]`, a short hash of
/// the full key before the extension (look-alikes never collide), the extension intact.
pub fn local_name(key: &str) -> String {
    let base = key.rsplit('/').next().unwrap_or(key);
    let safe: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    let hash = &format!("{:x}", Md5::digest(key.as_bytes()))[..8];
    match safe.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => format!("{stem}-{hash}.{ext}"),
        _ => format!("{safe}-{hash}"),
    }
}

/// `$AUGMENTAGENT_IMESSAGE_TMP_DIR` when an ask session minted one (accepted only
/// as a direct child of the root, so a stray value cannot steer writes elsewhere), else per-pid.
pub fn session_dir() -> PathBuf {
    let root = Path::new(ATTACHMENT_TMP_ROOT);
    std::env::var_os(SESSION_DIR_ENV)
        .map(PathBuf::from)
        .filter(|d| d.parent() == Some(root))
        .unwrap_or_else(|| root.join(std::process::id().to_string()))
}

/// Create `dir` (`<root>/<session>`): each level a non-recursive 0700 mkdir, then
/// lstat-verified as a real directory (never a symlink) with no group/other bits.
/// `/tmp` is sticky, so a pre-planted root is the one way another user could swap
/// the session dir for a link under a download (CWE-59): a foreign 0700 root fails
/// the mkdir inside it, a looser one fails here. No uid check (`libc` is kept out).
pub fn prepare_tmp_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let root = dir.parent().ok_or_else(|| std::io::Error::other("session dir has no parent"))?;
    for d in [root, dir] {
        match std::fs::DirBuilder::new().mode(0o700).create(d) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let meta = std::fs::symlink_metadata(d)?;
        if !meta.is_dir() || meta.mode() & 0o077 != 0 {
            let why = "not a private directory (symlink, or group/other access)";
            return Err(std::io::Error::other(format!("{}: {why}", d.display())));
        }
    }
    Ok(())
}

/// Delete one session's dir and everything in it (symlinks inside are removed,
/// never followed) — only that dir. Returns whether anything was there.
pub fn remove_session_dir(dir: &Path) -> bool {
    std::fs::remove_dir_all(dir).is_ok()
}

/// Delete the session dirs directly under `root` with an mtime at least `max_age` old
/// (a killed ask's leftovers). Top-level files/symlinks are skipped (`metadata` is an lstat).
pub fn sweep_stale_sessions(root: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else { return 0 };
    let now = SystemTime::now();
    let stale = |m: std::fs::Metadata| {
        m.is_dir() && m.modified().ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|a| a >= max_age)
    };
    entries
        .flatten()
        .filter(|e| e.metadata().is_ok_and(&stale) && remove_session_dir(&e.path()))
        .count()
}

impl AttachmentSource {
    pub fn new(bucket: &str, prefix: Option<&str>, region: &str) -> Self {
        let p = prefix.map(str::trim).filter(|p| !p.is_empty()).unwrap_or(DEFAULT_PREFIX);
        Self {
            bucket: bucket.to_string(),
            prefix: format!("{}/", p.trim_matches('/')),
            region: region.to_string(),
            endpoint: None,
            http: reqwest::Client::new(),
        }
    }

    /// `<var_prefix>_BUCKET` / `_PREFIX` / `_ENDPOINT` (path-style base URL for
    /// S3-compatible or mock servers) and `AWS_REGION` (or `AWS_DEFAULT_REGION`,
    /// else `us-east-1` — S3 rejects a wrong one loudly).
    fn from_env_prefixed(var_prefix: &str, default_key_prefix: &str) -> Result<Self, S3FetchError> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let bucket = var(&format!("{var_prefix}_BUCKET"))
            .ok_or_else(|| S3FetchError::NotConfigured(var_prefix.into()))?;
        let region = var("AWS_REGION")
            .or_else(|| var("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| "us-east-1".into());
        let key_prefix = var(&format!("{var_prefix}_PREFIX")).unwrap_or_else(|| default_key_prefix.into());
        let mut src = Self::new(bucket.trim(), Some(&key_prefix), &region);
        src.endpoint = var(&format!("{var_prefix}_ENDPOINT")).map(|u| u.trim_end_matches('/').into());
        Ok(src)
    }

    /// The iMessage bundle's attachments (#888).
    pub fn from_env() -> Result<Self, S3FetchError> {
        Self::from_env_prefixed(IMESSAGE_ENV_PREFIX, DEFAULT_PREFIX)
    }

    /// WhatsApp media uploaded by WhatsAppSync. Uses `AUGMENTAGENT_WHATSAPP_S3_*`
    /// when set; otherwise the iMessage bucket (WhatsAppSync shares it), with
    /// the key prefix still `whatsapp/conversations/` so an iMessage key can
    /// never be fetched through it.
    pub fn from_whatsapp_env() -> Result<Self, S3FetchError> {
        match Self::from_env_prefixed(WHATSAPP_ENV_PREFIX, WHATSAPP_DEFAULT_PREFIX) {
            Err(S3FetchError::NotConfigured(_)) => {
                let mut src = Self::from_env_prefixed(IMESSAGE_ENV_PREFIX, WHATSAPP_DEFAULT_PREFIX)
                    .map_err(|_| S3FetchError::NotConfigured(WHATSAPP_ENV_PREFIX.into()))?;
                src.prefix = WHATSAPP_DEFAULT_PREFIX.into();
                Ok(src)
            }
            other => other,
        }
    }

    /// The Apple Notes bundle's attachments (#1061) — same machinery, own bucket.
    pub fn from_notes_env() -> Result<Self, S3FetchError> {
        Self::from_env_prefixed(NOTES_ENV_PREFIX, NOTES_DEFAULT_PREFIX)
    }

    /// #2914 — the owner-upload archive: `AUGMENTAGENT_OWNER_IMAGE_S3_BUCKET` (and its
    /// `_ENDPOINT`), else the iMessage bucket (and its endpoint). The key prefix is always
    /// [`OWNER_UPLOAD_PREFIX`]; a configured `_PREFIX` never widens the write allowlist.
    pub fn from_owner_upload_env() -> Result<Self, S3FetchError> {
        let mut src = Self::from_env_prefixed(OWNER_IMAGE_ENV_PREFIX, OWNER_UPLOAD_PREFIX)
            .or_else(|_| Self::from_env_prefixed(IMESSAGE_ENV_PREFIX, OWNER_UPLOAD_PREFIX))
            .map_err(|_| S3FetchError::NotConfigured(OWNER_IMAGE_ENV_PREFIX.into()))?;
        src.prefix = OWNER_UPLOAD_PREFIX.into();
        Ok(src)
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// The allowlist, pre-network: configured bucket + prefix, no `..` segment, non-empty basename.
    pub fn resolve_key(&self, uri: &str) -> Result<String, S3FetchError> {
        let refuse = |why: String| Err(S3FetchError::Refused(format!("{why}: {uri}")));
        let Some((bucket, key)) = uri.strip_prefix("s3://").and_then(|r| r.split_once('/')) else {
            return refuse("not an s3://bucket/key URI".into());
        };
        if bucket != self.bucket {
            return refuse(format!("bucket is not the configured `{}`", self.bucket));
        }
        if !key.starts_with(&self.prefix) {
            return refuse(format!("key is outside the allowed prefix `{}`", self.prefix));
        }
        if key.ends_with('/') || key.split('/').any(|seg| seg == "..") {
            return refuse("malformed key".into());
        }
        Ok(key.to_string())
    }

    fn object_url(&self, key: &str) -> String {
        let (bucket, region, key) = (&self.bucket, &self.region, encode_key(key));
        match &self.endpoint {
            Some(base) => format!("{base}/{bucket}/{key}"),
            // Dotted buckets go path-style (as the AWS SDKs do): `<a.b>.s3.…` fails S3's one-label wildcard cert.
            None if bucket.contains('.') => format!("https://s3.{region}.amazonaws.com/{bucket}/{key}"),
            None => format!("https://{bucket}.s3.{region}.amazonaws.com/{key}"),
        }
    }

    async fn signed_get(
        &self,
        credentials: &SharedCredentialsProvider,
        url: &str,
    ) -> Result<reqwest::Request, S3FetchError> {
        self.signed_request(credentials, "GET", url, &[], None).await
    }

    /// SigV4-sign `method url`: `headers` are sent and signed; a `body` is signed by its
    /// SHA-256, none goes as `UNSIGNED-PAYLOAD`.
    async fn signed_request(
        &self,
        credentials: &SharedCredentialsProvider,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::Request, S3FetchError> {
        let sign_err = |e: &dyn std::fmt::Display| S3FetchError::Sign(e.to_string());
        let creds = credentials.provide_credentials().await.map_err(|e| sign_err(&e))?;
        let identity = creds.into();
        // S3 signs the single-encoded path verbatim; wants the payload hash header even if unsigned.
        let mut settings = SigningSettings::default();
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        let params: aws_sigv4::http_request::SigningParams = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|e| sign_err(&e))?
            .into();
        let uri: http::Uri = url.parse().map_err(|e| sign_err(&e))?;
        let host = uri.authority().ok_or_else(|| S3FetchError::Sign("URL has no host".into()))?;
        let signed_headers = std::iter::once(("host", host.as_str())).chain(headers.iter().copied());
        let payload = body.as_deref().map_or(SignableBody::UnsignedPayload, SignableBody::Bytes);
        let signable = SignableRequest::new(method, url, signed_headers, payload).map_err(|e| sign_err(&e))?;
        let (instructions, _) = sign(signable, &params).map_err(|e| sign_err(&e))?.into_parts();
        let mut builder = http::Request::builder().method(method).uri(url);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut request = builder.body(body.unwrap_or_default()).map_err(|e| sign_err(&e))?;
        instructions.apply_to_request_http1x(&mut request);
        Ok(reqwest::Request::try_from(request)?)
    }

    /// Production upload: default SDK credential chain, loaded only after the allowlist passes.
    pub async fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> Result<String, S3FetchError> {
        self.resolve_key(&self.uri_for(key))?;
        let creds = self.sdk_credentials().await?;
        self.put_with(&creds, key, body, content_type).await
    }

    /// Upload `body` to `key` (SSE-S3, `content_type`). Returns the object's `s3://` URI.
    pub async fn put_with(
        &self,
        credentials: &SharedCredentialsProvider,
        key: &str,
        body: Vec<u8>,
        content_type: &str,
    ) -> Result<String, S3FetchError> {
        let uri = self.uri_for(key);
        let key = self.resolve_key(&uri)?;
        let headers = [("content-type", content_type), ("x-amz-server-side-encryption", "AES256")];
        let request = self.signed_request(credentials, "PUT", &self.object_url(&key), &headers, Some(body)).await?;
        let resp = self.http.execute(request).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default().chars().take(300).collect();
            return Err(S3FetchError::Status { status: status.as_u16(), body });
        }
        Ok(uri)
    }

    fn uri_for(&self, key: &str) -> String {
        format!("s3://{}/{key}", self.bucket)
    }

    async fn sdk_credentials(&self) -> Result<SharedCredentialsProvider, S3FetchError> {
        let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(self.region.clone()))
            .load()
            .await;
        sdk.credentials_provider()
            .ok_or_else(|| S3FetchError::Sign("no AWS credentials provider".into()))
    }

    /// Production fetch: default SDK credential chain, loaded only after the allowlist passes.
    pub async fn fetch(&self, uri: &str, dest: &Path) -> Result<u64, S3FetchError> {
        self.resolve_key(uri)?;
        let creds = self.sdk_credentials().await?;
        self.fetch_with(&creds, uri, dest).await
    }

    /// Download `uri` to `dest`, streaming under [`MAX_ATTACHMENT_BYTES`]; any
    /// failure after the file is opened removes the partial file. Returns bytes written.
    pub async fn fetch_with(
        &self,
        credentials: &SharedCredentialsProvider,
        uri: &str,
        dest: &Path,
    ) -> Result<u64, S3FetchError> {
        let key = self.resolve_key(uri)?;
        let request = self.signed_get(credentials, &self.object_url(&key)).await?;
        let mut resp = self.http.execute(request).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default().chars().take(300).collect();
            return Err(S3FetchError::Status { status: status.as_u16(), body });
        }
        if resp.content_length().is_some_and(|len| len > MAX_ATTACHMENT_BYTES) {
            return Err(S3FetchError::TooLarge);
        }
        // Unlink `dest` as a path entry, then O_EXCL: a link is never written through.
        let _ = tokio::fs::remove_file(dest).await;
        let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dest).await?;
        let mut written: u64 = 0;
        let streamed: Result<(), S3FetchError> = async {
            while let Some(chunk) = resp.chunk().await? {
                written += chunk.len() as u64;
                if written > MAX_ATTACHMENT_BYTES {
                    return Err(S3FetchError::TooLarge);
                }
                file.write_all(&chunk).await?;
            }
            Ok(file.flush().await?)
        }
        .await;
        drop(file);
        if let Err(e) = streamed {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(e);
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_credential_types::Credentials;

    const URI: &str = "s3://imsg-bundle/conversations/Alice B/attachments/9-IMG_001.jpeg";

    /// `from_*_env` reads process-wide state; serialize the tests that set it.
    fn env_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(Default::default)
    }

    fn creds() -> SharedCredentialsProvider {
        SharedCredentialsProvider::new(Credentials::new("AKIDTEST", "SECRETTEST", None, None, "t"))
    }

    fn source(endpoint: &str) -> AttachmentSource {
        let mut src = AttachmentSource::new("imsg-bundle", None, "us-east-1");
        src.endpoint = Some(endpoint.into());
        src
    }

    #[tokio::test]
    async fn wrong_bucket_or_prefix_is_refused_before_any_request() {
        let mut server = mockito::Server::new_async().await;
        let mock = server.mock("GET", mockito::Matcher::Any).expect(0).create_async().await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out");
        for uri in [
            "s3://other-bucket/conversations/Alice B/attachments/9-IMG_001.jpeg",
            "s3://imsg-bundle/backups/attachments/9-IMG_001.jpeg",
            "s3://imsg-bundle/conversations/../secrets/x",
            "https://imsg-bundle.s3.amazonaws.com/conversations/x",
        ] {
            let err = source(&server.url()).fetch_with(&creds(), uri, &dest).await.unwrap_err();
            assert!(matches!(err, S3FetchError::Refused(_)), "{uri}: {err}");
        }
        mock.assert_async().await;
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn signed_get_lands_bytes_at_dest() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            // Spaces in the conversation dir must reach the wire encoded.
            .mock("GET", "/imsg-bundle/conversations/Alice%20B/attachments/9-IMG_001.jpeg")
            .match_header("authorization", mockito::Matcher::Regex("^AWS4-HMAC-SHA256 .*s3.*".into()))
            .match_header("x-amz-date", mockito::Matcher::Any)
            .match_header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
            .with_body(b"jpegbytes")
            .create_async()
            .await;
        // The local name must pass the guard's `[A-Za-z0-9._-]+` and keep look-alike keys apart.
        let name = local_name("conversations/Alice B/attachments/9-IMG 001.jpeg");
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)), "{name}");
        assert!(name.starts_with("9-IMG_001-") && name.ends_with(".jpeg"), "{name}");
        assert_ne!(name, local_name("conversations/Bob C/attachments/9-IMG 001.jpeg"));
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(name);
        let n = source(&server.url()).fetch_with(&creds(), URI, &dest).await.unwrap();
        mock.assert_async().await;
        assert_eq!(n, 9);
        assert_eq!(std::fs::read(&dest).unwrap(), b"jpegbytes");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// WhatsAppSync #5 — WhatsApp media rides the iMessage bucket unless its own is set,
    /// but only under `whatsapp/conversations/`; iMessage keys stay out of reach.
    #[test]
    fn whatsapp_source_falls_back_to_the_imessage_bucket_under_its_own_prefix() {
        let _lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        for k in ["AUGMENTAGENT_WHATSAPP_S3_BUCKET", "AUGMENTAGENT_WHATSAPP_S3_PREFIX",
                  "AUGMENTAGENT_IMESSAGE_S3_BUCKET", "AUGMENTAGENT_IMESSAGE_S3_PREFIX"] {
            std::env::remove_var(k);
        }
        let err = AttachmentSource::from_whatsapp_env().unwrap_err();
        assert!(matches!(&err, S3FetchError::NotConfigured(p) if p == WHATSAPP_ENV_PREFIX), "{err}");

        std::env::set_var("AUGMENTAGENT_IMESSAGE_S3_BUCKET", "shared");
        let source = AttachmentSource::from_whatsapp_env().expect("falls back");
        assert_eq!(source.prefix, WHATSAPP_DEFAULT_PREFIX);
        let good = "s3://shared/whatsapp/conversations/Jane/attachments/5-IMG_1.jpg";
        assert_eq!(source.resolve_key(good).unwrap(), "whatsapp/conversations/Jane/attachments/5-IMG_1.jpg");
        assert!(source.resolve_key("s3://shared/conversations/Jane/attachments/5-IMG_1.jpg").is_err());
        let imessage = AttachmentSource::from_env().unwrap();
        assert!(imessage.resolve_key(good).is_err(), "the iMessage source must not reach WhatsApp keys");

        std::env::set_var("AUGMENTAGENT_WHATSAPP_S3_BUCKET", "wa-only");
        let own = AttachmentSource::from_whatsapp_env().unwrap();
        assert!(own.resolve_key("s3://wa-only/whatsapp/conversations/J/attachments/1-a.jpg").is_ok());
        assert!(own.resolve_key(good).is_err(), "its own bucket wins once set");
        for k in ["AUGMENTAGENT_WHATSAPP_S3_BUCKET", "AUGMENTAGENT_IMESSAGE_S3_BUCKET"] {
            std::env::remove_var(k);
        }
    }

    /// #1061 — the Apple Notes channel reads its own env prefix and defaults to `notes/`;
    /// the iMessage prefix is outside its allowlist, and no bucket means no network at all.
    #[tokio::test]
    async fn notes_source_defaults_to_the_notes_prefix_and_refuses_anything_else() {
        let _lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("AUGMENTAGENT_APPLE_NOTES_S3_BUCKET");
        let err = AttachmentSource::from_notes_env().unwrap_err();
        assert!(
            matches!(&err, S3FetchError::NotConfigured(p) if p == NOTES_ENV_PREFIX),
            "{err}"
        );
        assert!(err.to_string().contains("AUGMENTAGENT_APPLE_NOTES_S3_BUCKET"), "{err}");

        let mut server = mockito::Server::new_async().await;
        let mock = server.mock("GET", mockito::Matcher::Any).expect(0).create_async().await;
        std::env::set_var("AUGMENTAGENT_APPLE_NOTES_S3_BUCKET", "notes-bundle");
        std::env::set_var("AUGMENTAGENT_APPLE_NOTES_S3_ENDPOINT", server.url());
        let source = AttachmentSource::from_notes_env().expect("configured");
        std::env::remove_var("AUGMENTAGENT_APPLE_NOTES_S3_BUCKET");
        std::env::remove_var("AUGMENTAGENT_APPLE_NOTES_S3_ENDPOINT");
        assert_eq!(source.prefix, NOTES_DEFAULT_PREFIX);
        let good = "s3://notes-bundle/notes/00000000-0000-0000-0000-000000000010/ATT-1-scan.jpeg";
        assert_eq!(source.resolve_key(good).unwrap(), good.trim_start_matches("s3://notes-bundle/"));
        let dir = tempfile::tempdir().unwrap();
        for uri in [
            "s3://notes-bundle/conversations/Alice B/attachments/9-IMG_001.jpeg",
            "s3://other-bucket/notes/x/ATT-1-scan.jpeg",
            "s3://notes-bundle/notes/../conversations/x",
        ] {
            let err = source.fetch_with(&creds(), uri, &dir.path().join("out")).await.unwrap_err();
            assert!(matches!(err, S3FetchError::Refused(_)), "{uri}: {err}");
        }
        mock.assert_async().await;
    }

    /// #1061 — the cap holds for notes keys too, and the partial file goes with it.
    #[tokio::test]
    async fn oversized_notes_object_is_aborted_and_partial_file_removed() {
        let mut server = mockito::Server::new_async().await;
        let body = vec![b'x'; MAX_ATTACHMENT_BYTES as usize + 1];
        server
            .mock("GET", mockito::Matcher::Any)
            .with_chunked_body(move |w| w.write_all(&body))
            .create_async()
            .await;
        let mut source = AttachmentSource::new("notes-bundle", Some(NOTES_DEFAULT_PREFIX), "us-east-1");
        source.endpoint = Some(server.url());
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("scan.pdf");
        let uri = "s3://notes-bundle/notes/00000000-0000-0000-0000-000000000010/ATT-1-scan.pdf";
        let err = source.fetch_with(&creds(), uri, &dest).await.unwrap_err();
        assert!(matches!(err, S3FetchError::TooLarge), "{err}");
        assert!(!dest.exists(), "partial file must be deleted");
    }

    fn owner_source(endpoint: &str) -> AttachmentSource {
        let mut src = AttachmentSource::new("owner-bucket", Some(OWNER_UPLOAD_PREFIX), "us-east-1");
        src.endpoint = Some(endpoint.into());
        src
    }

    /// #2914 — the owner-image archive PUT: SigV4-signed (content type and SSE header among
    /// the signed headers), AES256 at rest, the given content type, the exact key.
    #[tokio::test]
    async fn signed_put_uploads_with_sse_and_content_type_at_exact_key() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("PUT", "/owner-bucket/owner-uploads/discord/2026-11-29/42-0.jpg")
            .match_header(
                "authorization",
                mockito::Matcher::Regex(
                    "^AWS4-HMAC-SHA256 .*/s3/aws4_request, SignedHeaders=[^,]*content-type[^,]*x-amz-server-side-encryption".into(),
                ),
            )
            .match_header("x-amz-date", mockito::Matcher::Any)
            .match_header("x-amz-server-side-encryption", "AES256")
            .match_header("content-type", "image/jpeg")
            .match_body("jpegbytes")
            .with_status(200)
            .create_async()
            .await;
        let key = "owner-uploads/discord/2026-11-29/42-0.jpg";
        let uri = owner_source(&server.url())
            .put_with(&creds(), key, b"jpegbytes".to_vec(), "image/jpeg")
            .await
            .unwrap();
        mock.assert_async().await;
        assert_eq!(uri, "s3://owner-bucket/owner-uploads/discord/2026-11-29/42-0.jpg");
    }

    /// #2914 — the write allowlist is the read allowlist: anything outside the prefix is
    /// refused before a request (or a credential lookup) happens.
    #[tokio::test]
    async fn put_outside_the_prefix_is_refused_before_any_request() {
        let mut server = mockito::Server::new_async().await;
        let mock = server.mock("PUT", mockito::Matcher::Any).expect(0).create_async().await;
        for key in [
            "conversations/Alice B/attachments/9-IMG_001.jpeg",
            "owner-uploads/../conversations/x.jpg",
            "owner-uploads/discord/",
            "",
        ] {
            let err = owner_source(&server.url())
                .put_with(&creds(), key, b"x".to_vec(), "image/jpeg")
                .await
                .unwrap_err();
            assert!(matches!(err, S3FetchError::Refused(_)), "{key}: {err}");
        }
        mock.assert_async().await;
    }

    /// #2914 — `AUGMENTAGENT_OWNER_IMAGE_S3_BUCKET`, else the iMessage bucket; the prefix is
    /// always `owner-uploads/` (never the iMessage `_PREFIX`); nothing set is NotConfigured.
    #[test]
    fn owner_upload_source_falls_back_to_the_imessage_bucket_with_a_fixed_prefix() {
        let _lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let vars = [
            "AUGMENTAGENT_OWNER_IMAGE_S3_BUCKET",
            "AUGMENTAGENT_OWNER_IMAGE_S3_ENDPOINT",
            "AUGMENTAGENT_IMESSAGE_S3_BUCKET",
            "AUGMENTAGENT_IMESSAGE_S3_PREFIX",
            "AUGMENTAGENT_IMESSAGE_S3_ENDPOINT",
        ];
        let clear = || vars.iter().for_each(|v| std::env::remove_var(v));
        clear();
        assert!(matches!(AttachmentSource::from_owner_upload_env(), Err(S3FetchError::NotConfigured(_))));

        std::env::set_var("AUGMENTAGENT_IMESSAGE_S3_BUCKET", "imsg-bundle");
        std::env::set_var("AUGMENTAGENT_IMESSAGE_S3_PREFIX", "conversations/");
        std::env::set_var("AUGMENTAGENT_IMESSAGE_S3_ENDPOINT", "http://127.0.0.1:9/");
        let fallback = AttachmentSource::from_owner_upload_env().unwrap();
        assert_eq!((fallback.bucket(), fallback.prefix.as_str()), ("imsg-bundle", OWNER_UPLOAD_PREFIX));
        assert_eq!(fallback.endpoint.as_deref(), Some("http://127.0.0.1:9"));

        std::env::set_var("AUGMENTAGENT_OWNER_IMAGE_S3_BUCKET", "owner-bucket");
        let own = AttachmentSource::from_owner_upload_env().unwrap();
        clear();
        assert_eq!((own.bucket(), own.prefix.as_str()), ("owner-bucket", OWNER_UPLOAD_PREFIX));
        assert_eq!(own.endpoint, None, "the iMessage endpoint belongs to the iMessage bucket");
    }

    /// Codex review — a dotted bucket must not be virtual-hosted (TLS would fail).
    #[test]
    fn dotted_bucket_is_addressed_path_style() {
        let url = |b: &str| AttachmentSource::new(b, None, "us-east-1").object_url("conversations/Alice B/x.jpeg");
        assert_eq!(url("imsg-bundle"), "https://imsg-bundle.s3.us-east-1.amazonaws.com/conversations/Alice%20B/x.jpeg");
        assert_eq!(url("imessage.example.com"), "https://s3.us-east-1.amazonaws.com/imessage.example.com/conversations/Alice%20B/x.jpeg");
    }

    #[tokio::test]
    async fn oversized_body_is_aborted_and_partial_file_removed() {
        let mut server = mockito::Server::new_async().await;
        let body = vec![b'x'; MAX_ATTACHMENT_BYTES as usize + 1];
        // Chunked: no Content-Length shortcut, the streamed counter must trip.
        server
            .mock("GET", mockito::Matcher::Any)
            .with_chunked_body(move |w| w.write_all(&body))
            .create_async()
            .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("big.mov");
        let err = source(&server.url()).fetch_with(&creds(), URI, &dest).await.unwrap_err();
        assert!(matches!(err, S3FetchError::TooLarge), "{err}");
        assert!(!dest.exists(), "partial file must be deleted");
    }

    /// Codex reviews — a root another user pre-planted in sticky `/tmp` (symlink, or writable
    /// by them) and a session dir swapped for a link are refused before anything is written; our
    /// own dirs are reusable. Ending a session removes only its dir; the sweep only day-old siblings.
    #[test]
    fn hostile_tmp_entries_are_refused_and_cleanup_is_per_session() {
        use std::fs::{set_permissions, Permissions};
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let (root, elsewhere) = (tmp.path().join("aa-imsg"), tmp.path().join("elsewhere"));
        std::fs::create_dir(&elsewhere).unwrap();
        symlink(&elsewhere, &root).unwrap();
        assert!(prepare_tmp_dir(&root.join("1-1")).is_err(), "root is a symlink");
        assert!(!elsewhere.join("1-1").exists(), "nothing created through the link");
        std::fs::remove_file(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        set_permissions(&root, Permissions::from_mode(0o777)).unwrap();
        assert!(prepare_tmp_dir(&root.join("1-1")).is_err(), "root writable by others");
        set_permissions(&root, Permissions::from_mode(0o700)).unwrap();
        symlink(&elsewhere, root.join("9-0")).unwrap();
        assert!(prepare_tmp_dir(&root.join("9-0")).is_err(), "session dir is a symlink");
        std::fs::remove_file(root.join("9-0")).unwrap();

        let (own, other, crashed) = (root.join("1-1"), root.join("1-2"), root.join("9-0"));
        for d in [&own, &other, &crashed] {
            prepare_tmp_dir(d).unwrap();
            prepare_tmp_dir(d).unwrap();
            assert_eq!(std::fs::metadata(d).unwrap().permissions().mode() & 0o777, 0o700);
            std::fs::write(d.join("a.jpeg"), b"x").unwrap();
        }
        std::fs::File::open(&crashed).unwrap().set_modified(SystemTime::now() - GC_MAX_AGE * 2).unwrap();

        assert!(remove_session_dir(&own));
        assert_eq!(sweep_stale_sessions(&root, GC_MAX_AGE), 1);
        assert!(!own.exists() && !crashed.exists());
        assert!(other.join("a.jpeg").exists(), "the concurrent session keeps its file");
    }
}
