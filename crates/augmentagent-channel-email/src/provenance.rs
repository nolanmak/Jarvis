//! PII provenance for Gmail drafts (#2391).
//!
//! A draft once carried a third party's live mobile number presented as the
//! owner's, because the owner's profile had no `phone:` at all and the value
//! was inferred from an unrelated contact page. The fix is to make a PII value
//! admissible only when it is traceable to the stored identity record of the
//! person it is attributed to: callers at the write boundary ask
//! [`ProvenanceEvaluator::evaluate`] and omit the field (or ask the owner) for
//! anything that is not [`Provenance::Verified`].
//!
//! The evaluator never returns, suggests or repairs a value — it only reports
//! where a candidate came from, so there is no path by which it can hand a
//! caller a PII value the caller did not already have.

use std::collections::BTreeSet;

use augmentagent_channel_contacts::phone;
use augmentagent_wiki::{Identities, IdentityIndex, PersonPage};

/// Account identifiers `Identities` can act as a source for. One variant per
/// supported platform; the string form is the `IdentityIndex` platform key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountIdentifier {
    Email,
    LinkedIn,
    Discord,
    Twitter,
    Slack,
    Telegram,
    WhatsApp,
    Instagram,
    IMessage,
}

impl AccountIdentifier {
    /// `IdentityIndex::lookup` / `Identities::matches` platform key.
    pub fn platform(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::LinkedIn => "linkedin",
            Self::Discord => "discord",
            Self::Twitter => "twitter",
            Self::Slack => "slack",
            Self::Telegram => "telegram",
            Self::WhatsApp => "whatsapp",
            Self::Instagram => "instagram",
            Self::IMessage => "imessage",
        }
    }

    fn source_present(self, identities: &Identities) -> bool {
        let filled = |v: &[String]| v.iter().any(|s| !s.trim().is_empty());
        let scalar = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
        match self {
            Self::Email => filled(&identities.email),
            Self::LinkedIn => scalar(&identities.linkedin),
            Self::Discord => scalar(&identities.discord),
            Self::Twitter => scalar(&identities.twitter),
            Self::Slack => scalar(&identities.slack),
            Self::Telegram => filled(&identities.telegram),
            Self::WhatsApp => filled(&identities.whatsapp),
            Self::Instagram => filled(&identities.instagram),
            // `imessage` lookup falls back to `phone`, so either is a source.
            Self::IMessage => filled(&identities.imessage) || filled(&identities.phone),
        }
    }
}

/// A personally identifying field a draft may want to state about someone.
///
/// Date of birth is listed deliberately even though `Identities` has no
/// source for it: the point is that it always evaluates as
/// [`Provenance::AbsentSource`] rather than being left to a generator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiiField {
    Phone,
    Address,
    DateOfBirth,
    Account(AccountIdentifier),
}

impl PiiField {
    /// Canonical comparison key for a candidate. `None` means the candidate
    /// cannot be compared to any stored record at all — an unnormalizable
    /// phone must never fall back to raw-string equality.
    fn canonical(self, candidate: &str) -> Option<String> {
        match self {
            Self::Phone => phone::normalize(candidate),
            Self::Address | Self::Account(_) => Some(candidate.to_string()),
            Self::DateOfBirth => None,
        }
    }

    /// `true` if `identities` stores `key` for this field.
    fn stored_by(self, identities: &Identities, key: &str) -> bool {
        match self {
            // Both sides go through `normalize`, so `(415) 555-0111` and
            // `+14155550111` are the same record and nothing else is.
            Self::Phone => identities
                .phone
                .iter()
                .filter_map(|stored| phone::normalize(stored))
                .any(|stored| stored == key),
            Self::Address => identities.matches("address", key),
            Self::Account(account) => identities.matches(account.platform(), key),
            Self::DateOfBirth => false,
        }
    }

    /// `true` if `identities` could source this field at all, regardless of
    /// any candidate. Absence is the signal to omit and say so.
    fn source_present(self, identities: &Identities) -> bool {
        match self {
            Self::Phone => identities.phone.iter().any(|p| !p.trim().is_empty()),
            Self::Address => identities.address.as_deref().is_some_and(|a| !a.trim().is_empty()),
            Self::Account(account) => account.source_present(identities),
            Self::DateOfBirth => false,
        }
    }
}

/// Where a candidate PII value came from. Only [`Provenance::Verified`] admits
/// the value into a draft; every other outcome carries no value, not even the
/// stored one it was compared against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    /// Stored on the intended person's own page.
    Verified,
    /// The intended person has no stored value for this field — omit the
    /// field and state the omission, or ask the owner.
    AbsentSource,
    /// Not traceable to any stored identity record.
    Unresolved,
    /// Stored, but on another person taking part in this message.
    ParticipantMismatch,
    /// Stored on someone who is not part of this message at all — the
    /// third-party disclosure case.
    NonparticipantOwned,
}

