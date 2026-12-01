//! The conversation behind an approval card, on Discord (#3108).
//!
//! A reply card carries two ways to read the thread before Approve: a link
//! into the dashboard's conversation drawer, and a "Show conversation" button
//! that answers the owner alone (ephemeral) with the latest messages. The
//! reading itself is the daemon's `ConversationViewer`; it lives in
//! channel-core, which depends on this crate, so it reaches the handler
//! through the [`ConversationReader`] trait.

use async_trait::async_trait;
use augmentagent_store::conversation_context::ViewMessage;

/// How many of the newest messages the ephemeral reply shows.
pub const SHOW_LIMIT: usize = 15;
/// Discord's message `content` limit. Counted in bytes here, which is never
/// more than the characters Discord counts, so the reply always fits.
pub const DISCORD_CONTENT_LIMIT: usize = 2000;

/// One page of a card's conversation, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationSnapshot {
    pub counterpart: String,
    pub compose: bool,
    pub messages: Vec<ViewMessage>,
    pub has_more: bool,
    pub partial: bool,
    pub reason: Option<String>,
}

/// Reads the conversation an approval answers. `Ok(None)`: no such action.
#[async_trait]
pub trait ConversationReader: Send + Sync {
    async fn recent(
        &self,
        action_id: &str,
        limit: usize,
    ) -> Result<Option<ConversationSnapshot>, String>;
}

/// The dashboard's public origin from `AUGMENTAGENT_PUBLIC_URL`, trimmed and
/// without a trailing slash. Anything but an http(s) origin counts as unset.
pub fn dashboard_public_base() -> Option<String> {
    public_base_from(&std::env::var("AUGMENTAGENT_PUBLIC_URL").unwrap_or_default())
}

pub(crate) fn public_base_from(raw: &str) -> Option<String> {
    let base = raw.trim().trim_end_matches('/');
    (base.starts_with("https://") || base.starts_with("http://")).then(|| base.to_string())
}

