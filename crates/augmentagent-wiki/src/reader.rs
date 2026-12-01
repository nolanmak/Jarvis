//! Hint strings for drafting-time wiki navigation.
//!
//! The drafting Claude call gets `--add-dir wiki/` + Read/Grep/Glob tools, so
//! it can open any page it wants. `WikiReader` doesn't do the reading — it
//! just produces a short hint string that points at likely-relevant pages, so
//! Claude doesn't have to guess file paths.

use std::path::Path;

use augmentagent_store::Email;

use crate::layout::WikiLayout;
use crate::touch::{emit, TouchEvent, TouchKind, TouchSink};

/// Read one page's text and report a `read` touch for its wiki-relative
/// `relative` path (#3094). Only a successful read is reported, and the sink
/// can never turn a successful read into a failure.
pub fn read_page(
    path: &Path,
    relative: &str,
    actor: &str,
    touch: TouchSink,
) -> std::io::Result<String> {
    let text = std::fs::read_to_string(path)?;
    emit(touch, TouchEvent::new(relative, TouchKind::Read, actor));
    Ok(text)
}

/// Opening line of [`WikiReader::draft_hint`]. A constant so an outbound
/// guard can recognise an echo of the hint in a generated body without a
/// retyped copy that could drift from the generator (#1579).
pub const DRAFT_HINT_PREAMBLE: &str = "Relevant wiki pages (you MAY open these with the Read tool; you may also Grep/Glob the wiki for additional context):";
/// Closing instruction of [`WikiReader::draft_hint`]. See [`DRAFT_HINT_PREAMBLE`].
pub const DRAFT_HINT_PREFER_WIKI: &str = "Always prefer wiki facts over assumptions.";

pub struct WikiReader<'a> {
    pub layout: &'a WikiLayout,
}

impl<'a> WikiReader<'a> {
    pub fn new(layout: &'a WikiLayout) -> Self {
        Self { layout }
    }

    /// Produce a hint string describing which wiki pages the drafting call
    /// should consider opening for this email. Empty-string return means "no
    /// prior context yet — rely on the raw email only".
    pub fn draft_hint(&self, email: &Email) -> String {
        let mut lines: Vec<String> = Vec::new();

        let person_page = self.layout.person_page(&email.from);
        if exists(&person_page) {
            lines.push(format!(
                "- {} (sender history + preferred tone)",
                relative_to_root(&self.layout.root, &person_page)
            ));
        }

        if let Some(tid) = &email.thread_id {
            let thread_page = self.layout.thread_page(tid);
            if exists(&thread_page) {
                lines.push(format!(
                    "- {} (prior messages in this thread)",
                    relative_to_root(&self.layout.root, &thread_page)
                ));
            }
        }

        if lines.is_empty() {
            return String::new();
        }

        format!(
            "{DRAFT_HINT_PREAMBLE}\n{}\n\n{DRAFT_HINT_PREFER_WIKI} If the wiki contradicts the email, trust the email and flag the contradiction in your reasoning.",
            lines.join("\n")
        )
    }

    /// Produce a short nudge for the triage call. Single-line-per-page, no
    /// prose — triage is cost-sensitive so we keep the token footprint under
    /// 100 chars. Empty string when no relevant wiki page exists.
    pub fn triage_hint(&self, email: &Email) -> String {
        let mut lines: Vec<String> = Vec::new();

        let person_page = self.layout.person_page(&email.from);
        if exists(&person_page) {
            lines.push(format!(
                "- Sender has a wiki page ({}) — open with Read; weight importance by Relationship/Tone.",
                relative_to_root(&self.layout.root, &person_page)
            ));
        }

        if let Some(tid) = &email.thread_id {
            let thread_page = self.layout.thread_page(tid);
            if exists(&thread_page) {
                lines.push(format!(
                    "- Prior thread context at {} — open with Read if the email is a follow-up.",
                    relative_to_root(&self.layout.root, &thread_page)
                ));
            }
        }

        if lines.is_empty() {
            String::new()
        } else {
            lines.join("\n")
        }
    }
}

fn exists(p: &Path) -> bool {
    p.is_file()
}

fn relative_to_root(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_else(|_| p.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn email(from: &str, thread_id: Option<&str>) -> Email {
        Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: "m1".into(),
            thread_id: thread_id.map(str::to_string),
            from: from.into(),
            subject: "s".into(),
            body: "b".into(),
            date: "2026-04-14".into(),
            account_entity_id: None,
            platform: "gmail".into(),
            kind: "dm".into(),
        }
    }

    #[test]
    fn empty_hint_when_no_pages_exist() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        let r = WikiReader::new(&layout);
        assert_eq!(r.draft_hint(&email("a@b.example.com", Some("t1"))), "");
    }

    #[test]
    fn references_existing_person_page() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.person_page("a@b.example.com"), "# A\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.draft_hint(&email("a@b.example.com", None));
        assert!(hint.contains("people/a_at_b_example_com.md"));
    }

    #[test]
    fn references_existing_thread_page() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.thread_page("t1"), "# t1\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.draft_hint(&email("a@b.example.com", Some("t1")));
        assert!(hint.contains("threads/t1.md"));
    }

    #[test]
    fn triage_hint_empty_when_no_pages_exist() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        let r = WikiReader::new(&layout);
        assert_eq!(r.triage_hint(&email("a@b.example.com", Some("t1"))), "");
    }

    #[test]
    fn triage_hint_references_person_page() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.person_page("a@b.example.com"), "# A\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.triage_hint(&email("a@b.example.com", None));
        assert!(hint.contains("people/a_at_b_example_com.md"));
        assert!(hint.contains("Relationship"));
    }

    #[test]
    fn triage_hint_includes_thread_when_present() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.thread_page("t1"), "# t1\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.triage_hint(&email("a@b.example.com", Some("t1")));
        assert!(hint.contains("threads/t1.md"));
    }

    #[test]
    fn triage_hint_stays_short() {
        // Token cost sanity — hint should fit inside ~200 chars per page so
        // triage prompts don't balloon. Two pages max = 400 chars.
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.person_page("a@b.example.com"), "# A\n").unwrap();
        std::fs::write(layout.thread_page("t1"), "# t1\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.triage_hint(&email("a@b.example.com", Some("t1")));
        assert!(hint.len() < 400, "triage hint too long: {} chars", hint.len());
    }
}