impl Provenance {
    pub fn is_verified(self) -> bool {
        matches!(self, Self::Verified)
    }
}

/// Decides whether a PII value a draft wants to state about someone is
/// traceable to that person's stored identity record.
///
/// ```
/// use augmentagent_channel_email::{PiiField, Provenance, ProvenanceEvaluator};
/// use augmentagent_wiki::IdentityIndex;
///
/// let index = IdentityIndex::default();
/// let evaluator = ProvenanceEvaluator::new(&index, ["avery-doe"]);
/// // Nothing is stored, so nothing can be stated.
/// assert_eq!(
///     evaluator.evaluate(PiiField::Phone, "avery-doe", "+14155550111"),
///     Provenance::AbsentSource,
/// );
/// ```
pub struct ProvenanceEvaluator<'a> {
    index: &'a IdentityIndex,
    participants: BTreeSet<String>,
}

impl<'a> ProvenanceEvaluator<'a> {
    /// `participants` are the page slugs of everyone this message is about —
    /// the owner plus the people named in it. A slug with no page is simply
    /// never matched, so an unknown participant cannot verify anything.
    pub fn new(
        index: &'a IdentityIndex,
        participants: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            index,
            participants: participants.into_iter().map(Into::into).collect(),
        }
    }

    /// Provenance of `candidate` when attributed to `owner_slug`.
    ///
    /// Fails closed: an owner page that does not exist, an empty candidate and
    /// a field with no representable source all come back non-verified.
    pub fn evaluate(&self, field: PiiField, owner_slug: &str, candidate: &str) -> Provenance {
        let candidate = candidate.trim();
        let Some(owner) = self.page(owner_slug) else {
            return Provenance::AbsentSource;
        };
        if candidate.is_empty() {
            return Provenance::AbsentSource;
        }
        let Some(key) = field.canonical(candidate) else {
            // An unnormalizable phone, or a field with no representable
            // source at all (date of birth).
            return untraceable(field, owner);
        };
        if field.stored_by(&owner.identities, &key) {
            return Provenance::Verified;
        }
        if let Some(elsewhere) = self.held_elsewhere(field, owner, &key) {
            return elsewhere;
        }
        untraceable(field, owner)
    }

    /// Classify `key` by whichever other page stores it, if any. The owner's
    /// own page is excluded, so this never contradicts a verified match.
    fn held_elsewhere(&self, field: PiiField, owner: &PersonPage, key: &str) -> Option<Provenance> {
        let holder = self
            .index
            .pages()
            .iter()
            .find(|page| page.slug != owner.slug && field.stored_by(&page.identities, key))?;
        Some(if self.participants.contains(&holder.slug) {
            Provenance::ParticipantMismatch
        } else {
            Provenance::NonparticipantOwned
        })
    }

    fn page(&self, slug: &str) -> Option<&PersonPage> {
        self.index.pages().iter().find(|page| page.slug == slug)
    }
}