/// The dashboard deep link that opens `action_id`'s conversation drawer.
pub fn conversation_url(base: &str, action_id: &str) -> String {
    format!(
        "{base}/web?pane=approvals&action={}&view=conversation",
        percent_encode(action_id)
    )
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The ephemeral "Show conversation" reply: the snapshot's messages, oldest
/// at the top, each body cut so the whole text fits Discord's content limit.
/// `older_link` is the dashboard deep link, when a public URL is set.
pub fn format_conversation(snapshot: &ConversationSnapshot, older_link: Option<&str>) -> String {
    let mut head = String::new();
    let counterpart = clean_label(&snapshot.counterpart, 80);
    if counterpart.is_empty() {
        head.push_str("**Conversation**\n");
    } else {
        head.push_str(&format!("**Conversation with {counterpart}**\n"));
    }
    if snapshot.partial {
        let reason = snapshot
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or("live history unavailable");
        head.push_str(&format!(
            "_Partial: {}. Showing stored messages._\n",
            cut(reason, 200)
        ));
    }
    let tail = match older_link {
        Some(link) if snapshot.has_more || !snapshot.messages.is_empty() => {
            format!("\nOlder messages: {link}")
        }
        _ => String::new(),
    };
    if snapshot.messages.is_empty() {
        let note = if snapshot.compose {
            "New conversation, no earlier messages."
        } else {
            "No messages found for this conversation."
        };
        return fit(format!("{head}{note}{tail}"));
    }
    let shown = &snapshot.messages[snapshot.messages.len().saturating_sub(SHOW_LIMIT)..];
    let headers: Vec<String> = shown.iter().map(message_header).collect();
    let bodies: Vec<String> = shown.iter().map(|m| quote(&m.body)).collect();
    // Fixed text first; what is left is shared among the bodies, short ones
    // whole and the rest cut to an equal share.
    let fixed = head.len() + tail.len() + headers.iter().map(|h| h.len() + 2).sum::<usize>();
    let budget = DISCORD_CONTENT_LIMIT.saturating_sub(fixed);
    let cap = fair_share(&bodies.iter().map(String::len).collect::<Vec<_>>(), budget);
    let mut out = head;
    for (header, body) in headers.iter().zip(&bodies) {
        out.push_str(header);
        out.push('\n');
        out.push_str(&cut(body, cap));
        out.push('\n');
    }
    out.push_str(&tail);
    fit(out)
}

fn message_header(m: &ViewMessage) -> String {
    let who = if m.from_me {
        "Me".to_string()
    } else {
        let label = clean_label(&m.sender, 60);
        if label.is_empty() {
            "Them".to_string()
        } else {
            label
        }
    };
    let mut header = format!("**{who}**");
    if m.timestamp_ms > 0 {
        header.push_str(&format!(" · <t:{}:f>", m.timestamp_ms / 1000));
    }
    if m.is_trigger {
        header.push_str(" · ↩ this card replies to this");
    }
    header
}

/// One line, no markdown emphasis characters, at most `max` bytes.
fn clean_label(raw: &str, max: usize) -> String {
    let flat: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(&flat.replace(['*', '_', '`', '~', '|'], ""), max)
}

/// A body as a block quote, so each message reads as one unit.
fn quote(body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        return "> [no text]".to_string();
    }
    body.lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The largest per-body cap such that the bodies, each cut to it, fit
/// `budget` in total. Bodies under the cap keep their full length.
fn fair_share(lens: &[usize], budget: usize) -> usize {
    let mut sorted = lens.to_vec();
    sorted.sort_unstable();
    let mut left = budget;
    for (i, len) in sorted.iter().enumerate() {
        let share = left / (sorted.len() - i);
        if *len > share {
            return share;
        }
        left -= len;
    }
    usize::MAX
}

/// `s` cut to at most `max` bytes on a char boundary, ending in "…" when cut.
fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    const ELLIPSIS: &str = "…";
    let mut end = max.saturating_sub(ELLIPSIS.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        return String::new();
    }
    format!("{}{ELLIPSIS}", &s[..end])
}

