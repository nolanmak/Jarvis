//! #3037 — which half of auto-ship this host runs.
//!
//! `${XDG_CONFIG_HOME:-~/.config}/augmentagent/autopr-host-role` holds one
//! word, surrounding whitespace ignored: `combined`, `daemon-only` or
//! `worker-only`. An absent file is `combined` (the single-host setup).
//! Anything else fails closed: empty content, another word, a symlink, a
//! non-regular file, a file not owned by this user, or more than 64 bytes.
//! The shell reader is `scripts/lib/autopr-host-role.sh`; keep them in step.
//! Read on every call, never cached, so a cutover needs no restart.
use anyhow::{bail, Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 64;
pub(crate) const INVALID: &str = "autopr-host-role-invalid";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostRole {
    Combined,
    DaemonOnly,
    WorkerOnly,
}

impl HostRole {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Combined => "combined",
            Self::DaemonOnly => "daemon-only",
            Self::WorkerOnly => "worker-only",
        }
    }
}

pub(crate) fn path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join("augmentagent/autopr-host-role")
}

/// This host's role, read now. Errors carry `autopr-host-role-invalid`.
pub(crate) fn current() -> Result<HostRole> {
    read(&path())
}

pub(crate) fn read(path: &Path) -> Result<HostRole> {
    read_role(path).with_context(|| format!("{INVALID}: {}", path.display()))
}

fn read_role(path: &Path) -> Result<HostRole> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HostRole::Combined),
        Err(error) => return Err(error).context("role file unreadable"),
        Ok(meta) if meta.file_type().is_symlink() => bail!("role file is a symlink"),
        Ok(_) => {}
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        // O_NOFOLLOW + O_NONBLOCK: a swapped-in symlink or FIFO cannot redirect or block the read.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .context("role file unreadable")?;
        let meta = file.metadata()?;
        anyhow::ensure!(meta.file_type().is_file(), "role file is not a regular file");
        anyhow::ensure!(meta.uid() == unsafe { libc::geteuid() }, "role file is not owned by this user");
        anyhow::ensure!(meta.len() <= MAX_BYTES, "role file exceeds {MAX_BYTES} bytes");
        file
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path).context("role file unreadable")?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_BYTES, "role file exceeds {MAX_BYTES} bytes");
    let text = std::str::from_utf8(&bytes).context("role file is not text")?;
    match text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b') {
        "combined" => Ok(HostRole::Combined),
        "daemon-only" => Ok(HostRole::DaemonOnly),
        "worker-only" => Ok(HostRole::WorkerOnly),
        _ => bail!("role file must hold combined, daemon-only or worker-only"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn reads_each_role_absent_is_combined_and_bad_content_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("autopr-host-role");
        assert_eq!(read(&path).unwrap(), HostRole::Combined, "absent is today's behaviour");
        for (content, role) in [
            ("combined", HostRole::Combined),
            ("combined\n", HostRole::Combined),
            ("  daemon-only \n", HostRole::DaemonOnly),
            ("\tworker-only\r\n", HostRole::WorkerOnly),
        ] {
            std::fs::write(&path, content).unwrap();
            assert_eq!(read(&path).unwrap(), role, "{content:?}");
        }
        // Read on every call: a rewrite is seen immediately.
        std::fs::write(&path, "combined\n").unwrap();
        assert_eq!(read(&path).unwrap(), HostRole::Combined);
        std::fs::write(&path, "daemon-only\n").unwrap();
        assert_eq!(read(&path).unwrap(), HostRole::DaemonOnly);
        let oversized = format!("combined{}", " ".repeat(64));
        for content in ["", " \n", "worker", "Combined", "daemon -only", "daemon-only combined", "comb\0ined", oversized.as_str()] {
            std::fs::write(&path, content).unwrap();
            let error = read(&path).expect_err(content);
            assert!(format!("{error:#}").contains(INVALID), "{error:#}");
        }
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert!(read(&path).is_err(), "non-text content");
        // A symlink fails closed even when its target holds a valid role.
        let target = root.path().join("target");
        std::fs::write(&target, "combined\n").unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(read(&path).is_err(), "symlink");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(read(&path).is_err(), "directory");
        std::fs::remove_dir(&path).unwrap();
        let fifo = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(read(&path).is_err(), "fifo");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(HostRole::DaemonOnly.as_str(), "daemon-only");
    }
}
