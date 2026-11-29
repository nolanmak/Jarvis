//! #2829 — `augmentagent whatsapp compose`: start a new WhatsApp message to a
//! person, as an approval card.
//!
//! The iMessage counterpart is `imessage compose` (#1635). WhatsApp has no
//! automated sender in production: archive reply cards (#1764/#1765) are
//! approved by handing the owner the text and a `wa.me` link to send it, and
//! the archive later confirms the message went out. A composed message reuses
//! exactly that path, so there is no new send code. It is a synthetic
//! `emails` row (`platform = whatsapp`, `kind = compose`, `accountEntityId =
//! whatsapp-history`, `thread_id = whatsapp-history:<jid>`) plus one pending
//! action whose draft is the owner's text. Approve goes through the single
//! `whatsapp_history::WhatsappSender` seam (today `ManualPaste`, which
//! re-checks the outbound denial list), so an automatic sender can replace
//! it later without changing compose.
//!
//! Resolution fails closed:
//!
//! * `me` → the owner's own number: the handle in the iMessage owner
//!   binding, the same record the owner's iMessage self-chat is bound to.
//! * A phone number (`+15555550100`, digits, or `<digits>@s.whatsapp.net`)
//!   → that chat, verbatim.
//! * Otherwise a person from the wiki's people pages (full name, first or
//!   last name, page slug). Their explicit `whatsapp:` identities are the
//!   candidates, falling back to their `phone:` numbers. Two or more people
//!   or numbers ask, nobody refuses.
//! * Groups and `@lid` chats are refused: they have no link to send from.
//! * A chat on the outbound denial list (`whatsapp-history deny-outbound`)
//!   is refused, the same check Approve runs; as for archive cards, no
//!   allowlist entry is needed because nothing is sent automatically.
//!   Nothing is stored until every check passes.

use std::path::{Path, PathBuf};

use augmentagent_channel_whatsapp_history as history;
use augmentagent_messages::people;
use augmentagent_store::{Email, Store};

/// `email.kind` of a composed message (shared with iMessage and Slack).
pub(crate) const COMPOSE_KIND: &str = crate::imessage_compose::COMPOSE_KIND;
/// `emails.messageId` prefix of a composed message.
pub(crate) const COMPOSE_MESSAGE_PREFIX: &str = "whatsapp-compose:";
pub(crate) const PLATFORM: &str = "whatsapp";
const JID_SUFFIX: &str = "@s.whatsapp.net";

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct ComposeArgs {
    /// Who to message: `me` (your own number), a person from the wiki (full
    /// or first name, or page slug), or a phone number.
    #[arg(long)]
    pub to: String,
    /// The message. Use `--body-file -` to read it from stdin instead.
    #[arg(long)]
    pub body: Option<String>,
    /// Path to a file holding the message; `-` for stdin. Mutually exclusive
    /// with `--body`.
    #[arg(long)]
    pub body_file: Option<String>,
    /// Store the pending card. Without it (or with `--dry-run`) the command
    /// only resolves the recipient and prints what would be carded.
    #[arg(long, default_value_t = false, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub post: bool,
    /// Resolve and print; store nothing. Same as omitting `--post`.
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
    #[arg(long, default_value_t = false, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub json: bool,
}

/// Who a composed message goes to, once resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recipient {
    /// `<digits>@s.whatsapp.net`.
    pub jid: String,
    /// The person's page title, or "Me" for the owner.
    pub name: Option<String>,
    pub slug: Option<String>,
}

impl Recipient {
    pub(crate) fn phone(&self) -> String {
        format!("+{}", self.jid.trim_end_matches(JID_SUFFIX))
    }

