//! #2388 — the compose idempotency key and the draft reconciliation it
//! drives, over the public `GmailApi` surface.

use std::sync::Mutex;

use async_trait::async_trait;
use augmentagent_channel_email::gmail::{compose_key, ComposeIdentity, DraftCandidate, DraftReconciliation, GmailApi, GmailError};
use augmentagent_store::Email;

const ENTITY: &str = "entity-synthetic";
const TO: &str = "Dana Example <dana@example.com>";
const SUBJECT: &str = "Ground floor";
const BODY: &str = "Body text";

fn identity<'a>(thread_id: Option<&'a str>, to: &'a str, subject: &'a str) -> ComposeIdentity<'a> {
    ComposeIdentity { entity_id: ENTITY, thread_id, to, subject, body: BODY }
}

fn candidate(draft_id: &str, thread_id: Option<&str>, to: &str, subject: &str, key: Option<&str>) -> DraftCandidate {
    DraftCandidate { draft_id: draft_id.into(), thread_id: thread_id.map(str::to_string), to: to.into(), subject: subject.into(), compose_key: key.map(str::to_string) }
}

#[test]
fn compose_key_is_stable_across_equivalent_compose_inputs() {
    let a = compose_key(&identity(Some("t-1"), "Dana Example <Dana@Example.com>, bo@example.org", "Re: Ground floor"));
    let b = compose_key(&identity(Some(" t-1 "), "bo@example.org ,  dana@example.com", "  ground FLOOR  "));
    assert_eq!(a, b, "equivalent recipient/subject formatting must key the same");
    assert_eq!(a.len(), 64, "the key is an opaque sha256 hex digest: {a}");
    assert!(a.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)), "the key must be lower-case hex: {a}");
    assert!(!a.to_lowercase().contains("body"), "the key must not carry the draft body: {a}");
}

#[test]
fn compose_key_changes_with_every_identity_field() {
    let base = identity(Some("t-1"), TO, SUBJECT);
    let key = compose_key(&base);
    let mutations = [
        ("entity", ComposeIdentity { entity_id: "entity-other", ..base }),
        ("thread", ComposeIdentity { thread_id: Some("t-2"), ..base }),
        ("absent thread", ComposeIdentity { thread_id: None, ..base }),
        ("recipient", ComposeIdentity { to: "someone-else@example.com", ..base }),
        ("extra recipient", ComposeIdentity { to: "dana@example.com, bo@example.org", ..base }),
        ("subject", ComposeIdentity { subject: "First floor", ..base }),
        ("body", ComposeIdentity { body: "Body text, revised", ..base }),
    ];
    for (field, mutated) in mutations {
        assert_ne!(key, compose_key(&mutated), "a changed {field} must change the compose key");
    }
}

#[test]
fn candidate_narrowing_takes_the_thread_or_the_recipients_and_subject() {
    let on_thread = candidate("d-1", Some("t-1"), TO, SUBJECT, None);
    let standalone = candidate("d-2", None, "DANA@example.com", "Re: Ground floor", None);
    let elsewhere = candidate("d-3", None, "someone-else@example.com", SUBJECT, None);

    let threaded = identity(Some("t-1"), TO, SUBJECT);
    assert!(on_thread.could_be(&threaded));
    assert!(!standalone.could_be(&threaded), "a reply belongs on its thread");

    let fresh = identity(None, TO, SUBJECT);
    assert!(standalone.could_be(&fresh));
    assert!(!elsewhere.could_be(&fresh), "different recipients, different compose");
}

/// The reported case: a queued compose is retried after its draft already
/// landed. The second attempt must adopt that draft, not write a second one.
#[tokio::test]
async fn a_retried_compose_adopts_its_own_draft_instead_of_drafting_twice() {
    let identity = identity(Some("t-1"), TO, SUBJECT);
    let key = compose_key(&identity);
    let fake = FakeGmail::finding(Ok(vec![
        // Same thread, same subject, same recipients — but not this compose.
        candidate("d-unkeyed", Some("t-1"), TO, SUBJECT, None),
        candidate("d-other-key", Some("t-1"), TO, SUBJECT, Some("not-this-one")),
        candidate("d-keyed", Some("t-1"), TO, SUBJECT, Some(&key)),
    ]));

    match fake.reconcile_compose_draft(ENTITY, &identity).await {
        DraftReconciliation::Adopted(c) => assert_eq!(c.draft_id, "d-keyed"),
        other => panic!("the draft carrying this compose's key must be adopted, got {other:?}"),
    }
    assert_eq!(*fake.created.lock().unwrap(), 0, "an adopted draft must not be re-created");
}

