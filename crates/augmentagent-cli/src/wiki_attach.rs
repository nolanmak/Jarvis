//! `augmentagent wiki attach <image> <page-key>` (#2915).
//!
//! Copies one owner-requested image into `<wiki>/assets/<page-key>/` and
//! prints the Markdown link a page uses to reference it. The wiki mirror
//! commits every non-ignored file, so the copy reaches the private
//! knowledge-base repo without sync changes.

use std::path::{Path, PathBuf};

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{bail, Context, Result};

/// Largest image accepted, in bytes.
pub const MAX_BYTES: u64 = 15 * 1024 * 1024;

/// Image extensions accepted (compared lowercase).
pub const ALLOWED_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "heic"];

/// Resolve the wiki root: `--wiki-dir` wins, else `WIKI_ROOT` (set for the ask agent).
pub fn resolve_wiki_root(flag: Option<&Path>) -> Result<PathBuf> {
    let root = flag
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("WIKI_ROOT")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .context("wiki attach needs --wiki-dir (or WIKI_ROOT)")?;
    if !root.is_dir() {
        bail!("wiki dir {} does not exist", root.display());
    }
    Ok(root)
}

/// `page-key` must match `[a-z0-9-]+`, so it can never name another directory.
pub fn validate_page_key(key: &str) -> Result<()> {
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("page key {key:?} must match [a-z0-9-]+");
    }
    Ok(())
}

/// The lowercase extension of `image` if it is an accepted image type.
pub fn image_extension(image: &Path) -> Result<String> {
    let ext = image
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !ALLOWED_EXTENSIONS.contains(&ext.as_str()) {
        bail!(
            "{} is not an accepted image (allowed: {})",
            image.display(),
            ALLOWED_EXTENSIONS.join(", ")
        );
    }
    Ok(ext)
}

/// A filesystem- and Markdown-safe file stem: anything outside `[A-Za-z0-9._-]` becomes `-`.
pub fn safe_stem(image: &Path) -> String {
    let stem: String = image
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let stem = stem.trim_matches(|c| c == '.' || c == '-').to_string();
    if stem.is_empty() {
        "image".to_string()
    } else {
        stem
    }
}

/// The `n`th candidate file name: `stem.ext`, then `stem-2.ext`, `stem-3.ext`, ...
pub fn candidate_name(stem: &str, ext: &str, n: u32) -> String {
    if n <= 1 {
        format!("{stem}.{ext}")
    } else {
        format!("{stem}-{n}.{ext}")
    }
}

/// The Markdown link for a page one folder deep (e.g. `about/drivers-license.md`).
pub fn markdown_link(page_key: &str, file: &str) -> String {
    format!("[{file}](../assets/{page_key}/{file})")
}