    pub(crate) fn label(&self) -> String {
        match &self.name {
            Some(n) => format!("{n} <{}>", self.phone()),
            None => self.phone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resolution {
    One(Recipient),
    /// More than one match: ask, never pick.
    Ambiguous { query: String, candidates: Vec<String> },
    /// Nothing usable: fail closed.
    Unknown { query: String, reason: String },
}

fn unknown(query: &str, reason: impl Into<String>) -> Resolution {
    Resolution::Unknown { query: query.to_string(), reason: reason.into() }
}

/// A phone number or phone JID → `<digits>@s.whatsapp.net`; anything else
/// (names, groups, `@lid` ids, short codes) → None. Spaces, dashes, dots and
/// parentheses inside a number are ignored.
pub(crate) fn phone_jid(raw: &str) -> Option<String> {
    let q = raw.trim();
    let q = q.strip_prefix("whatsapp:").unwrap_or(q).trim();
    let number = match q.split_once('@') {
        Some((user, server)) if server.eq_ignore_ascii_case(&JID_SUFFIX[1..]) => user,
        Some(_) => return None,
        None => q,
    };
    let number = number.strip_prefix('+').unwrap_or(number);
    let digits: String = number.chars().filter(|c| !" -.()".contains(*c)).collect();
    ((8..=15).contains(&digits.len())
        && !digits.starts_with('0')
        && digits.bytes().all(|b| b.is_ascii_digit()))
    .then(|| format!("{digits}{JID_SUFFIX}"))
}

/// The owner's own WhatsApp chat, from the iMessage owner binding's handle.
pub(crate) fn owner_jid(store: &Store) -> Result<String, String> {
    match store.imessage_owner_binding() {
        Ok(Some(binding)) => phone_jid(&binding.owner_handle).ok_or_else(|| {
            "the owner's linked handle is not a phone number, so \"me\" cannot be resolved; \
             pass your number instead"
                .to_string()
        }),
        Ok(None) => Err("the owner's own number is not linked yet, so \"me\" cannot be \
                         resolved; pass your number instead"
            .into()),
        Err(e) => Err(format!("reading the owner's number: {e}")),
    }
}

/// A person page's WhatsApp chats: explicit `whatsapp:` phone JIDs, else
/// their `phone:` numbers.
fn page_jids(page: &augmentagent_wiki::PersonPage) -> Vec<String> {
    let collect = |items: &[String]| {
        let mut out: Vec<String> = items.iter().filter_map(|h| phone_jid(h)).collect();
        out.sort();
        out.dedup();
        out
    };
    let explicit = collect(&page.identities.whatsapp);
    if explicit.is_empty() {
        collect(&page.identities.phone)
    } else {
        explicit
    }
}

/// Resolve `query` to one phone JID, or say why not. Never stores anything.
pub(crate) fn resolve_recipient(store: &Store, wiki_root: Option<&Path>, query: &str) -> Resolution {
    let q = query.trim();
    if q.is_empty() {
        return unknown(q, "no recipient given");
    }
    if ["me", "myself", "self"].iter().any(|m| q.eq_ignore_ascii_case(m)) {
        return match owner_jid(store) {
            Ok(jid) => Resolution::One(Recipient { jid, name: Some("Me".into()), slug: None }),
            Err(reason) => unknown(q, reason),
        };
    }
    if q.ends_with("@g.us") || q.ends_with("@lid") {
        return unknown(
            q,
            "group and @lid chats cannot be composed; pass the person's phone number",
        );
    }
    let index = wiki_root.and_then(|wiki| {
        augmentagent_wiki::IdentityIndex::build(&augmentagent_wiki::WikiLayout::new(wiki)).ok()
    });
    if let Some(jid) = phone_jid(q) {
        // Name the person when exactly one page owns this number.
        let owners: Vec<&augmentagent_wiki::PersonPage> = index
            .as_ref()
            .map(|i| i.pages().iter().filter(|p| page_jids(p).contains(&jid)).collect())
            .unwrap_or_default();
        let (name, slug) = match (owners.as_slice(), wiki_root) {
            ([page], Some(wiki)) => (
                Some(crate::imessage_compose::display_name(wiki, &page.slug)),
                Some(page.slug.clone()),
            ),
            _ => (None, None),
        };
        return Resolution::One(Recipient { jid, name, slug });
    }
    let Some(wiki) = wiki_root else {
        return unknown(
            q,
            "no wiki is configured, so people cannot be looked up; pass a phone number instead",
        );
    };
    let Some(index) = index else {
        return unknown(q, "could not read the wiki's people pages");
    };
    let snap = match people::snapshot(wiki) {
        Ok(s) => s,
        Err(e) => return unknown(q, format!("could not read the wiki's people pages: {e}")),
    };
    let n = people::normalize_name(q);
    if n.is_empty() {
        return unknown(q, "no recipient given");
    }
    let exact: std::collections::BTreeSet<String> = snap
        .names
        .iter()
        .filter(|(slug, name)| *name == n || slug == q)
        .map(|(slug, _)| slug.clone())
        .collect();
    let matches = if exact.is_empty() || (!n.contains(' ') && !q.contains('-')) {
        let needle = format!(" {n} ");
        snap.names
            .iter()
            .filter(|(_, name)| format!(" {name} ").contains(&needle))
            .map(|(slug, _)| slug.clone())
            .collect::<std::collections::BTreeSet<_>>()
    } else {
        exact
    };
    let jids_of = |slug: &str| -> Vec<String> {
        let mut out: Vec<String> =
            index.pages().iter().filter(|p| p.slug == slug).flat_map(page_jids).collect();
        out.sort();
        out.dedup();
        out
    };
    let phones = |jids: &[String]| {
        jids.iter().map(|j| format!("+{}", j.trim_end_matches(JID_SUFFIX))).collect::<Vec<_>>()
    };
    match matches.len() {
        0 => unknown(q, format!("no one called “{q}” is in the wiki")),
        1 => {
            let slug = matches.into_iter().next().unwrap_or_default();
            let name = crate::imessage_compose::display_name(wiki, &slug);
            let jids = jids_of(&slug);
            match jids.len() {
                0 => unknown(
                    q,
                    format!(
                        "{name} ({slug}) has no WhatsApp number in the wiki; add \
                         `whatsapp: <number>` under `identities:` on their page, or pass the \
                         number directly"
                    ),
                ),
                1 => Resolution::One(Recipient {
                    jid: jids.into_iter().next().unwrap_or_default(),
                    name: Some(name),
                    slug: Some(slug),
                }),
                _ => Resolution::Ambiguous {
                    query: q.to_string(),
                    candidates: phones(&jids).into_iter().map(|p| format!("{name} via `{p}`")).collect(),
                },
            }
        }
        _ => Resolution::Ambiguous {
            query: q.to_string(),
            candidates: matches
                .iter()
                .map(|slug| {
                    let ps = phones(&jids_of(slug));
                    let via = if ps.is_empty() { "no number".to_string() } else { ps.join(", ") };
                    format!(
                        "{} (`{slug}`, {via})",
                        crate::imessage_compose::display_name(wiki, slug)
                    )
                })
                .collect(),
        },
    }
}

/// What `compose` found or did.
#[derive(Debug, Clone)]
pub(crate) enum ComposeOutcome {
    /// A pending action waiting for its card; nothing is sent.
    Card {
        action_id: String,
        email: Box<Email>,
        recipient: Recipient,
        /// Earlier pending composes to the same chat this one replaced.
        superseded: Vec<String>,
    },
    /// Dry run: what would be carded. Nothing stored, nothing sent.
    Preview { recipient: Recipient },
    Ambiguous { query: String, candidates: Vec<String> },
    /// Refused before anything was stored.
    Unknown { query: String, reason: String },
}

/// Resolve and, unless `dry_run`, store a pending compose action for `body`
/// to `query`. Never sends. Every refusal happens before the store is
/// touched, so a refused compose leaves nothing behind.
pub(crate) fn compose(
    store: &Store,
    wiki_root: Option<&Path>,
    query: &str,
    body: &str,
    dry_run: bool,
) -> ComposeOutcome {
    let refuse = |reason: String| ComposeOutcome::Unknown { query: query.to_string(), reason };
    let body = body.trim();
    if body.is_empty() {
        return refuse("the message is empty".into());
    }
    let recipient = match resolve_recipient(store, wiki_root, query) {
        Resolution::One(r) => r,
        Resolution::Ambiguous { query, candidates } => {
            return ComposeOutcome::Ambiguous { query, candidates }
        }
        Resolution::Unknown { query, reason } => return ComposeOutcome::Unknown { query, reason },
    };
    match store.list_whatsapp_policy(true) {
        Ok((_, denied)) if denied.iter().any(|d| *d == recipient.jid) => {
            return refuse(format!(
                "messages to this chat are denied; run \
                 `augmentagent whatsapp-history allow-outbound {}` to lift it",
                recipient.jid
            ))
        }
        Ok(_) => {}
        Err(e) => return refuse(format!("checking the outbound policy: {e}")),
    }
    if dry_run {
        return ComposeOutcome::Preview { recipient };
    }
    let email = Email {
        message_id: format!("{COMPOSE_MESSAGE_PREFIX}{}", uuid::Uuid::new_v4()),
        thread_id: Some(format!("{}{}", history::THREAD_PREFIX, recipient.jid)),
        from: recipient.label(),
        to: String::new(),
        cc: String::new(),
        attachments: Vec::new(),
        subject: body.lines().next().unwrap_or_default().chars().take(200).collect(),
        // No inbound: the card shows the draft alone.
        body: body.to_string(),
        date: chrono::Utc::now().to_rfc3339(),
        // The archive account, so Approve takes the archive card's manual
        // send path and the archive confirms the message.
        account_entity_id: Some(history::ACCOUNT.into()),
        platform: PLATFORM.into(),
        kind: COMPOSE_KIND.into(),
    };
    // One live compose per chat: a follow-up replaces the earlier card.
    let (action_id, superseded) = match store.create_whatsapp_compose(&email, body) {
        Ok(result) => result,
        Err(e) => return refuse(format!("could not store the message: {e}")),
    };
    ComposeOutcome::Card { action_id, email: Box::new(email), recipient, superseded }
}

/// `augmentagent whatsapp compose`. With `--post` and the Discord token in
/// the environment the card is posted right away, as `imessage compose`
/// does; otherwise the pending row waits for the daemon's approval queue.
pub(crate) async fn run(store: &Store, wiki_root: Option<PathBuf>, args: &ComposeArgs) -> anyhow::Result<()> {
    let body = crate::read_body(args.body.clone(), args.body_file.clone())?;
    let wiki_root = wiki_root.or_else(|| {
        std::env::var_os("WIKI_ROOT").map(PathBuf::from).filter(|p| p.is_dir())
    });
    let dry_run = args.dry_run || !args.post;
    match compose(store, wiki_root.as_deref(), &args.to, &body, dry_run) {
        ComposeOutcome::Preview { recipient } => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "dry_run": true,
                        "to": recipient.label(),
                        "jid": recipient.jid,
                        "person": recipient.slug,
                        "stored": false,
                    })
                );
            } else {
                println!(
                    "dry run: would card a new WhatsApp message to {}; nothing stored or sent. \
                     Add --post to raise the card.",
                    recipient.label()
                );
            }
            Ok(())
        }
        ComposeOutcome::Card { action_id, recipient, superseded, .. } => {
            let posted = crate::imessage_compose::post_card_now(store, &action_id).await;
            if let Err(e) = &posted {
                // Release the initial posting reservation to the ordinary queue.
                store.with_conn(|c| {
                    c.execute(
                        "UPDATE actions SET nudgeCount=0 WHERE id=?1 AND status='pending'",
                        [&action_id],
                    )
                })?;
                tracing::info!(action_id, "compose card left for the approval queue: {e}");
            }
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "action_id": action_id,
                        "to": recipient.label(),
                        "jid": recipient.jid,
                        "person": recipient.slug,
                        "superseded": superseded,
                        "approval_card_posted": posted.is_ok(),
                    })
                );
            } else {
                let short = &action_id[..8.min(action_id.len())];
                let state = if posted.is_ok() {
                    "approval card posted"
                } else {
                    "pending approval (the card is queued)"
                };
                println!(
                    "{state}: new WhatsApp message to {} (ref {short}). Nothing is sent \
                     automatically: Approve gives you the text and a WhatsApp link to send it.",
                    recipient.label()
                );
                if !superseded.is_empty() {
                    println!("replaced {} earlier pending compose(s) to the same chat", superseded.len());
                }
            }
            Ok(())
        }
        ComposeOutcome::Ambiguous { query, candidates } => anyhow::bail!(
            "“{query}” matches more than one person or number; nothing stored. Use one of: {}",
            candidates.join("; ")
        ),
        ComposeOutcome::Unknown { reason, .. } => anyhow::bail!("not composed: {reason}; nothing stored"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_approval_discord::ApprovalActionOutcome;
    use std::sync::Arc;
    use tempfile::TempDir;

    const OWNER: &str = "+15555550100"; // pii-ok synthetic
    const OWNER_JID: &str = "15555550100@s.whatsapp.net"; // pii-ok synthetic
    const JANE_JID: &str = "15555550123@s.whatsapp.net"; // pii-ok synthetic
    const SAM_PHONE: &str = "+15555550144"; // pii-ok synthetic
    const SAM_JID: &str = "15555550144@s.whatsapp.net"; // pii-ok synthetic

    struct Fixture {
        store: Arc<Store>,
        wiki: PathBuf,
        _dir: TempDir,
    }

    fn write_person(wiki: &Path, slug: &str, title: &str, front: &str) {
        let people = wiki.join("people");
        std::fs::create_dir_all(&people).unwrap();
        std::fs::write(
            people.join(format!("{slug}.md")),
            format!("---\nkind: person\nkey: {slug}\n{front}---\n# {title}\n"),
        )
        .unwrap();
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let wiki = dir.path().join("wiki");
        write_person(&wiki, "jane-doe", "Jane Doe", &format!("identities:\n  whatsapp: [\"{JANE_JID}\", \"111222333444555@lid\"]\n"));
        write_person(&wiki, "sam-lee", "Sam Lee", &format!("identities:\n  phone: [\"{SAM_PHONE}\"]\n"));
        write_person(&wiki, "jane-roe", "Jane Roe", "identities:\n  email: [\"jr@example.com\"]\n");
        write_person(&wiki, "two-num", "Two Num", "identities:\n  whatsapp: [\"15555550161\", \"15555550162\"]\n");
        let store = Arc::new(Store::open(&dir.path().join("data.db")).unwrap());
        Fixture { store, wiki, _dir: dir }
    }

    fn reason(o: ComposeOutcome) -> String {
        match o {
            ComposeOutcome::Unknown { reason, .. } => reason,
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    fn one(r: Resolution) -> Recipient {
        match r {
            Resolution::One(r) => r,
            other => panic!("expected One, got {other:?}"),
        }
    }

    #[test]
    fn phone_numbers_and_phone_jids_map_to_the_whatsapp_jid() {
        assert_eq!(phone_jid(OWNER).as_deref(), Some(OWNER_JID));
        assert_eq!(phone_jid("15555550100").as_deref(), Some(OWNER_JID));
        assert_eq!(phone_jid("+1 (555) 555-0100").as_deref(), Some(OWNER_JID));
        assert_eq!(phone_jid(OWNER_JID).as_deref(), Some(OWNER_JID));
        assert_eq!(phone_jid("whatsapp:15555550100@S.WhatsApp.net").as_deref(), Some(OWNER_JID));
        for bad in ["Jane", "", "+0123456789", "12345", "1234567890123456", "120363001234567890@g.us", "111222333444555@lid", "jane@example.com"] {
            assert_eq!(phone_jid(bad), None, "{bad}");
        }
    }

    #[test]
    fn me_resolves_to_the_owners_own_number_from_the_owner_binding() {
        let f = fixture();
        let missing = resolve_recipient(&f.store, Some(&f.wiki), "me");
        assert!(matches!(&missing, Resolution::Unknown { reason, .. } if reason.contains("not linked")), "{missing:?}");
        f.store.bind_imessage_owner("owner-chat", OWNER, true, 0).unwrap();
        for q in ["me", "Me", " myself "] {
            let r = one(resolve_recipient(&f.store, Some(&f.wiki), q));
            assert_eq!(r.jid, OWNER_JID);
            assert_eq!(r.label(), format!("Me <{OWNER}>"));
        }
    }

    #[test]
    fn me_refuses_when_the_owner_handle_is_not_a_phone() {
        let f = fixture();
        f.store.bind_imessage_owner("owner-chat", "owner@example.invalid", true, 0).unwrap();
        let r = resolve_recipient(&f.store, Some(&f.wiki), "me");
        assert!(matches!(&r, Resolution::Unknown { reason, .. } if reason.contains("not a phone number")), "{r:?}");
    }

    #[test]
    fn contacts_resolve_through_whatsapp_identities_then_phone_numbers() {
        let f = fixture();
        let jane = one(resolve_recipient(&f.store, Some(&f.wiki), "Jane Doe"));
        assert_eq!((jane.jid.as_str(), jane.slug.as_deref()), (JANE_JID, Some("jane-doe")));
        assert_eq!(jane.label(), "Jane Doe <+15555550123>"); // pii-ok synthetic
        let sam = one(resolve_recipient(&f.store, Some(&f.wiki), "Sam"));
        assert_eq!(sam.jid, SAM_JID);
        // A direct number is named when one page owns it.
        let direct = one(resolve_recipient(&f.store, Some(&f.wiki), SAM_PHONE));
        assert_eq!(direct.name.as_deref(), Some("Sam Lee"));
        assert_eq!(one(resolve_recipient(&f.store, None, SAM_PHONE)).name, None);
    }

    #[test]
    fn ambiguous_and_unknown_people_ask_or_refuse() {
        let f = fixture();
        assert!(matches!(resolve_recipient(&f.store, Some(&f.wiki), "Jane"), Resolution::Ambiguous { .. }));
        assert!(matches!(resolve_recipient(&f.store, Some(&f.wiki), "Two Num"), Resolution::Ambiguous { candidates, .. } if candidates.len() == 2));
        let none = resolve_recipient(&f.store, Some(&f.wiki), "Jane Roe");
        assert!(matches!(&none, Resolution::Unknown { reason, .. } if reason.contains("whatsapp: <number>")), "{none:?}");
        assert!(matches!(resolve_recipient(&f.store, Some(&f.wiki), "Nobody"), Resolution::Unknown { .. }));
        assert!(matches!(resolve_recipient(&f.store, None, "Jane Doe"), Resolution::Unknown { .. }));
        for q in ["120363001234567890@g.us", "111222333444555@lid"] {
            assert!(matches!(resolve_recipient(&f.store, Some(&f.wiki), q), Resolution::Unknown { .. }), "{q}");
        }
    }

    #[test]
    fn compose_creates_a_pending_whatsapp_archive_card() {
        let f = fixture();
        // No allowlist entry needed: only a denial refuses.
        let out = compose(&f.store, Some(&f.wiki), "Jane Doe", "on my way", false);
        let ComposeOutcome::Card { action_id, email, recipient, superseded } = out else {
            panic!("expected Card, got {out:?}");
        };
        assert!(superseded.is_empty());
        assert_eq!(recipient.jid, JANE_JID);
        assert_eq!(email.platform, "whatsapp");
        assert_eq!(email.kind, "compose");
        assert!(email.message_id.starts_with(COMPOSE_MESSAGE_PREFIX));
        assert_eq!(email.thread_id.as_deref(), Some(&*format!("whatsapp-history:{JANE_JID}")));
        assert!(history::reply::is_history_card(&email));
        let row = f.store.get_action_with_email(&action_id).unwrap().unwrap();
        assert_eq!(row.action.status, "pending");
        assert_eq!(row.action.draft_body.as_deref(), Some("on my way"));
        assert_eq!((row.email.platform.as_str(), row.email.kind.as_str()), ("whatsapp", "compose"));
        assert_eq!(row.email.from, "Jane Doe <+15555550123>"); // pii-ok synthetic
        assert!(history::reply::is_history_card(&row.email));
        // The Discord card: a new message, addressed To the person, draft alone.
        let card = serde_json::to_value(augmentagent_approval_discord::approval_message(
            &action_id, &row.email, "on my way", 0,
        ))
        .unwrap();
        let embed = &card["embeds"][0];
        assert_eq!(embed["title"], "New message · WhatsApp");
        assert_eq!(embed["description"], "on my way");
        assert!(embed["fields"].as_array().unwrap().iter().any(|f| f["name"] == "To"), "{embed}");
        // A follow-up replaces the earlier pending card.
        let ComposeOutcome::Card { superseded, .. } = compose(&f.store, Some(&f.wiki), JANE_JID, "actually 9", false) else {
            panic!()
        };
        assert_eq!(superseded, vec![action_id]);
        assert_eq!(f.store.pending_actions().unwrap().len(), 1);
    }

    #[test]
    fn refusals_store_nothing_and_dry_run_previews() {
        let f = fixture();
        assert!(reason(compose(&f.store, Some(&f.wiki), "Jane Doe", "  ", false)).contains("empty"));
        f.store.deny_whatsapp_outbound(JANE_JID).unwrap();
        let r = reason(compose(&f.store, Some(&f.wiki), "Jane Doe", "hi", false));
        assert!(r.contains("whatsapp-history allow-outbound 15555550123@s.whatsapp.net"), "{r}"); // pii-ok synthetic
        f.store.allow_whatsapp_outbound(JANE_JID).unwrap();
        let preview = compose(&f.store, Some(&f.wiki), "Jane Doe", "hi", true);
        assert!(matches!(&preview, ComposeOutcome::Preview { recipient } if recipient.jid == JANE_JID), "{preview:?}");
        assert!(f.store.pending_actions().unwrap().is_empty());
    }

    /// Approve goes through the archive card's existing path: the owner gets
    /// the text and a `wa.me` link; nothing is sent automatically, and a
    /// denial between compose and Approve refuses.
    #[tokio::test]
    async fn approve_hands_the_owner_the_text_and_link_through_the_existing_path() {
        let f = fixture();
        f.store.bind_imessage_owner("owner-chat", OWNER, true, 0).unwrap();
        let ComposeOutcome::Card { action_id, .. } =
            compose(&f.store, Some(&f.wiki), "me", "buy milk\n\n<!--aa:assumes\nstore is open\n-->", false)
        else {
            panic!()
        };
        let approver = crate::test_support::approver_with_store(Arc::clone(&f.store));
        f.store.deny_whatsapp_outbound(OWNER_JID).unwrap();
        let out = approver.run_approve(&action_id).await;
        assert!(matches!(&out, ApprovalActionOutcome::Failed { message } if message.contains("allow-outbound")), "{out:?}");
        f.store.allow_whatsapp_outbound(OWNER_JID).unwrap();
        let out = approver.run_approve(&action_id).await;
        let ApprovalActionOutcome::ManualSendReady { link, text } = out else {
            panic!("expected ManualSendReady, got {out:?}");
        };
        assert_eq!(link.as_deref(), Some("https://wa.me/15555550100")); // pii-ok synthetic
        assert_eq!(text, "buy milk");
        let row = f.store.get_action_with_email(&action_id).unwrap().unwrap();
        assert_eq!(row.action.status, "approved");
        // A second Approve does not hand it out twice.
        assert!(!matches!(approver.run_approve(&action_id).await, ApprovalActionOutcome::ManualSendReady { .. }));
    }
}
