//! Bounded literal discovery of context pages. Hits locate pages; callers must
//! read the source before treating its contents as evidence.
use crate::migrate::split_frontmatter;
use crate::touch::{emit, TouchEvent, TouchKind, TouchSink, SEARCH_HIT_TOUCH_CAP};
use serde::Serialize;
use std::{io::Read, path::Path};

#[derive(Debug, Serialize)]
pub struct SearchResult {
    pub paths: Vec<String>,
    pub incomplete: bool,
}

/// [`search`], reporting the top [`SEARCH_HIT_TOUCH_CAP`] hits as
/// `search_hit` touches (#3094).
pub fn search_touching(
    root: &Path,
    query: &str,
    actor: &str,
    touch: TouchSink,
) -> std::io::Result<SearchResult> {
    let result = search(root, query)?;
    for path in result.paths.iter().take(SEARCH_HIT_TOUCH_CAP) {
        emit(touch, TouchEvent::new(path, TouchKind::SearchHit, actor));
    }
    Ok(result)
}

pub fn search(root: &Path, query: &str) -> std::io::Result<SearchResult> {
    let root = root.canonicalize()?;
    let terms: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
    if terms.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Wiki search requires a topic",
        ));
    }
    let normalized_query = terms.join(" ");
    let matches = |value: &str| terms.iter().all(|term| value.contains(term));
    let mut pending: Vec<_> = ["threads", "projects", "about", "orgs", "people"]
        .iter()
        .map(|p| root.join(p))
        .collect();
    let mut result = SearchResult {
        paths: Vec::new(),
        incomplete: false,
    };
    let mut hits = Vec::new();
    let mut entries = 0;
    let mut bytes = 0;
    while let Some(path) = pending.pop() {
        entries += 1;
        if entries > 5_000 || bytes >= 8_000_000 {
            result.incomplete = true;
            break;
        }
        // Do not follow symlinks, including directories escaping the wiki.
        let metadata = match path.symlink_metadata() {
            Ok(m) => m,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                result.incomplete = true;
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            match std::fs::read_dir(&path) {
                Ok(children) => {
                    let mut paths = Vec::new();
                    for child in children.take(5_001) {
                        match child {
                            Ok(c) => paths.push(c.path()),
                            Err(_) => result.incomplete = true,
                        }
                    }
                    paths.sort();
                    pending.extend(paths.into_iter().rev());
                }
                Err(_) => result.incomplete = true,
            }
        } else if metadata.is_file()
            && path.extension().is_some_and(|x| x == "md")
            && !matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("index.md" | "log.md")
            )
        {
            let mut raw = Vec::new();
            match std::fs::File::open(&path).and_then(|f| f.take(128_001).read_to_end(&mut raw)) {
                Ok(_) => {
                    bytes += raw.len();
                    if raw.len() > 128_000 {
                        raw.truncate(128_000);
                        result.incomplete = true;
                    }
                    let relative = path
                        .strip_prefix(&root)
                        .expect("scoped path")
                        .to_string_lossy()
                        .into_owned();
                    let text = String::from_utf8_lossy(&raw);
                    let body = text.to_lowercase();
                    let relative_lower = relative.to_lowercase();
                    if !terms
                        .iter()
                        .all(|term| body.contains(term) || relative_lower.contains(term))
                    {
                        continue;
                    }
                    let frontmatter = split_frontmatter(&text).and_then(|(header, _)| {
                        serde_yaml_ng::from_str::<serde_yaml_ng::Value>(header).ok()
                    });
                    let field = |key: &str| frontmatter.as_ref().and_then(|data| data.get(key));
                    if matches!(
                        field("status").and_then(|value| value.as_str()),
                        Some("draft" | "deprecated")
                    ) || field("redirect").is_some()
                    {
                        continue;
                    }
                    let names = ["title", "aliases", "identities"]
                        .iter()
                        .filter_map(|key| field(key))
                        .filter_map(|value| serde_yaml_ng::to_string(value).ok())
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_lowercase();
                    let slug = path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_lowercase()
                        .replace(['-', '_'], " ");
                    let title = body
                        .lines()
                        .find_map(|line| line.strip_prefix("# "))
                        .unwrap_or("");
                    let identity = format!("{slug} {title} {names}");
                    let rank = if slug == normalized_query || title == normalized_query {
                        0
                    } else if matches(&identity) {
                        1
                    } else {
                        2
                    };
                    hits.push((rank, relative));
                }
                Err(_) => result.incomplete = true,
            }
        }
    }
    hits.sort_unstable();
    result.incomplete |= hits.len() > 20;
    result.paths = hits.into_iter().take(20).map(|(_, path)| path).collect();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovers_content_without_returning_bodies_or_following_links() {
        let root = tempfile::tempdir().unwrap();
        for d in ["about", "people", "projects", "threads"] {
            std::fs::create_dir(root.path().join(d)).unwrap();
        }
        std::fs::write(
            root.path().join("projects/launch.md"),
            "The cobalt deadline is Friday.",
        )
        .unwrap();
        std::fs::write(root.path().join("private.md"), "cobalt").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            root.path().join("private.md"),
            root.path().join("projects/link.md"),
        )
        .unwrap();
        let result = search(root.path(), "COBALT deadline").unwrap();
        assert_eq!(result.paths, ["projects/launch.md"]);
        assert!(!result.incomplete);
        assert!(search(root.path(), " ").is_err());
    }

    #[test]
    fn ranks_canonical_names_above_mentions_and_skips_redirects_and_indexes() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["orgs", "people", "threads"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        for (page, content) in [
            (
                "orgs/example-labs.md",
                "---\ntype: Organization\naliases: [Example Labs]\n---\n",
            ),
            ("orgs/index.md", "# Example Labs\n"),
            (
                "people/example-labs.md",
                "---\nstatus: deprecated\nsuperseded_by: /orgs/example-labs.md\n---\n",
            ),
            ("threads/brief.md", "We discussed Example Labs."),
        ] {
            std::fs::write(root.path().join(page), content).unwrap();
        }
        let result = search(root.path(), "Example Labs").unwrap();
        assert_eq!(result.paths, ["orgs/example-labs.md", "threads/brief.md"]);
        assert!(!result.incomplete);
    }

    #[test]
    fn crm_tags_are_searchable() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("people")).unwrap();
        std::fs::write(
            root.path().join("people/sam.md"),
            "---\ntags: [friend, romantic]\ntag_evidence:\n  romantic: [\"m-77\"]\n---\n# Sam\n",
        )
        .unwrap();
        assert_eq!(
            search(root.path(), "romantic").unwrap().paths,
            ["people/sam.md"]
        );
        assert_eq!(
            search(root.path(), "friend").unwrap().paths,
            ["people/sam.md"]
        );
    }
}
