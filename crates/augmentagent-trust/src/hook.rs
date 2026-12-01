//! D10 — the PreToolUse hook every acting agent runs before WebFetch, a
//! send/compose/post command, or a Write/Edit: refuse when the content
//! carries a link whose domain this session saw from a sender ranked
//! `unknown` or lower (D12 provenance). Everything else is allowed; tools
//! are never removed (N9).

use std::sync::OnceLock;

use augmentagent_store::Store;
use regex::Regex;
use serde_json::Value;

/// The CLI subcommand the hook runs (`augmentagent inbound hook`). The Codex
/// bridge recognises it to drop native web instead of refusing to launch.
pub const HOOK_SUBCOMMAND: &str = "inbound hook";

/// Tools the hook inspects.
pub const HOOK_MATCHER: &str = "WebFetch|Bash|Write|Edit";

fn outbound_command() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:gmail\s+(?:send|send-now|compose|reply|draft)|imessage\s+(?:compose|send)|socialapi\s+(?:dm|comment)|linkedin\s+(?:\S+\s+)?(?:dm|send|message|comment|post)|whatsapp\s+(?:\S+\s+)?(?:send|compose)|slack\s+(?:compose|send)|telegram\s+send|aa-gh\s+issue)\b",
        )
        .expect("outbound command pattern")
    })
}

/// The text the hook checks for a tool call, or `None` when the call is not
/// one it guards.
fn guarded_text(input: &Value) -> Option<String> {
    let tool = input.get("tool_name").and_then(Value::as_str)?;
    let args = input.get("tool_input")?;
    let field = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
    match tool {
        "WebFetch" => field("url").map(|u| format!("{u} {}", field("prompt").unwrap_or_default())),
        "Bash" => field("command").filter(|c| outbound_command().is_match(c)),
        "Write" => field("content"),
        "Edit" => field("new_string"),
        _ => None,
    }
}

/// `Some(reason)` to deny the call. With no session there is no provenance
/// to check, so the call is allowed.
pub fn decide(store: &Store, session: Option<&str>, input: &Value) -> Option<String> {
    let session = session.filter(|s| !s.is_empty())?;
    let text = guarded_text(input)?;
    let domain = crate::gate::low_trust_link(store, session, &text)?;
    Some(format!(
        "Blocked by inbound trust: this contains a link to {domain}, which came from a sender the owner \
         does not know (or one classified as junk or scam). Do not open, send or save it. If the owner wants \
         it, they can forward it themselves or run `augmentagent inbound release` for that sender."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn setup() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        // The agent read an unknown sender's message with a link in this session.
        crate::gate::view(&store, "gmail", "m-unknown", "verify at https://evil.example.com/x",
            crate::gate::Purpose::AgentRead { owner_present: true }, Some("s1"));
        (dir, store)
    }

    fn call(tool: &str, input: Value) -> Value {
        json!({"tool_name": tool, "tool_input": input})
    }

    #[test]
    fn fetching_sending_or_saving_a_low_trust_link_is_denied() {
        let (_d, s) = setup();
        let deny = |v: Value| decide(&s, Some("s1"), &v);
        assert!(deny(call("WebFetch", json!({"url": "https://login.evil.example.com/a", "prompt": "summarize"}))).is_some());
        assert!(deny(call("Bash", json!({"command": "augmentagent gmail compose --to a@b.example --body 'see evil.example.com/x' --post"}))).is_some());
        assert!(deny(call("Bash", json!({"command": "augmentagent imessage compose --to Jane --body 'hxxps://evil[.]example[.]com' --post"}))).is_some(), "re-fanged");
        assert!(deny(call("Write", json!({"file_path": "/wiki/people/x.md", "content": "link: https://evil.example.com"}))).is_some());
        let reason = deny(call("WebFetch", json!({"url": "https://evil.example.com"}))).unwrap();
        assert!(reason.contains("example.com") && reason.contains("inbound release"));
    }

    #[test]
    fn everything_else_is_allowed() {
        let (_d, s) = setup();
        let allow = |v: Value| decide(&s, Some("s1"), &v).is_none();
        assert!(allow(call("WebFetch", json!({"url": "https://docs.rust-lang.org/book"}))));
        assert!(allow(call("Bash", json!({"command": "curl https://evil.example.com"}))), "only outbound sends are inspected in Bash");
        assert!(allow(call("Bash", json!({"command": "augmentagent gmail compose --to a@b.example --body 'see https://github.com/x' --post"}))));
        assert!(allow(call("Read", json!({"file_path": "/x"}))));
        assert!(decide(&s, Some("other-session"), &call("WebFetch", json!({"url": "https://evil.example.com"}))).is_none());
        assert!(decide(&s, None, &call("WebFetch", json!({"url": "https://evil.example.com"}))).is_none());
    }
}