/// Copy `image` into `<wiki_root>/assets/<page_key>/` and return the Markdown link.
///
/// Every check runs before anything is written; a refusal leaves the wiki untouched.
pub fn attach(wiki_root: &Path, image: &Path, page_key: &str) -> Result<String> {
    validate_page_key(page_key)?;
    let ext = image_extension(image)?;
    let meta = std::fs::metadata(image).with_context(|| format!("read {}", image.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", image.display());
    }
    if meta.len() > MAX_BYTES {
        bail!(
            "{} is {} bytes; the limit is 15 MB",
            image.display(),
            meta.len()
        );
    }
    let root = wiki_root
        .canonicalize()
        .with_context(|| format!("canonicalize wiki dir {}", wiki_root.display()))?;
    // An existing `assets` or `assets/<key>` must not lead outside the wiki.
    for existing in [root.join("assets"), root.join("assets").join(page_key)] {
        if std::fs::symlink_metadata(&existing).is_ok() {
            let real = existing
                .canonicalize()
                .with_context(|| format!("resolve {}", existing.display()))?;
            if !real.starts_with(&root) || !real.is_dir() {
                bail!("{} must be a directory inside the wiki", existing.display());
            }
        }
    }

    let mut source =
        std::fs::File::open(image).with_context(|| format!("open {}", image.display()))?;
    let dir = root.join("assets").join(page_key);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let stem = safe_stem(image);
    let (dest, mut out) = (1..=10_000)
        .find_map(|n| {
            let path = dir.join(candidate_name(&stem, &ext, n));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => Some(Ok((path, file))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(
                    anyhow::Error::new(e).context(format!("create {}", path.display()))
                )),
            }
        })
        .unwrap_or_else(|| {
            Err(anyhow::anyhow!(
                "no free file name for {stem}.{ext} in {}",
                dir.display()
            ))
        })?;

    // Re-check the size while copying: the source could grow after the stat.
    let copied = std::io::copy(&mut (&mut source).take(MAX_BYTES + 1), &mut out);
    let result = match copied {
        Ok(n) if n > MAX_BYTES => Err(anyhow::anyhow!(
            "{} grew past the 15 MB limit",
            image.display()
        )),
        Ok(_) => out.sync_all().context("flush the copied image"),
        Err(e) => Err(anyhow::Error::new(e).context(format!("copy {}", image.display()))),
    };
    if let Err(e) = result {
        let _ = std::fs::remove_file(&dest);
        // Drop folders this call created; `remove_dir` only removes empty ones.
        let _ = std::fs::remove_dir(&dir);
        let _ = std::fs::remove_dir(root.join("assets"));
        return Err(e);
    }
    let file = dest
        .file_name()
        .and_then(|f| f.to_str())
        .context("destination name")?;
    Ok(markdown_link(page_key, file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn setup() -> (tempfile::TempDir, PathBuf, tempfile::TempDir) {
        let wiki = tempfile::tempdir().unwrap();
        let root = wiki.path().to_path_buf();
        let src = tempfile::tempdir().unwrap();
        (wiki, root, src)
    }

    fn files_under(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path.clone());
                }
                out.push(path);
            }
        }
        out
    }

    #[test]
    fn wiki_attach_copies_png_under_assets_with_mode_0600_and_prints_link() {
        let (_wiki, root, src) = setup();
        let image = src.path().join("front.png");
        std::fs::write(&image, PNG).unwrap();

        let link = attach(&root, &image, "drivers-license").unwrap();

        assert_eq!(link, "[front.png](../assets/drivers-license/front.png)");
        let dest = root.join("assets/drivers-license/front.png");
        assert_eq!(std::fs::read(&dest).unwrap(), PNG);
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(image.exists(), "the source is copied, not moved");
    }

    #[test]
    fn wiki_attach_collision_adds_numeric_suffix_and_keeps_first() {
        let (_wiki, root, src) = setup();
        let first = src.path().join("a/front.jpg");
        let second = src.path().join("b/front.JPG");
        std::fs::create_dir_all(first.parent().unwrap()).unwrap();
        std::fs::create_dir_all(second.parent().unwrap()).unwrap();
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();

        attach(&root, &first, "drivers-license").unwrap();
        let link2 = attach(&root, &second, "drivers-license").unwrap();
        let link3 = attach(&root, &second, "drivers-license").unwrap();

        assert_eq!(
            link2,
            "[front-2.jpg](../assets/drivers-license/front-2.jpg)"
        );
        assert_eq!(
            link3,
            "[front-3.jpg](../assets/drivers-license/front-3.jpg)"
        );
        let dir = root.join("assets/drivers-license");
        assert_eq!(std::fs::read(dir.join("front.jpg")).unwrap(), b"first");
        assert_eq!(std::fs::read(dir.join("front-2.jpg")).unwrap(), b"second");
    }

    #[test]
    fn wiki_attach_refuses_non_image_extension_and_writes_nothing() {
        let (_wiki, root, src) = setup();
        for name in ["notes.txt", "photo.png.sh", "noext"] {
            let path = src.path().join(name);
            std::fs::write(&path, PNG).unwrap();
            assert!(
                attach(&root, &path, "drivers-license").is_err(),
                "{name} must be refused"
            );
        }
        assert!(files_under(&root).is_empty());
    }

    #[test]
    fn wiki_attach_refuses_file_over_15_mb_and_writes_nothing() {
        let (_wiki, root, src) = setup();
        let big = src.path().join("big.png");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(MAX_BYTES + 1).unwrap();

        let err = attach(&root, &big, "drivers-license").unwrap_err();
        assert!(err.to_string().contains("15 MB"), "{err}");
        assert!(files_under(&root).is_empty());

        // Exactly at the limit is accepted.
        let edge = src.path().join("edge.png");
        std::fs::File::create(&edge)
            .unwrap()
            .set_len(MAX_BYTES)
            .unwrap();
        attach(&root, &edge, "drivers-license").unwrap();
    }

    #[test]
    fn wiki_attach_refuses_bad_page_keys_and_writes_nothing() {
        let (_wiki, root, src) = setup();
        let image = src.path().join("front.png");
        std::fs::write(&image, PNG).unwrap();
        for key in [
            "a/b",
            "..",
            "../x",
            "",
            "Drivers",
            "drivers_license",
            "x/../y",
            "a b",
        ] {
            assert!(
                attach(&root, &image, key).is_err(),
                "{key:?} must be refused"
            );
        }
        assert!(files_under(&root).is_empty());
    }

    #[test]
    fn wiki_attach_refuses_missing_source_and_directories() {
        let (_wiki, root, src) = setup();
        assert!(attach(&root, &src.path().join("gone.png"), "k").is_err());
        let dir = src.path().join("dir.png");
        std::fs::create_dir(&dir).unwrap();
        assert!(attach(&root, &dir, "k").is_err());
        assert!(files_under(&root).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn wiki_attach_refuses_assets_symlink_escaping_the_wiki() {
        let (_wiki, root, src) = setup();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("assets")).unwrap();
        let image = src.path().join("front.png");
        std::fs::write(&image, PNG).unwrap();
        assert!(attach(&root, &image, "k").is_err());
        assert!(files_under(outside.path()).is_empty());
    }

    #[test]
    fn wiki_attach_resolves_wiki_root_from_flag() {
        let wiki = tempfile::tempdir().unwrap();
        assert_eq!(resolve_wiki_root(Some(wiki.path())).unwrap(), wiki.path());
        let missing = wiki.path().join("missing");
        assert!(resolve_wiki_root(Some(&missing)).is_err());
    }

    #[test]
    fn wiki_attach_parses_as_a_wiki_subcommand() {
        use clap::Parser;
        let cli = crate::Cli::try_parse_from([
            "augmentagent",
            "--wiki-dir",
            "/w",
            "wiki",
            "attach",
            "/tmp/x.png",
            "drivers-license",
        ])
        .unwrap();
        match cli.cmd {
            crate::Cmd::Wiki {
                op: crate::WikiOp::Attach { image, page_key },
            } => {
                assert_eq!(image, PathBuf::from("/tmp/x.png"));
                assert_eq!(page_key, "drivers-license");
            }
            _ => panic!("expected wiki attach"),
        }
    }

    #[test]
    fn wiki_ask_schema_has_the_image_attach_rules() {
        let ask = include_str!("../../../schema/wiki-ask.md");
        assert!(
            ask.contains("augmentagent wiki attach"),
            "attach command rule"
        );
        assert!(ask.contains("## Files"), "Files section rule");
        assert!(
            ask.contains("- <short description>: [<file>](<link>)"),
            "Files bullet format"
        );
        assert!(
            ask.contains("Never write image bytes, base64 or temp paths into Markdown"),
            "no image bytes in Markdown"
        );
        assert!(
            ask.contains("Never attach an image the owner did not ask to keep"),
            "only owner-requested images"
        );
    }
}