/// Last guard: never hand Discord more than its limit.
fn fit(s: String) -> String {
    if s.len() <= DISCORD_CONTENT_LIMIT {
        s
    } else {
        cut(&s, DISCORD_CONTENT_LIMIT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(sender: &str, body: &str, ts: i64, from_me: bool) -> ViewMessage {
        ViewMessage {
            message_id: format!("m{ts}"),
            sender: sender.into(),
            body: body.into(),
            timestamp_ms: ts,
            from_me,
            is_trigger: false,
        }
    }

    fn snapshot(messages: Vec<ViewMessage>) -> ConversationSnapshot {
        ConversationSnapshot {
            counterpart: "Pat".into(),
            messages,
            ..Default::default()
        }
    }

    #[test]
    fn public_base_accepts_only_http_origins() {
        assert_eq!(
            public_base_from("  https://jarvis.example/ "),
            Some("https://jarvis.example".into())
        );
        assert_eq!(
            public_base_from("http://box:3000"),
            Some("http://box:3000".into())
        );
        assert_eq!(public_base_from(""), None);
        assert_eq!(public_base_from("javascript:alert(1)"), None);
        assert_eq!(public_base_from("ftp://x"), None);
    }

    #[test]
    fn conversation_url_encodes_the_action_id() {
        assert_eq!(
            conversation_url("https://j.example", "a b&c"),
            "https://j.example/web?pane=approvals&action=a%20b%26c&view=conversation"
        );
        assert_eq!(
            conversation_url("https://j.example", "550e8400-e29b"),
            "https://j.example/web?pane=approvals&action=550e8400-e29b&view=conversation"
        );
    }

    #[test]
    fn labels_owner_messages_as_me_and_marks_the_trigger() {
        let mut trigger = msg("Pat", "can you send the deck?", 2_000_000, false);
        trigger.is_trigger = true;
        let text = format_conversation(
            &snapshot(vec![msg("owner@x", "hi Pat", 1_000_000, true), trigger]),
            Some("https://j.example/link"),
        );
        assert!(text.contains("**Me** · <t:1000:f>\n> hi Pat"), "{text}");
        assert!(
            text.contains(
                "**Pat** · <t:2000:f> · ↩ this card replies to this\n> can you send the deck?"
            ),
            "{text}"
        );
        assert!(!text.contains("owner@x"));
        // Oldest first, newest at the bottom, link last.
        assert!(text.find("hi Pat").unwrap() < text.find("send the deck").unwrap());
        assert!(
            text.ends_with("Older messages: https://j.example/link"),
            "{text}"
        );
    }

    #[test]
    fn long_threads_fit_discord_content_limit() {
        let long = "word ".repeat(2_000);
        let messages: Vec<_> = (0..40)
            .map(|i| msg("Pat", &long, 1_000 * (i + 1), i % 2 == 0))
            .collect();
        let mut snap = snapshot(messages);
        snap.has_more = true;
        let text = format_conversation(
            &snap,
            Some("https://j.example/web?pane=approvals&action=x&view=conversation"),
        );
        assert!(text.len() <= DISCORD_CONTENT_LIMIT, "{} bytes", text.len());
        assert_eq!(
            text.matches("**Pat**").count() + text.matches("**Me**").count(),
            SHOW_LIMIT
        );
        assert!(text.contains('…'));
        assert!(text.ends_with(
            "Older messages: https://j.example/web?pane=approvals&action=x&view=conversation"
        ));
        // The newest message is the one at the bottom.
        assert!(text.contains("<t:40:f>"));
        assert!(!text.contains("<t:25:f>"));
    }

    #[test]
    fn multibyte_bodies_cut_on_char_boundaries() {
        let long = "é🙂".repeat(1_000);
        let messages: Vec<_> = (0..15)
            .map(|i| msg("Pat", &long, 1_000 * (i + 1), false))
            .collect();
        let text = format_conversation(&snapshot(messages), None);
        assert!(text.len() <= DISCORD_CONTENT_LIMIT);
    }

    #[test]
    fn short_messages_stay_whole_beside_long_ones() {
        let long = "x".repeat(5_000);
        let text = format_conversation(
            &snapshot(vec![
                msg("Pat", "short one", 1_000, false),
                msg("Pat", &long, 2_000, false),
            ]),
            None,
        );
        assert!(text.contains("> short one\n"));
        assert!(text.len() <= DISCORD_CONTENT_LIMIT);
        assert!(text.trim_end().ends_with('…'));
    }

    #[test]
    fn partial_view_leads_with_the_reason() {
        let mut snap = snapshot(vec![msg("Pat", "hello", 1_000, false)]);
        snap.partial = true;
        snap.reason = Some("sign-in expired".into());
        let text = format_conversation(&snap, None);
        assert!(
            text.starts_with(
                "**Conversation with Pat**\n_Partial: sign-in expired. Showing stored messages._\n"
            ),
            "{text}"
        );
        assert!(!text.contains("Older messages"));
    }

    #[test]
    fn compose_card_says_new_conversation() {
        let snap = ConversationSnapshot {
            counterpart: "Pat".into(),
            compose: true,
            ..Default::default()
        };
        let text = format_conversation(&snap, Some("https://j.example/l"));
        assert!(text.contains("New conversation, no earlier messages."));
        assert!(!text.contains("Older messages"));
    }

    #[test]
    fn sender_markdown_cannot_break_the_label() {
        let text = format_conversation(
            &snapshot(vec![msg("**evil**\nname", "x", 1_000, false)]),
            None,
        );
        assert!(text.contains("**evil name** · <t:1:f>"), "{text}");
    }
}
