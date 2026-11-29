//! #2859 — a Revise note that re-addresses the draft ("send to b@x.example
//! instead"). The redraft model only rewrites the body, so without this the
//! old To stayed in the row, on the card and in the Gmail draft, and Approve
//! would have sent to it. Read straight from the owner's note, never from the
//! model, and conservatively: a change needs exactly one address after a clear
//! re-address phrase. Anything that only looks like one keeps the old To and
//! says so on the card.

/// What a Revise note asks of the recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipientRequest {
    /// The note says nothing about the recipient.
    Unchanged,
    /// The note clearly re-addresses the draft to this one address.
    Change(String),
    /// The note seems to touch the recipient, but not clearly enough to act.
    Unclear,
}

/// Starts the card note shown when [`RecipientRequest::Unclear`] kept the To.
pub const RECIPIENT_UNCHANGED: &str = "Recipient unchanged";

pub fn recipient_request(note: &str) -> RecipientRequest {
    todo!("#2859: {note}")
}

/// The card note for a kept recipient.
pub fn unchanged_note(to: &str) -> String {
    format!(
        "{RECIPIENT_UNCHANGED}: still addressed to {to}. To change it, Revise with \
         \"send to name@example.com instead\"."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use RecipientRequest::{Change, Unchanged, Unclear};

    fn change(addr: &str) -> RecipientRequest {
        Change(addr.into())
    }

    #[test]
    fn a_clear_re_address_names_the_new_recipient() {
        for (note, want) in [
            ("send to b@example.com instead", "b@example.com"),
            ("Send it to B@Example.com instead.", "b@example.com"),
            ("please address this to b@example.com", "b@example.com"),
            ("redirect the email to <b@example.com>", "b@example.com"),
            ("change the recipient to b@example.com and make it shorter", "b@example.com"),
            ("Recipient should be b@example.com", "b@example.com"),
            ("To: b@example.com", "b@example.com"),
            ("shorter please\nto: b@example.com", "b@example.com"),
        ] {
            assert_eq!(recipient_request(note), change(want), "{note:?}");
        }
    }

    #[test]
    fn notes_that_only_edit_the_body_leave_the_recipient_alone() {
        for note in [
            "make it shorter",
            "mention they can reach me at b@example.com",
            "tell them to send the files to b@example.com",
            "say we will talk to them tomorrow",
            "",
        ] {
            assert_eq!(recipient_request(note), Unchanged, "{note:?}");
        }
    }

    #[test]
    fn ambiguous_recipient_notes_never_change_the_recipient() {
        for note in [
            "send it to Sarah instead",
            "send to a@example.com and b@example.com",
            "change the recipient to a@example.com, not c@example.com",
            "also send to b@example.com",
            "cc b@example.com",
            "send to b@example.com too",
            "don't send to b@example.com",
            "change the recipient",
        ] {
            assert_eq!(recipient_request(note), Unclear, "{note:?}");
        }
    }

    #[test]
    fn the_unchanged_note_names_the_kept_recipient() {
        let note = unchanged_note("a@example.com");
        assert!(note.starts_with(RECIPIENT_UNCHANGED), "{note}");
        assert!(note.contains("a@example.com"), "{note}");
    }
}