/// Absent, ambiguous and unsearchable are three different answers, and only
/// the first lets the attempt go ahead and draft.
#[tokio::test]
async fn reconciliation_separates_absent_from_ambiguous_and_from_a_failed_lookup() {
    let threaded = identity(Some("t-1"), TO, SUBJECT);
    let key = compose_key(&threaded);
    let absent = FakeGmail::finding(Ok(vec![
        candidate("d-unkeyed", Some("t-1"), TO, SUBJECT, None),
        // This compose's key, but on another thread.
        candidate("d-elsewhere", Some("t-9"), TO, SUBJECT, Some(&key)),
    ]));
    assert_eq!(absent.reconcile_compose_draft(ENTITY, &threaded).await, DraftReconciliation::Absent);
    assert_eq!(
        absent.create_keyed_draft(ENTITY, TO, SUBJECT, BODY, Some("t-1"), &key).await.unwrap(),
        "draft-1",
        "the keyed path must fall back to create_draft for a fake that doesn't model it"
    );

    let fresh = identity(None, TO, SUBJECT);
    let twin = compose_key(&fresh);
    let ambiguous = FakeGmail::finding(Ok(vec![
        candidate("d-first", None, TO, SUBJECT, Some(&twin)),
        candidate("d-second", None, TO, SUBJECT, Some(&twin)),
    ]));
    match ambiguous.reconcile_compose_draft(ENTITY, &fresh).await {
        DraftReconciliation::Ambiguous(found) => {
            let ids: Vec<&str> = found.iter().map(|c| c.draft_id.as_str()).collect();
            assert_eq!(ids, ["d-first", "d-second"]);
        }
        other => panic!("duplicate keys must be ambiguous, got {other:?}"),
    }

    let refused = FakeGmail::finding(Err("GMAIL_LIST_DRAFTS → 503".into()));
    match refused.reconcile_compose_draft(ENTITY, &threaded).await {
        DraftReconciliation::LookupFailed(why) => assert!(why.contains("503"), "{why}"),
        other => panic!("a lookup failure must not read as absent, got {other:?}"),
    }
}

/// A Gmail fake that models only the methods `GmailApi` has always required
/// plus one scripted lookup result, so compiling it is also the assertion
/// that the #2388 trait defaults keep pre-existing impls working.
struct FakeGmail {
    found: Result<Vec<DraftCandidate>, String>,
    created: Mutex<usize>,
}

impl FakeGmail {
    fn finding(found: Result<Vec<DraftCandidate>, String>) -> Self {
        Self { found, created: Mutex::new(0) }
    }
}

#[async_trait]
impl GmailApi for FakeGmail {
    async fn fetch_unread(&self, _e: &str, _limit: u32) -> Result<Vec<Email>, GmailError> {
        Ok(Vec::new())
    }
    async fn fetch_with_query(&self, _e: &str, _q: &str, _limit: u32) -> Result<Vec<Email>, GmailError> {
        Ok(Vec::new())
    }
    async fn create_draft(&self, _e: &str, _to: &str, _s: &str, _b: &str, _t: Option<&str>) -> Result<String, GmailError> {
        let mut n = self.created.lock().unwrap();
        *n += 1;
        Ok(format!("draft-{n}"))
    }
    async fn send_draft(&self, _e: &str, _d: &str) -> Result<Option<String>, GmailError> {
        Ok(None)
    }
    async fn delete_draft(&self, _e: &str, _d: &str) -> Result<(), GmailError> {
        Ok(())
    }
    async fn find_compose_drafts(&self, _e: &str, identity: &ComposeIdentity<'_>) -> Result<Vec<DraftCandidate>, GmailError> {
        match &self.found {
            Ok(found) => Ok(found.iter().filter(|c| c.could_be(identity)).cloned().collect()),
            Err(message) => Err(GmailError::Composio { message: message.clone() }),
        }
    }
}