/// Nothing stores the candidate. Whether the owner has a record for the field
/// at all decides between "that is not their number" and "we have no number
/// for them" — the latter is what a reply must state.
fn untraceable(field: PiiField, owner: &PersonPage) -> Provenance {
    if field.source_present(&owner.identities) {
        Provenance::Unresolved
    } else {
        Provenance::AbsentSource
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_wiki::{IdentityIndex, WikiLayout};
    use std::fs;
    use tempfile::TempDir;

    const OWNER: &str = "avery-doe";
    const PARTICIPANT: &str = "blake-roe";
    const OUTSIDER: &str = "casey-poe";

    /// Synthetic `people/*.md` pages — the evaluator only ever reads what an
    /// `IdentityIndex` built from disk can see.
    fn index_with(pages: &[(&str, &str)]) -> (TempDir, IdentityIndex) {
        let dir = TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        fs::create_dir_all(layout.people_dir()).unwrap();
        for (slug, identities) in pages {
            let body = format!("---\nkind: person\nkey: {slug}\nidentities:\n{identities}---\n\n# {slug}\n");
            fs::write(layout.people_dir().join(format!("{slug}.md")), body).unwrap();
        }
        let index = IdentityIndex::build(&layout).unwrap();
        (dir, index)
    }

    fn evaluator(index: &IdentityIndex) -> ProvenanceEvaluator<'_> {
        ProvenanceEvaluator::new(index, [OWNER, PARTICIPANT])
    }

    /// The incident: the owner profile carries no `phone:`, so no candidate
    /// can be accepted for them.
    #[test]
    fn owner_without_stored_phone_is_absent_source() {
        let (_d, index) = index_with(&[
            (OWNER, "  email: [avery@example.com]\n"),
            (PARTICIPANT, "  phone: \"+14155550122\"\n"),
        ]);
        assert_eq!(
            evaluator(&index).evaluate(PiiField::Phone, OWNER, "+14155550144"),
            Provenance::AbsentSource
        );
    }

    #[test]
    fn differently_formatted_stored_phone_is_verified() {
        let (_d, index) = index_with(&[(OWNER, "  phone: \"+14155550111\"\n")]);
        let provenance = evaluator(&index).evaluate(PiiField::Phone, OWNER, "+1 (415) 555-0111");
        assert_eq!(provenance, Provenance::Verified);
        assert!(provenance.is_verified());
    }

    #[test]
    fn phone_owned_by_another_participant_is_mismatched() {
        let (_d, index) = index_with(&[
            (OWNER, "  phone: \"+14155550111\"\n"),
            (PARTICIPANT, "  phone: \"+14155550122\"\n"),
        ]);
        assert_eq!(
            evaluator(&index).evaluate(PiiField::Phone, OWNER, "+14155550122"),
            Provenance::ParticipantMismatch
        );
    }

    /// The exact disclosure class: a live number belonging to an unrelated
    /// stored contact, offered as the owner's.
    #[test]
    fn phone_owned_by_nonparticipant_is_rejected_distinctly() {
        let (_d, index) = index_with(&[
            (OWNER, "  email: [avery@example.com]\n"),
            (PARTICIPANT, "  phone: \"+14155550122\"\n"),
            (OUTSIDER, "  phone: \"+14155550133\"\n"),
        ]);
        assert_eq!(
            evaluator(&index).evaluate(PiiField::Phone, OWNER, "+14155550133"),
            Provenance::NonparticipantOwned
        );
    }

    #[test]
    fn phone_absent_from_the_index_is_unresolved() {
        let (_d, index) = index_with(&[(OWNER, "  phone: \"+14155550111\"\n")]);
        assert_eq!(
            evaluator(&index).evaluate(PiiField::Phone, OWNER, "+14155550144"),
            Provenance::Unresolved
        );
    }

    #[test]
    fn unnormalizable_phone_never_matches_a_stored_string() {
        let (_d, index) = index_with(&[(OWNER, "  phone: \"not a phone\"\n")]);
        assert_eq!(
            evaluator(&index).evaluate(PiiField::Phone, OWNER, "not a phone"),
            Provenance::Unresolved
        );
    }

    #[test]
    fn empty_candidate_is_absent_source() {
        let (_d, index) = index_with(&[(OWNER, "  phone: \"+14155550111\"\n")]);
        assert_eq!(
            evaluator(&index).evaluate(PiiField::Phone, OWNER, "   "),
            Provenance::AbsentSource
        );
    }

    #[test]
    fn stored_address_is_verified_and_a_missing_one_is_absent_source() {
        let (_d, index) = index_with(&[
            (OWNER, "  address: \"12 Example Way, Springfield\"\n"),
            (PARTICIPANT, "  phone: \"+14155550122\"\n"),
        ]);
        let eval = evaluator(&index);
        assert_eq!(
            eval.evaluate(PiiField::Address, OWNER, "12 Example Way, Springfield"),
            Provenance::Verified
        );
        assert_eq!(
            eval.evaluate(PiiField::Address, PARTICIPANT, "12 Example Way, Springfield"),
            Provenance::ParticipantMismatch
        );
    }

    #[test]
    fn date_of_birth_has_no_source_so_it_is_always_absent() {
        let (_d, index) = index_with(&[(OWNER, "  phone: \"+14155550111\"\n")]);
        assert_eq!(
            evaluator(&index).evaluate(PiiField::DateOfBirth, OWNER, "1980-01-01"),
            Provenance::AbsentSource
        );
    }

    #[test]
    fn stored_account_identifier_is_verified_case_insensitively() {
        let (_d, index) = index_with(&[(OWNER, "  email: [avery@example.com]\n")]);
        assert_eq!(
            evaluator(&index).evaluate(
                PiiField::Account(AccountIdentifier::Email),
                OWNER,
                "Avery@Example.com"
            ),
            Provenance::Verified
        );
    }

    #[test]
    fn account_identifier_owned_by_nonparticipant_is_rejected() {
        let (_d, index) = index_with(&[
            (OWNER, "  email: [avery@example.com]\n"),
            (OUTSIDER, "  discord: \"424242\"\n"),
        ]);
        let eval = evaluator(&index);
        assert_eq!(
            eval.evaluate(
                PiiField::Account(AccountIdentifier::Discord),
                OWNER,
                "424242"
            ),
            Provenance::NonparticipantOwned
        );
        // Owner has no `discord:` source at all, so an unknown handle is absent.
        assert_eq!(
            eval.evaluate(
                PiiField::Account(AccountIdentifier::Discord),
                OWNER,
                "515151"
            ),
            Provenance::AbsentSource
        );
    }

    #[test]
    fn unknown_owner_slug_fails_closed() {
        let (_d, index) = index_with(&[(OUTSIDER, "  phone: \"+14155550133\"\n")]);
        let provenance = evaluator(&index).evaluate(PiiField::Phone, OWNER, "+14155550133");
        assert!(!provenance.is_verified());
        assert_eq!(provenance, Provenance::AbsentSource);
    }
}
