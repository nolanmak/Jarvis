//! Convert legacy HEIC/HEIF attachments locally after the scoped S3 download.
use anyhow::{ensure, Context, Result};
use augmentagent_channel_journal::s3::AttachmentSource;
use std::{io::Read, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

pub fn is_heic(extension: &str) -> bool {
    extension.eq_ignore_ascii_case("heic") || extension.eq_ignore_ascii_case("heif")
}

/// Download and publish a readable JPEG. Incomplete downloads or conversions
/// stay in a private scratch directory that is removed on every exit path.
pub async fn fetch_jpeg(
    source: &AttachmentSource,
    uri: &str,
    destination: &Path,
    max_bytes: u64,
) -> Result<u64> {
    let parent = destination
        .parent()
        .context("JPEG destination has no parent")?;
    let scratch = tempfile::tempdir_in(parent)?;
    let input = scratch.path().join("attachment.heic");
    source.fetch(uri, &input).await?;
    convert(&input, destination, max_bytes).await
}

async fn convert(input: &Path, destination: &Path, max_bytes: u64) -> Result<u64> {
    let scratch = input.parent().context("HEIC input has no parent")?;
    let output = scratch.join("image.jpg");
    let mut command = if cfg!(target_os = "macos") {
        let mut command = Command::new("/usr/bin/sips");
        command
            .args(["-s", "format", "jpeg"])
            .arg(input)
            .arg("--out")
            .arg(&output);
        command
    } else {
        let mut command = Command::new("heif-convert");
        command.arg(input).arg(&output);
        command
    };
    let status = tokio::time::timeout(
        Duration::from_secs(20),
        command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await
    .context("HEIC conversion timed out")?
    .context("start HEIC converter (macOS sips or Linux heif-convert from libheif-examples)")?;
    ensure!(status.success(), "HEIC converter exited with {status}");

    // libheif writes numbered files when the container has multiple photos.
    let output = if output.is_file() {
        output
    } else {
        scratch.join("image-1.jpg")
    };
    let mut image =
        std::fs::File::open(&output).context("HEIC converter did not produce a JPEG")?;
    let bytes = image.metadata()?.len();
    ensure!(
        bytes <= max_bytes,
        "converted JPEG exceeds the {max_bytes}-byte cap"
    );
    let mut marker = [0; 3];
    image
        .read_exact(&mut marker)
        .context("converted JPEG is incomplete")?;
    ensure!(
        marker == [0xff, 0xd8, 0xff],
        "converter output is not a JPEG"
    );
    image.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(output, destination)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn converts_synthetic_heic_to_readable_jpeg() {
        if cfg!(target_os = "linux")
            && Command::new("heif-convert")
                .arg("--version")
                .output()
                .await
                .is_err()
        {
            // The Linux converter is an optional host package.
            return;
        }
        let work = tempfile::tempdir().unwrap();
        let input = work.path().join("tile.heic");
        // A plain 32x32 orange tile generated from a synthetic PNG using sips.
        std::fs::write(
            &input,
            include_bytes!("../tests/fixtures/synthetic-tile.heic"),
        )
        .unwrap();
        let destination = work.path().join("tile.jpg");
        assert!(convert(&input, &destination, 1).await.is_err());
        assert!(!destination.exists());

        let size = convert(&input, &destination, 1024 * 1024).await.unwrap();
        let data = std::fs::read(&destination).unwrap();
        assert_eq!(size as usize, data.len());
        assert!(data.starts_with(&[0xff, 0xd8, 0xff]));
        assert!(data.ends_with(&[0xff, 0xd9]));
        assert_eq!(
            std::fs::metadata(destination).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
