//! #1635 — `augmentagent imessage compose`: start a new iMessage to a named
//! person, as an approval card.
//!
//! #1310 made iMessage *replies* work: an inbound text in an allowlisted
//! conversation becomes a draft card, and Approve queues the send for the Mac
//! sender. This is the other half, the one every other send-capable platform
//! already has (`gmail compose --post`, `slack compose`, `linkedin dm`,
//! `socialapi dm`): the owner, or the agent on the owner's instruction, says
//! what to text whom, and ONE card appears. Nothing is sent until Approve.
//!
//! Everything downstream of the card is reused unchanged. A composed message
//! is a synthetic `emails` row (`kind = compose`, `thread_id =
//! imessage:<chat_identifier>`) plus one pending action whose draft is the
//! owner's text; `approve_imessage` resolves the send target from that thread
//! id through the bundle index and re-checks the outbound allowlist and the
//! kill-switch, exactly as it does for a reply.
//!
//! Resolution fails closed, as `slack compose` does:
//!
//! * `--to` is a phone number or Apple-ID email → that handle, verbatim.
//! * Otherwise a person from the wiki's people pages (full name, first or last
//!   name, page slug); two or more matches ask, nobody matches refuses. The
//!   person's explicit `imessage:` identities are the candidate
//!   handles; the ones that have a 1:1 iMessage conversation in the bundle
//!   are usable, and if several are, the owner is asked which.
//! * `--to "#<group title>"` or `--chat-guid <guid>` → an exported iMessage
//!   group (#2321): exactly one match by title (case-insensitive) or GUID, or
//!   nothing. The card's To lists the members; Approve queues a `chat_guid`
//!   send, as a group reply card does (#1738).
//! * `--to` repeated (`--to Jane --to Sam`) → the existing group whose members
//!   are exactly those people, and `--to imessage:chat…` (a thread id) → that
//!   group (#3174). Same card and Approve path; a new group is never started.
//! * The handle must have an exported `iMessage` conversation (SMS and RCS
//!   are refused with the same words `approve_imessage` uses unless
//!   `AUGMENTAGENT_IMESSAGE_SMS_ENABLED` is on, #2283; a handle never
//!   texted from this Apple ID gets "text them once from the Mac", #2320), and
//!   the conversation must be on `allow-outbound`, keyed on the chat
//!   identifier for groups too. Nothing is stored until every check passes.

use std::path::{Path, PathBuf};

use augmentagent_channel_imessage::{resolve_target_for, Bundle, Conversation, ImessageTarget};
use augmentagent_messages::{handles, people};
use augmentagent_store::{Email, Store};

/// `email.kind` of a composed message (shared wording with Slack, #1290).
pub(crate) const COMPOSE_KIND: &str = "compose";
/// Between the recipient and a non-iMessage service in a compose card's To
/// field (#2283); the card layout reads the service back from it.
pub(crate) const COMPOSE_SERVICE_SEPARATOR: &str = " · via ";
/// `emails.messageId` prefix of a composed message.
pub(crate) const COMPOSE_MESSAGE_PREFIX: &str = "imessage-compose:";

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct ComposeArgs {
    /// Who to text: a person from the wiki (full or first name, or page slug),
    /// a phone number, an Apple-ID email, or `#<group title>` for an exported
    /// iMessage group chat (#2321), or a group's thread id
    /// (`imessage:chat…`). Repeat it to name an existing group by its members:
    /// `--to Jane --to Sam` (#3174).
    #[arg(long, required_unless_present = "chat_guid", conflicts_with = "chat_guid")]
    pub to: Vec<String>,
    /// An exported iMessage group by its chat GUID, when two groups share a
    /// title (the ambiguity answer lists each GUID).
    #[arg(long)]
    pub chat_guid: Option<String>,
    /// The text to send. Use `--body-file -` to read it from stdin instead.
    #[arg(long)]
    pub body: Option<String>,
    /// Path to a file holding the text; `-` for stdin. Mutually exclusive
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
    /// #1640 — propose a send time ("tomorrow 9am", an RFC 3339 time, …).
    /// Requires `--post`: the card shows "[sends: <local time>]" and Approve
    /// arms the schedule instead of sending now, as `gmail compose
    /// --send-at` does. The text is queued for the Mac when it comes due.
    #[arg(long)]
    pub send_at: Option<String>,
    #[arg(long, default_value_t = false, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub json: bool,
}

impl ComposeArgs {
    /// The recipient query `compose` resolves: `--to` verbatim, or
    /// `chat-guid:<guid>` for `--chat-guid`, `members:<a>; <b>` for a
    /// repeated `--to`.
    pub(crate) fn query(&self) -> String {
        match (self.to.as_slice(), &self.chat_guid) {
            (_, Some(guid)) => format!("{CHAT_GUID_PREFIX}{}", guid.trim()),
            ([to], None) => to.clone(),
            ([], None) => String::new(),
            (many, None) => format!("{MEMBERS_PREFIX}{}", many.join(MEMBERS_SEPARATOR)),
        }
    }
}

/// Query prefix that selects a group by exported chat GUID.
const CHAT_GUID_PREFIX: &str = "chat-guid:";
/// Query prefix that selects a group by its exact member set (#3174).
const MEMBERS_PREFIX: &str = "members:";
const MEMBERS_SEPARATOR: &str = "; ";

/// Who a composed text goes to, once resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Recipient {
    /// The handle Messages addresses: E.164 phone or Apple-ID email, as the
    /// bundle spells it.
    pub handle: String,
    /// The person's page title, when they came from the wiki.
    pub name: Option<String>,
    pub slug: Option<String>,
    /// An exported group chat (#2321): `handle` is its chat identifier,
    /// `name` its title and `participants` its members' display names.
    pub group: bool,
    pub participants: Vec<String>,
}

impl Recipient {
    pub(crate) fn label(&self) -> String {
        if self.group {
            let title = self.name.clone().unwrap_or_else(|| self.handle.clone());
            return if self.participants.is_empty() {
                title
            } else {
                format!("{title} ({})", self.participants.join(", "))
            };
        }
        match &self.name {
            Some(n) => format!("{n} <{}>", self.handle),
            None => self.handle.clone(),
        }
    }
}

/// How a group compose names its chat.
enum GroupQuery<'a> {
    Title(&'a str),
    Guid(&'a str),
    Members(Vec<&'a str>),
}

fn group_query(q: &str) -> Option<GroupQuery<'_>> {
    if let Some(guid) = q.strip_prefix(CHAT_GUID_PREFIX) {
        return Some(GroupQuery::Guid(guid.trim()));
    }
    if let Some(members) = q.strip_prefix(MEMBERS_PREFIX) {
        return Some(GroupQuery::Members(
            members.split(';').map(str::trim).filter(|m| !m.is_empty()).collect(),
        ));
    }
    q.strip_prefix('#').map(|t| GroupQuery::Title(t.trim()))
}

/// A group's thread id (`imessage:chat…`) or bare chat identifier. A
/// phone- or email-shaped identifier never qualifies: a 1:1-looking handle
/// must not quietly reach a group.
fn group_by_thread<'a>(conversations: &'a [Conversation], q: &str) -> Option<&'a Conversation> {
    let id = q.strip_prefix(augmentagent_channel_imessage::target::THREAD_PREFIX).unwrap_or(q).trim();
    if direct_handle(id).is_some() {
        return None;
    }
    conversations.iter().find(|c| c.is_group() && c.identifier == id)
}

/// A member's display name: the wiki person owning the handle, the export's
/// name for it, else the handle itself.
fn member_name(wiki: Option<&Path>, snap: Option<&people::PeopleSnapshot>, conv: &Conversation, handle: &str) -> String {
    if let (Some(wiki), Some(snap)) = (wiki, snap) {
        if let Some(slug) = snap.handles.get(&handles::canonical(handle)) {
            return display_name(wiki, slug);
        }
    }
    conv.participant_names
        .get(handle)
        .filter(|n| !n.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| handle.to_string())
}

/// Resolve an exported group by title (case-insensitive) or chat GUID. Exactly
/// one match or nothing; the service and GUID checks are `resolve_target`'s,
/// run by `compose` so the refusal words match Approve's.
fn resolve_group(
    wiki_root: Option<&Path>,
    conversations: &[Conversation],
    query: &str,
    selector: GroupQuery<'_>,
) -> Resolution {
    let matches: Vec<&Conversation> = match &selector {
        GroupQuery::Title(title) => {
            if title.is_empty() {
                return unknown(query, "no group title given after `#`");
            }
            conversations
                .iter()
                .filter(|c| c.is_group() && c.title.trim().eq_ignore_ascii_case(title))
                .collect()
        }
        GroupQuery::Guid(guid) => conversations
            .iter()
            .filter(|c| c.is_group() && c.chat_guid.as_deref().map(str::trim) == Some(*guid))
            .collect(),
        GroupQuery::Members(members) => {
            match groups_with_members(wiki_root, conversations, query, members) {
                Ok(m) => m,
                Err(refusal) => return refusal,
            }
        }
    };
    let none = match &selector {
        GroupQuery::Title(t) => format!("no exported iMessage group titled “{t}”"),
        GroupQuery::Guid(g) => format!("no exported iMessage group with chat GUID `{g}`"),
        GroupQuery::Members(_) => "no existing iMessage group has exactly these members; a new \
             group cannot be started from here, so create it in Messages on the Mac first, then re-run"
            .to_string(),
    };
    group_resolution(wiki_root, query, &matches, none)
}

/// The groups whose members are exactly `members` (people or handles, in any
/// order), or why the members cannot be resolved.
fn groups_with_members<'a>(
    wiki_root: Option<&Path>,
    conversations: &'a [Conversation],
    query: &str,
    members: &[&str],
) -> Result<Vec<&'a Conversation>, Resolution> {
    if members.len() < 2 {
        return Err(unknown(query, "name at least two members to address a group"));
    }
    let mut book: Option<People> = None;
    let mut wanted: Vec<Vec<String>> = Vec::new();
    for m in members {
        if group_query(m).is_some() || group_by_thread(conversations, m).is_some() {
            return Err(unknown(query, format!("“{m}” is a group; list people or handles as members")));
        }
        let handles = match direct_handle(m) {
            Some(h) => vec![h],
            None => {
                let Some(wiki) = wiki_root else {
                    return Err(unknown(query, "no wiki is configured, so people cannot be looked up; pass phone numbers or Apple-ID emails instead"));
                };
                if book.is_none() {
                    book = Some(People::load(wiki, query)?);
                }
                let p = book.as_ref().expect("loaded above");
                let slug = p.one(m)?;
                let hs = p.handles_of(&slug);
                if hs.is_empty() {
                    return Err(no_identity(query, wiki, &slug));
                }
                hs
            }
        };
        wanted.push(handles.iter().map(|h| handles::canonical(h)).collect());
    }
    // Exact membership: every participant is exactly one named member, and
    // every member is someone in the group.
    Ok(conversations
        .iter()
        .filter(|c| c.is_group() && c.participants.len() == wanted.len())
        .filter(|c| {
            let mut seen = vec![false; wanted.len()];
            c.participants.iter().all(|p| {
                let p = handles::canonical(p);
                let hits: Vec<usize> = (0..wanted.len()).filter(|i| wanted[*i].contains(&p)).collect();
                match hits.as_slice() {
                    [i] if !seen[*i] => {
                        seen[*i] = true;
                        true
                    }
                    _ => false,
                }
            }) && seen.iter().all(|s| *s)
        })
        .collect())
}

/// Exactly one group, or ask (naming GUIDs), or refuse with `none`.
fn group_resolution(wiki_root: Option<&Path>, query: &str, matches: &[&Conversation], none: String) -> Resolution {
    match matches {
        [] => unknown(query, none),
        [conv] => {
            let snap = wiki_root.and_then(|w| people::snapshot(w).ok());
            Resolution::One(Recipient {
                handle: conv.identifier.clone(),
                name: Some(conv.title.trim().to_string()).filter(|t| !t.is_empty()),
                slug: None,
                group: true,
                participants: conv
                    .participants
                    .iter()
                    .map(|h| member_name(wiki_root, snap.as_ref(), conv, h))
                    .collect(),
            })
        }
        many => Resolution::Ambiguous {
            query: query.to_string(),
            candidates: many
                .iter()
                .map(|c| match c.chat_guid.as_deref().filter(|g| !g.trim().is_empty()) {
                    Some(guid) => format!(
                        "{} ({} members, {}): use `--chat-guid {guid}`",
                        c.title, c.participants.len(), c.service
                    ),
                    None => format!(
                        "{} ({} members, {}): no exported chat GUID, cannot be addressed",
                        c.title, c.participants.len(), c.service
                    ),
                })
                .collect(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resolution {
    One(Recipient),
    /// More than one match: ask, never pick.
    Ambiguous {
        query: String,
        candidates: Vec<String>,
    },
    /// Nothing usable: fail closed.
    Unknown {
        query: String,
        reason: String,
    },
}

fn unknown(query: &str, reason: impl Into<String>) -> Resolution {
    Resolution::Unknown {
        query: query.to_string(),
        reason: reason.into(),
    }
}

/// `+15555550100`, `jane@icloud.example.com` → the handle; a name → None.
fn direct_handle(q: &str) -> Option<String> {
    let q = q.trim().strip_prefix("imessage:").unwrap_or(q.trim());
    if let Some(digits) = q.strip_prefix('+') {
        if (8..=15).contains(&digits.len())
            && !digits.starts_with('0')
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(q.to_string());
        }
    }
    let parts: Vec<_> = q.split('@').collect();
    if parts.len() == 2
        && !parts[0].is_empty()
        && parts[1].contains('.')
        && !parts[1].starts_with('.')
        && !parts[1].ends_with('.')
        && q.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._+-".contains(&b))
    {
        return Some(q.to_ascii_lowercase());
    }
    None
}

/// The 1:1 conversation whose identifier is `handle`, if any. Apple-ID
/// emails compare case-insensitively; phones are already E.164 on both sides.
fn one_to_one<'a>(conversations: &'a [Conversation], handle: &str) -> Option<&'a Conversation> {
    conversations
        .iter()
        .find(|c| !c.is_group() && c.identifier.eq_ignore_ascii_case(handle))
}

/// The first `# Title` of a person page, else the slug.
pub(crate) fn display_name(wiki_root: &Path, slug: &str) -> String {
    std::fs::read_to_string(wiki_root.join("people").join(format!("{slug}.md")))
        .ok()
        .and_then(|raw| {
            raw.lines()
                .find_map(|l| l.strip_prefix("# "))
                .map(|t| t.trim().to_string())
        })
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| slug.to_string())
}

/// Resolve `query` to one handle with a 1:1 iMessage conversation, or say
/// why not. Never stores anything.
pub(crate) fn resolve_recipient(
    wiki_root: Option<&Path>,
    conversations: &[Conversation],
    query: &str,
    phone_services: bool,
) -> Resolution {
    let q = query.trim();
    if q.is_empty() {
        return unknown(q, "no recipient given");
    }
    if let Some(selector) = group_query(q) {
        return resolve_group(wiki_root, conversations, q, selector);
    }
    if let Some(conv) = group_by_thread(conversations, q) {
        return group_resolution(wiki_root, q, &[conv], String::new());
    }
    if conversations
        .iter()
        .any(|c| c.identifier == q && c.is_group())
    {
        return unknown(q, GROUP_HINT);
    }
    if let Some(handle) = direct_handle(q) {
        // The bundle's spelling wins (case of an Apple-ID email), and the
        // wiki may know whose number this is.
        let handle = one_to_one(conversations, &handle)
            .map(|c| c.identifier.clone())
            .unwrap_or(handle);
        let (name, slug) = wiki_root
            .and_then(|wiki| {
                let snap = people::snapshot(wiki).ok()?;
                let key = handles::canonical(&handle);
                let slug = snap.handles.get(&key)?.clone();
                Some((Some(display_name(wiki, &slug)), Some(slug)))
            })
            .unwrap_or((None, None));
        return Resolution::One(Recipient { handle, name, slug, ..Default::default() });
    }
    let Some(wiki) = wiki_root else {
        return unknown(
            q,
            "no wiki is configured, so people cannot be looked up; pass a phone number or \
             Apple-ID email instead",
        );
    };
    let book = match People::load(wiki, q) {
        Ok(p) => p,
        Err(refusal) => return refusal,
    };
    if people::normalize_name(q).is_empty() {
        return unknown(q, "no recipient given");
    }
    let matches = book.matches(q);
    let handles_of = |slug: &str| book.handles_of(slug);
    match matches.len() {
        0 => unknown(q, format!("no one called “{q}” is in the wiki")),
        1 => {
            let slug = matches.into_iter().next().unwrap_or_default();
            let name = display_name(wiki, &slug);
            let all = handles_of(&slug);
            if all.is_empty() {
                return no_identity(q, wiki, &slug);
            }
            let available: Vec<_> = all
                .iter()
                .filter_map(|h| one_to_one(conversations, h))
                .collect();
            let mut usable: Vec<String> = available
                .iter()
                .filter(|c| {
                    c.service == "iMessage"
                        || (phone_services
                            && augmentagent_channel_imessage::PHONE_SERVICES
                                .contains(&c.service.as_str()))
                })
                .map(|c| c.identifier.clone())
                .collect();
            // Preserve the exact service refusal when the only exported chat is SMS/RCS.
            if usable.is_empty() && available.len() == 1 {
                usable.push(available[0].identifier.clone());
            }
            match usable.len() {
                0 => unknown(
                    q,
                    format!(
                        "no iMessage conversation with {name} yet ({}); text them once from \
                         the Mac, then re-run",
                        all.join(", ")
                    ),
                ),
                1 => Resolution::One(Recipient {
                    handle: usable.into_iter().next().unwrap_or_default(),
                    name: Some(name),
                    slug: Some(slug),
                    ..Default::default()
                }),
                _ => Resolution::Ambiguous {
                    query: q.to_string(),
                    candidates: usable
                        .into_iter()
                        .map(|h| format!("{name} via `{h}`"))
                        .collect(),
                },
            }
        }
        _ => book.ambiguous(q, &matches),
    }
}

/// The refusal for a group-shaped query that is not one.
const GROUP_HINT: &str = "that is a group chat; address it with `--to \"#<group title>\"`, \
     `--chat-guid <guid>`, or its members as repeated `--to`";

fn no_identity(q: &str, wiki: &Path, slug: &str) -> Resolution {
    let name = display_name(wiki, slug);
    unknown(
        q,
        format!(
            "{name} ({slug}) has no iMessage identity in the wiki; add \
             `imessage: <number or Apple ID>` under `identities:` on their page"
        ),
    )
}

/// The wiki's people pages, as compose reads them: names to match and each
/// person's explicit iMessage handles.
struct People {
    wiki: PathBuf,
    snap: people::PeopleSnapshot,
    index: augmentagent_wiki::IdentityIndex,
}

impl People {
    fn load(wiki: &Path, q: &str) -> Result<Self, Resolution> {
        // Only `handles` and `names` are read: the snapshot's `alias_names`
        // and `links` (#1539) widen message search, never a send recipient.
        let snap = people::snapshot(wiki)
            .map_err(|e| unknown(q, format!("could not read the wiki's people pages: {e}")))?;
        // Sending requires an explicit iMessage identity, not a generic phone,
        // email, search alias, or household link.
        let index = augmentagent_wiki::IdentityIndex::build(&augmentagent_wiki::WikiLayout::new(wiki))
            .map_err(|e| unknown(q, format!("could not read iMessage identities: {e}")))?;
        Ok(Self { wiki: wiki.to_path_buf(), snap, index })
    }

    /// Slugs whose name (full, first or last) or slug matches `q`.
    fn matches(&self, q: &str) -> std::collections::BTreeSet<String> {
        let n = people::normalize_name(q);
        if n.is_empty() {
            return Default::default();
        }
        let exact: std::collections::BTreeSet<String> = self
            .snap
            .names
            .iter()
            .filter(|(slug, name)| *name == n || slug == q)
            .map(|(slug, _)| slug.clone())
            .collect();
        if exact.is_empty() || (!n.contains(' ') && !q.contains('-')) {
            let needle = format!(" {n} ");
            self.snap
                .names
                .iter()
                .filter(|(_, name)| format!(" {name} ").contains(&needle))
                .map(|(slug, _)| slug.clone())
                .collect()
        } else {
            exact
        }
    }

    /// Exactly one person called `q`, or the refusal or question.
    fn one(&self, q: &str) -> Result<String, Resolution> {
        let matches = self.matches(q);
        match matches.len() {
            0 => Err(unknown(q, format!("no one called “{q}” is in the wiki"))),
            1 => Ok(matches.into_iter().next().unwrap_or_default()),
            _ => Err(self.ambiguous(q, &matches)),
        }
    }

    /// The person's explicit iMessage handles; conflicting ownership stays
    /// closed.
    fn handles_of(&self, slug: &str) -> Vec<String> {
        let mut result: Vec<_> = self
            .index
            .pages()
            .iter()
            .filter(|p| p.slug == slug)
            .flat_map(|p| &p.identities.imessage)
            .filter_map(|h| direct_handle(h))
            .filter(|h| {
                self.snap
                    .handles
                    .get(&handles::canonical(h))
                    .is_some_and(|owner| owner == slug)
            })
            .collect();
        result.sort();
        result.dedup();
        result
    }

    fn ambiguous(&self, q: &str, matches: &std::collections::BTreeSet<String>) -> Resolution {
        Resolution::Ambiguous {
            query: q.to_string(),
            candidates: matches
                .iter()
                .map(|slug| {
                    let hs = self.handles_of(slug);
                    let via = if hs.is_empty() {
                        "no phone".to_string()
                    } else {
                        hs.join(", ")
                    };
                    format!("{} (`{slug}`, {via})", display_name(&self.wiki, slug))
                })
                .collect(),
        }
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
        /// Earlier pending composes to the same person this one replaced.
        superseded: Vec<String>,
    },
    /// Dry run: what would be carded. Nothing stored, nothing sent.
    Preview {
        recipient: Recipient,
        target: ImessageTarget,
    },
    Ambiguous {
        query: String,
        candidates: Vec<String>,
    },
    /// Refused before anything was stored.
    Unknown { query: String, reason: String },
}

/// Where compose reads conversations from and whether sends are armed. The
/// daemon and CLI build it from the environment; tests set it directly.
#[derive(Debug, Clone, Default)]
pub(crate) struct ComposeConfig {
    pub bundle_dir: Option<PathBuf>,
    pub send_enabled: bool,
    pub wiki_root: Option<PathBuf>,
    /// #2283 — SMS/RCS threads may be composed to.
    pub phone_services: bool,
}

impl ComposeConfig {
    pub(crate) fn from_env(wiki_root: Option<PathBuf>) -> Self {
        let send = crate::imessage_send::ImessageSendConfig::from_env();
        Self {
            bundle_dir: send.bundle_dir,
            send_enabled: send.send_enabled,
            phone_services: send.phone_services,
            // In an ask session the sub-CLI runs with cwd = wiki root and
            // `WIKI_ROOT` set (#127); `--wiki-dir` wins when given.
            wiki_root: wiki_root.or_else(|| {
                std::env::var_os("WIKI_ROOT")
                    .map(PathBuf::from)
                    .filter(|p| p.is_dir())
            }),
        }
    }
}

/// Resolve and, unless `dry_run`, store a pending compose action for `body`
/// to `query`. Never sends. Every refusal happens before the store is
/// touched, so a refused compose leaves nothing behind.
pub(crate) fn compose(
    store: &Store,
    config: &ComposeConfig,
    query: &str,
    body: &str,
    dry_run: bool,
) -> ComposeOutcome {
    let refuse = |reason: String| ComposeOutcome::Unknown {
        query: query.to_string(),
        reason,
    };
    let body = body.trim();
    if body.is_empty() {
        return refuse("the message is empty".into());
    }
    if !config.send_enabled {
        return refuse(format!(
            "iMessage sending is off; set {}=1 on the agent to enable it",
            augmentagent_channel_imessage::ENV_SEND_ENABLED
        ));
    }
    let Some(bundle_dir) = config.bundle_dir.as_deref() else {
        return refuse("no iMessage bundle configured; set AUGMENTAGENT_IMESSAGE_REPO_DIR".into());
    };
    let conversations = match Bundle::open(bundle_dir).conversations() {
        Ok(c) => c,
        Err(e) => return refuse(format!("reading the iMessage bundle: {e:#}")),
    };
    let recipient = match resolve_recipient(config.wiki_root.as_deref(), &conversations, query, config.phone_services) {
        Resolution::One(r) => r,
        Resolution::Ambiguous { query, candidates } => {
            return ComposeOutcome::Ambiguous { query, candidates }
        }
        Resolution::Unknown { query, reason } => return ComposeOutcome::Unknown { query, reason },
    };
    let thread_id = format!(
        "{}{}",
        augmentagent_channel_imessage::target::THREAD_PREFIX,
        recipient.handle
    );
    // The same resolution Approve will run, so a compose that can never be
    // sent (SMS, RCS, a group, a handle not in the bundle) is refused now.
    let target = match resolve_target_for(&thread_id, &conversations, config.phone_services) {
        Ok(t) => t,
        // #2320 — a handle never texted from this Apple ID has no exported
        // conversation; Messages could create one but might fall back to SMS.
        Err(augmentagent_channel_imessage::TargetError::UnknownConversation) if !recipient.group => {
            return refuse(format!(
                "no iMessage conversation with {} yet; text them once from the Mac, then re-run",
                recipient.handle
            ))
        }
        Err(e) => return refuse(format!("cannot send: {e}")),
    };
    // A group is only ever reached through its title or GUID, never by a
    // 1:1-looking handle that turns out to be a group.
    let is_group_target = target.kind == augmentagent_store::ImessageTargetKind::ChatGuid;
    if is_group_target != recipient.group {
        return refuse(GROUP_HINT.into());
    }
    match store.is_imessage_outbound_allowed(&target.conversation) {
        Ok(true) => {}
        Ok(false) => {
            return refuse(format!(
                "this conversation is not allowed to receive sends; run \
                 `augmentagent imessage allow-outbound {}` to allow it",
                target.conversation
            ))
        }
        Err(e) => return refuse(format!("checking the outbound allowlist: {e}")),
    }
    if dry_run {
        return ComposeOutcome::Preview { recipient, target };
    }
    let message_id = format!("{COMPOSE_MESSAGE_PREFIX}{}", uuid::Uuid::new_v4());
    // #2283 — an SMS/RCS send names its service in the card's To field, and
    // the card title follows it, so the owner sees it before approving.
    let label = if target.service == "iMessage" {
        recipient.label()
    } else {
        format!(
            "{}{}{}",
            recipient.label(),
            COMPOSE_SERVICE_SEPARATOR,
            augmentagent_channel_imessage::service_label(&target.service)
        )
    };
    let email = Email {
        message_id: message_id.clone(),
        thread_id: Some(thread_id.clone()),
        from: label.clone(),
        to: if recipient.group {
            recipient.participants.join(", ")
        } else {
            recipient.handle.clone()
        },
        cc: String::new(),
        attachments: Vec::new(),
        subject: body
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect(),
        // No inbound: the card shows the draft alone and Revise redrafts
        // against the owner's text.
        body: body.to_string(),
        date: chrono::Utc::now().to_rfc3339(),
        account_entity_id: Some(crate::imessage_send::PLATFORM.into()),
        platform: crate::imessage_send::PLATFORM.into(),
        kind: COMPOSE_KIND.into(),
    };
    // One live compose per person: a follow-up ("actually say …") replaces
    // the earlier card rather than leaving two Approve buttons.
    let (action_id, superseded) = match store.create_imessage_compose(&email, body) {
        Ok(result) => result,
        Err(e) => return refuse(format!("could not store the message: {e}")),
    };
    ComposeOutcome::Card {
        action_id,
        email: Box::new(email),
        recipient,
        superseded,
    }
}

/// `augmentagent imessage compose`. With `--post` and the Discord token in
/// the environment the card is posted right away (the way `gmail compose
/// --post` does, so an ask session's "text Jane …" shows a card within the
/// turn); without the token the pending row waits for the daemon's approval
/// queue, which posts it on its next idle tick.
pub(crate) async fn run(
    store: &Store,
    wiki_root: Option<PathBuf>,
    args: &ComposeArgs,
) -> anyhow::Result<()> {
    let body = crate::read_body(args.body.clone(), args.body_file.clone())?;
    let config = ComposeConfig::from_env(wiki_root);
    let dry_run = args.dry_run || !args.post;
    let send_at_ms = parse_send_at(args.send_at.as_deref(), args.post)?;
    match compose(store, &config, &args.query(), &body, dry_run) {
        ComposeOutcome::Preview { recipient, target } => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "dry_run": true,
                        "to": recipient.label(),
                        "handle": recipient.handle,
                        "person": recipient.slug,
                        "service": target.service,
                        "stored": false,
                    })
                );
            } else {
                println!(
                    "dry run: would card a new iMessage to {} ({}); nothing stored or sent. \
                     Add --post to raise the card.",
                    recipient.label(),
                    target.service
                );
            }
            Ok(())
        }
        ComposeOutcome::Card {
            action_id,
            recipient,
            superseded,
            ..
        } => {
            // #1640 — the proposal rides on the still-pending row, before the
            // card is drawn, so the card shows it and Approve arms it.
            if let Some(at_ms) = send_at_ms {
                store.set_action_scheduled_at(&action_id, Some(at_ms))?;
            }
            let posted = post_card_now(store, &action_id).await;
            if posted.is_err() {
                // Release the initial posting reservation to the ordinary queue.
                store.with_conn(|c| {
                    c.execute(
                        "UPDATE actions SET nudgeCount=0 WHERE id=?1 AND status='pending'",
                        [&action_id],
                    )
                })?;
            }
            if let Err(e) = &posted {
                tracing::info!(action_id, "compose card left for the approval queue: {e}");
            }
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "action_id": action_id,
                        "to": recipient.label(),
                        "handle": recipient.handle,
                        "person": recipient.slug,
                        "superseded": superseded,
                        "approval_card_posted": posted.is_ok(),
                    })
                );
            } else {
                let short = &action_id[..8.min(action_id.len())];
                match posted {
                    Ok(()) => println!(
                        "approval card posted to Discord: new iMessage to {} (ref {short}). \
                         Nothing is sent until you approve it.",
                        recipient.label()
                    ),
                    Err(_) => println!(
                        "pending approval: new iMessage to {} (ref {short}). The card is queued \
                         for approval; nothing is sent until you approve it.",
                        recipient.label()
                    ),
                }
                if !superseded.is_empty() {
                    println!(
                        "replaced {} earlier pending compose(s) to the same person",
                        superseded.len()
                    );
                }
            }
            Ok(())
        }
        ComposeOutcome::Ambiguous { query, candidates } => anyhow::bail!(
            "“{query}” matches more than one person; nothing stored. Use one of: {}",
            candidates.join("; ")
        ),
        ComposeOutcome::Unknown { reason, .. } => {
            anyhow::bail!("not composed: {reason}; nothing stored")
        }
    }
}

/// Post the card from this process, as `gmail compose --post` does (#352),
/// and mark it the active nudge so the daemon's serial queue does not post a
/// duplicate. Needs `DISCORD_BOT_TOKEN` and `DISCORD_CHANNEL_ID`.
/// #1640 — `--send-at`, parsed and checked up front: it needs `--post`
/// (nothing is stored without it) and must clear the minimum lead.
fn parse_send_at(raw: Option<&str>, post: bool) -> anyhow::Result<Option<i64>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    anyhow::ensure!(post, "--send-at needs --post: nothing is stored without it");
    let now = chrono::Local::now();
    let at_ms = augmentagent_channel_core::timeparse::parse_send_at(raw, now)
        .map_err(|e| anyhow::anyhow!("--send-at: {e}"))?;
    augmentagent_channel_core::timeparse::validate_send_at(at_ms, now.timestamp_millis())
        .map_err(|e| anyhow::anyhow!("--send-at: {e}"))?;
    Ok(Some(at_ms))
}

#[cfg(test)]
mod send_at_tests {
    use super::parse_send_at;

    /// #1640 — `--send-at` needs `--post`, parses natural times, and is
    /// held to the minimum lead; omitted means send on Approve.
    #[test]
    fn send_at_is_checked_before_anything_is_stored() {
        assert_eq!(parse_send_at(None, true).unwrap(), None);
        assert_eq!(parse_send_at(Some("  "), false).unwrap(), None);
        let msg = parse_send_at(Some("in 2h"), false).unwrap_err().to_string();
        assert!(msg.contains("--post"), "{msg}");
        let at = parse_send_at(Some("in 2h"), true).unwrap().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        assert!((at - now - 7_200_000).abs() < 120_000, "{at} vs {now}");
        assert!(parse_send_at(Some("yesterday"), true).is_err(), "past times refused");
        assert!(parse_send_at(Some("not a time"), true).is_err());
    }
}

fn pending_compose_card(
    store: &Store,
    action_id: &str,
) -> anyhow::Result<serenity::all::CreateMessage> {
    use anyhow::Context as _;
    let row = store
        .get_action_with_email(action_id)?
        .context("compose action disappeared")?;
    anyhow::ensure!(
        row.action.status == "pending",
        "compose was already replaced or resolved"
    );
    let draft = row
        .action
        .draft_body
        .as_deref()
        .context("compose draft missing")?;
    // #1640 — Approve on this card arms a schedule: the shared renderer
    // shows the proposal, as on every later redraw of the card.
    let shown = augmentagent_approval_discord::append_envelope_markers(
        draft.to_string(),
        Some(store),
        action_id,
        &row.email.from,
        None,
    );
    Ok(augmentagent_approval_discord::approval_message(
        action_id, &row.email, &shown, 0,
    ))
}

pub(crate) async fn post_card_now(store: &Store, action_id: &str) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let token = std::env::var("DISCORD_BOT_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
        .context("DISCORD_BOT_TOKEN not set")?;
    let cid: u64 = std::env::var("DISCORD_CHANNEL_ID")
        .ok()
        .filter(|c| !c.trim().is_empty())
        .context("DISCORD_CHANNEL_ID not set")?
        .parse()
        .context("DISCORD_CHANNEL_ID must be numeric")?;
    let http = serenity::http::Http::new(&token);
    let channel = serenity::all::ChannelId::new(cid);
    let card = pending_compose_card(store, action_id)?
        .nonce(serenity::all::Nonce::String(format!(
            "imsg-{}",
            &action_id.replace('-', "")[..20]
        )))
        .enforce_nonce(true);
    tokio::time::timeout(
        std::time::Duration::from_secs(45),
        channel.send_message(&http, card),
    )
    .await
    .context("timed out posting approval card to Discord")?
    .context("send approval card to Discord")?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Err(e) = store.record_nudge(action_id, now_ms + augmentagent_store::NUDGE_INTERVAL_MS) {
        tracing::warn!(action_id, "record_nudge after compose card failed: {e}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_approval_discord::ApprovalActionOutcome;
    use augmentagent_store::{ImessageOutboxStatus, ImessageTargetKind};
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn immediate_card_uses_the_persisted_masked_draft_and_rejects_replaced_actions() {
        let f = fixture();
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let body = "Authorization: Bearer sk-fake-1234567890abcdef"; // pii-ok: synthetic redaction fixture
        let ComposeOutcome::Card { action_id, .. } =
            compose(&f.store, &f.config, PHONE, body, false)
        else {
            panic!("expected compose");
        };
        let row = f.store.get_action_with_email(&action_id).unwrap().unwrap();
        let card =
            serde_json::to_value(pending_compose_card(&f.store, &action_id).unwrap()).unwrap();
        assert_eq!(
            card["embeds"][0]["description"].as_str(),
            row.action.draft_body.as_deref()
        );
        assert!(!card.to_string().contains("sk-fake-1234567890abcdef")); // pii-ok: synthetic redaction fixture
        assert!(card.to_string().contains("[REDACTED]"));
        compose(&f.store, &f.config, PHONE, "replacement", false);
        assert!(pending_compose_card(&f.store, &action_id).is_err());
    }

    const PHONE: &str = "+15555550100"; // pii-ok synthetic
    const PHONE2: &str = "+15555550101"; // pii-ok synthetic
    const SMS_PHONE: &str = "+15555550111"; // pii-ok synthetic
    const MAIL: &str = "jane@icloud.example.com";
    const GROUP_MEMBER: &str = "+15555550133"; // pii-ok synthetic

    struct Fixture {
        store: Arc<Store>,
        config: ComposeConfig,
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
        let bundle = dir.path().join("bundle");
        std::fs::create_dir_all(bundle.join("conversations")).unwrap();
        let index = serde_json::json!({
            PHONE: {"identifier": PHONE, "dir": "a", "title": "Jane",
                    "participants": [PHONE], "service": "iMessage"},
            PHONE2: {"identifier": PHONE2, "dir": "a2", "title": "Jane work",
                    "participants": [PHONE2], "service": "iMessage"},
            SMS_PHONE: {"identifier": SMS_PHONE, "dir": "b", "title": "Sam",
                        "participants": [SMS_PHONE], "service": "SMS"},
            "Jane@iCloud.example.com": {"identifier": "Jane@iCloud.example.com", "dir": "m",
                        "title": "Jane (mail)", "participants": ["Jane@iCloud.example.com"],
                        "service": "iMessage"},
            "chat901": {"identifier": "chat901", "dir": "d", "title": "Trip",
                        "participants": [PHONE, SMS_PHONE], "service": "iMessage",
                        "chat_guid": "any;+;chat901"},
            "chat777": {"identifier": "chat777", "dir": "g1", "title": "Trip planning",
                        "participants": [PHONE, PHONE2, GROUP_MEMBER], "service": "iMessage",
                        "participant_names": {GROUP_MEMBER: "Ana"},
                        "chat_guid": "any;+;chat777"},
            "chat778": {"identifier": "chat778", "dir": "g2", "title": "Book club",
                        "participants": [PHONE, PHONE2], "service": "iMessage",
                        "chat_guid": "any;+;chat778"},
            "chat779": {"identifier": "chat779", "dir": "g3", "title": "Book club",
                        "participants": [PHONE, GROUP_MEMBER], "service": "iMessage",
                        "chat_guid": "any;+;chat779"},
            "chat780": {"identifier": "chat780", "dir": "g4", "title": "No guid group",
                        "participants": [PHONE, PHONE2], "service": "iMessage"},
            "chat781": {"identifier": "chat781", "dir": "g5", "title": "Soccer SMS",
                        "participants": [PHONE, SMS_PHONE], "service": "SMS",
                        "chat_guid": "SMS;+;chat781"},
        });
        std::fs::write(
            bundle.join("conversations/index.json"),
            serde_json::to_string(&index).unwrap(),
        )
        .unwrap();
        let wiki = dir.path().join("wiki");
        write_person(
            &wiki,
            "jane-doe",
            "Jane Doe",
            &format!("identities:\n  imessage: [\"{PHONE}\"]\n"),
        );
        write_person(
            &wiki,
            "sam-lee",
            "Sam Lee",
            &format!("identities:\n  imessage: [\"{SMS_PHONE}\"]\n"),
        );
        write_person(
            &wiki,
            "no-phone",
            "No Phone",
            "identities:\n  email: [\"np@example.com\"]\n",
        );
        write_person(
            &wiki,
            "pat-new",
            "Pat New",
            "identities:\n  imessage: [\"+15555550199\"]\n",
        );
        let store = Arc::new(Store::open(&dir.path().join("data.db")).unwrap());
        Fixture {
            store,
            config: ComposeConfig {
                bundle_dir: Some(bundle),
                send_enabled: true,
                wiki_root: Some(wiki),
                phone_services: false,
            },
            _dir: dir,
        }
    }

    fn reason(o: ComposeOutcome) -> String {
        match o {
            ComposeOutcome::Unknown { reason, .. } => reason,
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    fn pending_count(store: &Store) -> usize {
        store.pending_actions().unwrap().len()
    }

    #[test]
    fn direct_handle_composes_a_pending_card_with_the_reply_shape() {
        let f = fixture();
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let out = compose(&f.store, &f.config, PHONE, "on my way", false);
        let ComposeOutcome::Card {
            action_id,
            email,
            recipient,
            superseded,
        } = out
        else {
            panic!("expected Card, got {out:?}");
        };
        assert!(superseded.is_empty());
        assert_eq!(recipient.handle, PHONE);
        assert_eq!(recipient.slug.as_deref(), Some("jane-doe"));
        assert_eq!(email.platform, "imessage");
        assert_eq!(email.kind, COMPOSE_KIND);
        assert!(email.message_id.starts_with(COMPOSE_MESSAGE_PREFIX));
        assert_eq!(
            email.thread_id.as_deref(),
            Some(&*format!("imessage:{PHONE}"))
        );
        assert_eq!(email.from, format!("Jane Doe <{PHONE}>"));
        assert_eq!(email.body, "on my way");
        assert_eq!(email.subject, "on my way");
        let a = f.store.get_action_with_email(&action_id).unwrap().unwrap();
        assert_eq!(a.action.status, "pending");
        assert_eq!(a.action.draft_body.as_deref(), Some("on my way"));
        assert_eq!(a.email.kind, COMPOSE_KIND);
    }

    #[test]
    fn compose_creates_card_for_formerly_sms_thread_now_imessage() {
        // #2283: the exporter now refreshes `service` from the thread's latest
        // message, so a thread that started as SMS reads "iMessage" here.
        const FORMER_SMS: &str = "+15555550142"; // pii-ok synthetic
        let f = fixture();
        let path = f
            .config
            .bundle_dir
            .as_ref()
            .unwrap()
            .join("conversations/index.json");
        let mut index: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        index[FORMER_SMS] = serde_json::json!({
            "identifier": FORMER_SMS, "dir": "f", "title": "Former SMS",
            "participants": [FORMER_SMS], "service": "iMessage",
            "chat_guid": format!("any;-;{FORMER_SMS}"),
        });
        std::fs::write(&path, serde_json::to_string(&index).unwrap()).unwrap();
        f.store.allow_imessage_outbound(FORMER_SMS).unwrap();
        let out = compose(&f.store, &f.config, FORMER_SMS, "see you soon", false);
        let ComposeOutcome::Card { recipient, .. } = out else {
            panic!("expected Card, got {out:?}");
        };
        assert_eq!(recipient.handle, FORMER_SMS);
        assert_eq!(pending_count(&f.store), 1);
    }

    #[test]
    fn a_name_resolves_through_the_wiki_imessage_identity() {
        let f = fixture();
        f.store.allow_imessage_outbound(PHONE).unwrap();
        for q in ["Jane", "jane doe", "jane-doe", "Doe"] {
            let out = compose(&f.store, &f.config, q, "hi", true);
            let ComposeOutcome::Preview { recipient, target } = out else {
                panic!("{q}: expected Preview, got {out:?}");
            };
            assert_eq!(recipient.handle, PHONE, "{q}");
            assert_eq!(recipient.name.as_deref(), Some("Jane Doe"));
            assert_eq!(target.target, PHONE);
            assert_eq!(target.kind, ImessageTargetKind::Handle);
        }
        assert_eq!(pending_count(&f.store), 0, "preview stores nothing");
    }

    #[test]
    fn apple_id_handle_uses_the_bundles_spelling() {
        let f = fixture();
        f.store
            .allow_imessage_outbound("Jane@iCloud.example.com")
            .unwrap();
        let out = compose(&f.store, &f.config, MAIL, "hi", true);
        let ComposeOutcome::Preview { recipient, .. } = out else {
            panic!("expected Preview, got {out:?}");
        };
        assert_eq!(recipient.handle, "Jane@iCloud.example.com");
    }

    #[test]
    fn ambiguous_people_ask_and_store_nothing() {
        let f = fixture();
        write_person(
            f.config.wiki_root.as_ref().unwrap(),
            "jane-roe",
            "Jane Roe",
            &format!("identities:\n  imessage: [\"{PHONE2}\"]\n"),
        );
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let out = compose(&f.store, &f.config, "Jane", "hi", false);
        let ComposeOutcome::Ambiguous { candidates, .. } = out else {
            panic!("expected Ambiguous, got {out:?}");
        };
        assert_eq!(candidates.len(), 2, "{candidates:?}");
        assert!(candidates.iter().any(|c| c.contains("jane-doe")));
        assert!(candidates.iter().any(|c| c.contains("jane-roe")));
        assert_eq!(pending_count(&f.store), 0);
    }

    #[test]
    fn a_person_with_two_usable_numbers_asks_which() {
        let f = fixture();
        write_person(
            f.config.wiki_root.as_ref().unwrap(),
            "jane-doe",
            "Jane Doe",
            &format!("identities:\n  imessage: [\"{PHONE}\", \"{PHONE2}\"]\n"),
        );
        let out = compose(&f.store, &f.config, "Jane", "hi", false);
        let ComposeOutcome::Ambiguous { candidates, .. } = out else {
            panic!("expected Ambiguous, got {out:?}");
        };
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().all(|c| c.contains("Jane Doe via")));
        assert_eq!(pending_count(&f.store), 0);
    }

    #[test]
    fn every_refusal_names_its_fix_and_stores_nothing() {
        let f = fixture();
        // Unknown person.
        let r = reason(compose(&f.store, &f.config, "Nobody Here", "hi", false));
        assert!(r.contains("no one called"), "{r}");
        // Person without a phone/iMessage identity.
        let r = reason(compose(&f.store, &f.config, "No Phone", "hi", false));
        assert!(r.contains("no iMessage identity"), "{r}");
        // Person whose number has no conversation yet.
        let r = reason(compose(&f.store, &f.config, "Pat New", "hi", false));
        assert!(
            r.contains("no iMessage conversation with Pat New yet"),
            "{r}"
        );
        assert!(r.contains("text them once from the Mac") && r.contains("re-run"), "{r}");
        // Handle not in the bundle (#2320): Mac-first guidance.
        let r = reason(compose(&f.store, &f.config, "+15555550177", "hi", false));
        assert!(r.contains("no iMessage conversation with +15555550177 yet"), "{r}");
        assert!(r.contains("text them once from the Mac") && r.contains("re-run"), "{r}");
        // SMS conversation.
        f.store.allow_imessage_outbound(SMS_PHONE).unwrap();
        let r = reason(compose(&f.store, &f.config, "Sam Lee", "hi", false));
        assert!(r.contains("SMS conversations are not supported"), "{r}");
        // Group by thread id (#3174): resolves, but needs its own allowlist entry.
        let r = reason(compose(&f.store, &f.config, "chat901", "hi", false));
        assert!(r.contains("allow-outbound chat901"), "{r}");
        // Not on the outbound allowlist.
        let r = reason(compose(&f.store, &f.config, PHONE, "hi", false));
        assert!(r.contains(&format!("allow-outbound {PHONE}")), "{r}");
        // Empty body.
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let r = reason(compose(&f.store, &f.config, PHONE, "   ", false));
        assert!(r.contains("empty"), "{r}");
        // Kill-switch off.
        let off = ComposeConfig {
            send_enabled: false,
            ..f.config.clone()
        };
        let r = reason(compose(&f.store, &off, PHONE, "hi", false));
        assert!(r.contains("AUGMENTAGENT_IMESSAGE_SEND_ENABLED"), "{r}");
        // No bundle.
        let none = ComposeConfig {
            bundle_dir: None,
            ..f.config.clone()
        };
        let r = reason(compose(&f.store, &none, PHONE, "hi", false));
        assert!(r.contains("AUGMENTAGENT_IMESSAGE_REPO_DIR"), "{r}");
        assert_eq!(pending_count(&f.store), 0);
        assert_eq!(f.store.list_imessage_outbox(10).unwrap().len(), 0);
    }

    #[test]
    fn a_follow_up_compose_replaces_the_earlier_pending_card() {
        let f = fixture();
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let ComposeOutcome::Card {
            action_id: first, ..
        } = compose(&f.store, &f.config, "Jane", "first try", false)
        else {
            panic!()
        };
        let ComposeOutcome::Card {
            action_id: second,
            superseded,
            ..
        } = compose(&f.store, &f.config, PHONE, "actually this", false)
        else {
            panic!()
        };
        assert_eq!(superseded, vec![first.clone()]);
        let old = f.store.get_action_with_email(&first).unwrap().unwrap();
        assert_eq!(old.action.status, "superseded");
        let new = f.store.get_action_with_email(&second).unwrap().unwrap();
        assert_eq!(new.action.status, "pending");
    }

    #[tokio::test]
    async fn approve_on_a_compose_queues_the_outbox_row_and_denial_after_compose_refuses() {
        let f = fixture();
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let ComposeOutcome::Card { action_id, .. } = compose(
            &f.store,
            &f.config,
            "Jane",
            "see you at 8\n\n<!--aa:assumes\ndinner is on\n-->",
            false,
        ) else {
            panic!()
        };
        let mut approver = crate::test_support::approver_with_store(Arc::clone(&f.store));
        approver.imessage = crate::imessage_send::ImessageSendConfig {
            bundle_dir: f.config.bundle_dir.clone(),
            send_enabled: true,
            ..Default::default()
        };
        // Denied between compose and Approve: refused, card stays pending.
        f.store.deny_imessage_outbound(PHONE).unwrap();
        let out = approver.run_approve(&action_id).await;
        let ApprovalActionOutcome::Failed { message } = out else {
            panic!("expected Failed, got {out:?}");
        };
        assert!(message.contains("allow-outbound"), "{message}");
        assert_eq!(f.store.list_imessage_outbox(10).unwrap().len(), 0);
        // Allowed again: one outbox row with the composed text, markers stripped.
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let out = approver.run_approve(&action_id).await;
        assert!(matches!(out, ApprovalActionOutcome::Approved), "{out:?}");
        let rows = f.store.list_imessage_outbox(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, ImessageOutboxStatus::Queued);
        assert_eq!(rows[0].target, PHONE);
        assert_eq!(rows[0].target_kind, ImessageTargetKind::Handle);
        assert_eq!(rows[0].body, "see you at 8");
    }

    /// #2283 — with SMS/RCS enabled, an SMS thread composes a card that names
    /// the service, and Approve queues exactly one outbox row carrying "SMS"
    /// for the sender. Approve still refuses while the setting is off.
    #[tokio::test]
    async fn sms_compose_names_the_service_and_approve_queues_an_sms_row() {
        let f = fixture();
        f.store.allow_imessage_outbound(SMS_PHONE).unwrap();
        let on = ComposeConfig { phone_services: true, ..f.config.clone() };
        let ComposeOutcome::Card { action_id, email, .. } =
            compose(&f.store, &on, "Sam Lee", "on my way", false)
        else {
            panic!("expected Card")
        };
        assert_eq!(email.from, format!("Sam Lee <{SMS_PHONE}> · via SMS (Android)"));
        assert_eq!(pending_count(&f.store), 1);
        let mut approver = crate::test_support::approver_with_store(Arc::clone(&f.store));
        approver.imessage = crate::imessage_send::ImessageSendConfig {
            bundle_dir: f.config.bundle_dir.clone(),
            send_enabled: true,
            phone_services: false,
        };
        let out = approver.run_approve(&action_id).await;
        let ApprovalActionOutcome::Failed { message } = out else {
            panic!("expected Failed, got {out:?}");
        };
        assert!(message.contains("SMS conversations are not supported"), "{message}");
        assert!(message.contains("AUGMENTAGENT_IMESSAGE_SMS_ENABLED"), "{message}");
        assert!(f.store.list_imessage_outbox(10).unwrap().is_empty());
        approver.imessage.phone_services = true;
        let out = approver.run_approve(&action_id).await;
        assert!(matches!(out, ApprovalActionOutcome::Approved), "{out:?}");
        // At most once: a second Approve queues nothing more.
        let _ = approver.run_approve(&action_id).await;
        let rows = f.store.list_imessage_outbox(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target, SMS_PHONE);
        assert_eq!(rows[0].target_kind, ImessageTargetKind::Handle);
        assert_eq!(rows[0].service, "SMS");
        assert_eq!(rows[0].body, "on my way");
    }

    #[test]
    fn sms_compose_is_refused_with_the_fix_while_phone_services_are_off() {
        let f = fixture();
        f.store.allow_imessage_outbound(SMS_PHONE).unwrap();
        let r = reason(compose(&f.store, &f.config, SMS_PHONE, "hi", false));
        assert!(r.contains("SMS conversations are not supported"), "{r}");
        assert!(r.contains("Text Message Forwarding"), "{r}");
        assert_eq!(pending_count(&f.store), 0);
    }

    #[tokio::test]
    async fn skip_on_a_compose_rejects_it() {
        let f = fixture();
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let ComposeOutcome::Card { action_id, .. } =
            compose(&f.store, &f.config, "Jane", "never mind", false)
        else {
            panic!()
        };
        let mut approver = crate::test_support::approver_with_store(Arc::clone(&f.store));
        approver.imessage = crate::imessage_send::ImessageSendConfig {
            bundle_dir: f.config.bundle_dir.clone(),
            send_enabled: true,
            ..Default::default()
        };
        let out = approver.run_skip(&action_id).await;
        assert!(matches!(out, ApprovalActionOutcome::Skipped), "{out:?}");
        let a = f.store.get_action_with_email(&action_id).unwrap().unwrap();
        assert_eq!(a.action.status, "rejected");
    }
    #[test]
    fn imessage_compose_requires_an_explicit_imessage_identity_for_names() {
        let f = fixture();
        write_person(
            f.config.wiki_root.as_ref().unwrap(),
            "jane-doe",
            "Jane Doe",
            &format!("identities:\n  phone: [\"{PHONE}\"]\n"),
        );
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let r = reason(compose(&f.store, &f.config, "Jane", "hi", false));
        assert!(r.contains("no iMessage identity"), "{r}");
        assert_eq!(pending_count(&f.store), 0);
    }

    #[test]
    fn imessage_compose_bare_first_name_does_not_hide_other_matching_people() {
        let f = fixture();
        write_person(
            f.config.wiki_root.as_ref().unwrap(),
            "jane",
            "Jane",
            &format!("identities:\n  imessage: [\"{PHONE2}\"]\n"),
        );
        assert!(matches!(
            compose(&f.store, &f.config, "Jane", "hi", false),
            ComposeOutcome::Ambiguous { .. }
        ));
        assert_eq!(pending_count(&f.store), 0);
    }

    #[test]
    fn imessage_compose_rejects_group_even_when_identifier_looks_like_a_handle() {
        let f = fixture();
        let path = f
            .config
            .bundle_dir
            .as_ref()
            .unwrap()
            .join("conversations/index.json");
        let mut index: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        index[PHONE]["participants"] = serde_json::json!([PHONE, PHONE2]);
        index[PHONE]["chat_guid"] = serde_json::json!("any;+;synthetic-group");
        std::fs::write(path, serde_json::to_vec(&index).unwrap()).unwrap();
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let r = reason(compose(&f.store, &f.config, PHONE, "hi", false));
        assert!(r.contains("group"), "{r}");
        assert_eq!(pending_count(&f.store), 0);
    }

    // #2321 — owner-initiated compose into an exported iMessage group.

    #[tokio::test]
    async fn a_group_by_title_cards_its_members_and_approve_queues_its_chat_guid() {
        let f = fixture();
        f.store.allow_imessage_outbound("chat777").unwrap();
        let out = compose(&f.store, &f.config, "#Trip planning", "running 10 min late", false);
        let ComposeOutcome::Card { action_id, email, recipient, .. } = out else {
            panic!("expected Card, got {out:?}");
        };
        assert!(recipient.group);
        assert_eq!(recipient.handle, "chat777");
        assert_eq!(email.thread_id.as_deref(), Some("imessage:chat777"));
        // Names from the wiki, then the export, then the bare handle.
        assert_eq!(email.to, format!("Jane Doe, {PHONE2}, Ana"));
        assert_eq!(email.from, format!("Trip planning (Jane Doe, {PHONE2}, Ana)"));
        let mut approver = crate::test_support::approver_with_store(Arc::clone(&f.store));
        approver.imessage = crate::imessage_send::ImessageSendConfig {
            bundle_dir: f.config.bundle_dir.clone(),
            send_enabled: true,
            ..Default::default()
        };
        let out = approver.run_approve(&action_id).await;
        assert!(matches!(out, ApprovalActionOutcome::Approved), "{out:?}");
        let rows = f.store.list_imessage_outbox(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target, "any;+;chat777");
        assert_eq!(rows[0].target_kind, ImessageTargetKind::ChatGuid);
        assert_eq!(rows[0].body, "running 10 min late");
    }

    #[test]
    fn a_group_by_chat_guid_resolves_and_titles_match_case_insensitively() {
        let f = fixture();
        f.store.allow_imessage_outbound("chat777").unwrap();
        for q in ["chat-guid:any;+;chat777", "#trip PLANNING", "# Trip planning "] {
            let out = compose(&f.store, &f.config, q, "hi", true);
            let ComposeOutcome::Preview { recipient, target } = out else {
                panic!("{q}: expected Preview, got {out:?}");
            };
            assert_eq!(recipient.handle, "chat777", "{q}");
            assert_eq!(target.kind, ImessageTargetKind::ChatGuid, "{q}");
            assert_eq!(target.target, "any;+;chat777", "{q}");
        }
        assert_eq!(pending_count(&f.store), 0);
    }

    #[test]
    fn group_refusals_store_nothing() {
        let f = fixture();
        for id in ["chat778", "chat779", "chat780", "chat781"] {
            f.store.allow_imessage_outbound(id).unwrap();
        }
        // Two groups share the title: ask, never pick; the answer names GUIDs.
        let out = compose(&f.store, &f.config, "#Book club", "hi", false);
        let ComposeOutcome::Ambiguous { candidates, .. } = out else {
            panic!("expected Ambiguous, got {out:?}");
        };
        assert_eq!(candidates.len(), 2, "{candidates:?}");
        assert!(candidates.iter().all(|c| c.contains("--chat-guid")), "{candidates:?}");
        // No exported GUID: the existing GroupUnsupported words.
        let r = reason(compose(&f.store, &f.config, "#No guid group", "hi", false));
        assert!(r.contains("group chat has no exported chat guid"), "{r}");
        // SMS group: only iMessage can be sent.
        let r = reason(compose(&f.store, &f.config, "#Soccer SMS", "hi", false));
        assert!(r.contains("SMS conversations are not supported"), "{r}");
        // Unknown title and GUID.
        let r = reason(compose(&f.store, &f.config, "#Nope", "hi", false));
        assert!(r.contains("no exported iMessage group titled"), "{r}");
        let r = reason(compose(&f.store, &f.config, "chat-guid:any;+;nope", "hi", false));
        assert!(r.contains("no exported iMessage group with chat GUID"), "{r}");
        // Not on the outbound allowlist: keyed on the chat identifier.
        let r = reason(compose(&f.store, &f.config, "#Trip planning", "hi", false));
        assert!(r.contains("allow-outbound chat777"), "{r}");
        assert_eq!(pending_count(&f.store), 0);
        assert_eq!(f.store.list_imessage_outbox(10).unwrap().len(), 0);
    }

    // #3174 — a group by its members (repeated `--to`) or its thread id.

    #[tokio::test]
    async fn a_group_by_its_members_cards_and_approve_queues_its_chat_guid() {
        let f = fixture();
        f.store.allow_imessage_outbound("chat779").unwrap();
        let q = format!("members:Jane Doe; {GROUP_MEMBER}");
        let out = compose(&f.store, &f.config, &q, "meet you both at noon", false);
        let ComposeOutcome::Card { action_id, email, recipient, .. } = out else {
            panic!("expected Card, got {out:?}");
        };
        assert!(recipient.group);
        assert_eq!(recipient.handle, "chat779");
        assert_eq!(email.thread_id.as_deref(), Some("imessage:chat779"));
        assert_eq!(email.to, format!("Jane Doe, {GROUP_MEMBER}"));
        let mut approver = crate::test_support::approver_with_store(Arc::clone(&f.store));
        approver.imessage = crate::imessage_send::ImessageSendConfig {
            bundle_dir: f.config.bundle_dir.clone(),
            send_enabled: true,
            ..Default::default()
        };
        let out = approver.run_approve(&action_id).await;
        assert!(matches!(out, ApprovalActionOutcome::Approved), "{out:?}");
        let rows = f.store.list_imessage_outbox(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target, "any;+;chat779");
        assert_eq!(rows[0].target_kind, ImessageTargetKind::ChatGuid);
        assert_eq!(rows[0].body, "meet you both at noon");
    }

    #[test]
    fn a_group_by_members_in_any_order_or_by_thread_id_resolves() {
        let f = fixture();
        f.store.allow_imessage_outbound("chat777").unwrap();
        let by_members = format!("members:{GROUP_MEMBER}; {PHONE2}; jane");
        for q in [by_members.as_str(), "imessage:chat777", "chat777"] {
            let out = compose(&f.store, &f.config, q, "hi", true);
            let ComposeOutcome::Preview { recipient, target } = out else {
                panic!("{q}: expected Preview, got {out:?}");
            };
            assert!(recipient.group, "{q}");
            assert_eq!(recipient.handle, "chat777", "{q}");
            assert_eq!(target.kind, ImessageTargetKind::ChatGuid, "{q}");
            assert_eq!(target.target, "any;+;chat777", "{q}");
        }
        assert_eq!(pending_count(&f.store), 0);
    }

    #[test]
    fn group_member_refusals_store_nothing() {
        let f = fixture();
        for id in ["chat777", "chat778", "chat780"] {
            f.store.allow_imessage_outbound(id).unwrap();
        }
        // Nobody shares a group with exactly these people: never start one.
        let r = reason(compose(&f.store, &f.config, "members:Jane; Pat New", "hi", false));
        assert!(r.contains("no existing iMessage group"), "{r}");
        // Exact membership: two of chat777's three members are not chat777,
        // and two groups with the same members ask, naming their GUIDs.
        let out = compose(&f.store, &f.config, &format!("members:Jane; {PHONE2}"), "hi", false);
        let ComposeOutcome::Ambiguous { candidates, .. } = out else {
            panic!("expected Ambiguous, got {out:?}");
        };
        assert_eq!(candidates.len(), 2, "{candidates:?}");
        assert!(candidates.iter().all(|c| !c.contains("Trip planning")), "{candidates:?}");
        // Every member must resolve.
        let r = reason(compose(&f.store, &f.config, "members:Jane; Nobody Here", "hi", false));
        assert!(r.contains("Nobody Here"), "{r}");
        let r = reason(compose(&f.store, &f.config, "members:Jane; No Phone", "hi", false));
        assert!(r.contains("no iMessage identity"), "{r}");
        // A group is not a member.
        let r = reason(compose(&f.store, &f.config, "members:Jane; #Book club", "hi", false));
        assert!(r.contains("people or handles"), "{r}");
        assert_eq!(pending_count(&f.store), 0);
        assert_eq!(f.store.list_imessage_outbox(10).unwrap().len(), 0);
    }

    #[test]
    fn repeated_to_names_a_group_by_its_members() {
        use clap::Parser;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: ComposeArgs,
        }
        let two = Cli::try_parse_from(["x", "--to", "Jane", "--to", GROUP_MEMBER, "--body", "hi"]).unwrap();
        assert_eq!(two.args.query(), format!("members:Jane; {GROUP_MEMBER}"));
        let one = Cli::try_parse_from(["x", "--to", "Jane", "--body", "hi"]).unwrap();
        assert_eq!(one.args.query(), "Jane");
        assert!(Cli::try_parse_from(["x", "--to", "a", "--to", "b", "--chat-guid", "g", "--body", "hi"]).is_err());
    }

    #[test]
    fn chat_guid_flag_selects_a_group_and_conflicts_with_to() {
        use clap::Parser;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: ComposeArgs,
        }
        let ok = Cli::try_parse_from(["x", "--chat-guid", "any;+;chat777", "--body", "hi"]).unwrap();
        assert_eq!(ok.args.query(), "chat-guid:any;+;chat777");
        let to = Cli::try_parse_from(["x", "--to", "#Trip planning", "--body", "hi"]).unwrap();
        assert_eq!(to.args.query(), "#Trip planning");
        assert!(Cli::try_parse_from(["x", "--to", "Jane", "--chat-guid", "g", "--body", "hi"]).is_err());
        assert!(Cli::try_parse_from(["x", "--body", "hi"]).is_err(), "one recipient is required");
    }

    struct ReviseFixture;
    #[async_trait::async_trait]
    impl augmentagent_channel_core::Reasoner for ReviseFixture {
        async fn call(
            &self,
            opts: &augmentagent_channel_core::reasoner::ReasonerOpts,
            prompt: &str,
        ) -> anyhow::Result<String> {
            if opts.system_prompt.contains("You select evidence") {
                assert!(prompt.contains("hello world") && prompt.contains("make it warmer"));
                return Ok(r#"{"action":"ready","facts":[],"gaps":[]}"#.into());
            }
            assert!(prompt.contains("editing an iMessage text"));
            assert!(prompt.contains("<previous_draft>\nhello world\n</previous_draft>"));
            assert!(prompt.contains("make it warmer"));
            assert!(!prompt.contains("<original_email>") && !prompt.contains("<inbound>"));
            Ok("hello world!".into())
        }
    }
    #[tokio::test]
    async fn imessage_compose_revise_and_recompose_keep_owner_intent_without_an_inbound() {
        use augmentagent_channel_core::{
            cooldown::CooldownLatch, fallback::FallbackReasoner, providers::ProviderKind,
        };
        let f = fixture();
        f.store.allow_imessage_outbound(PHONE).unwrap();
        let ComposeOutcome::Card { action_id, .. } =
            compose(&f.store, &f.config, "Jane", "hello world", false)
        else {
            panic!()
        };
        let mut approver = crate::test_support::approver_with_store(Arc::clone(&f.store));
        approver.reasoner = Arc::new(FallbackReasoner::for_tests(
            vec![(ProviderKind::Claude, Arc::new(ReviseFixture))],
            CooldownLatch::at(f._dir.path().join("cooldowns.json")),
        ));
        let out = approver.run_revise(&action_id, "make it warmer").await;
        assert!(
            matches!(out, ApprovalActionOutcome::Revised { .. }),
            "{out:?}"
        );
        let row = f.store.get_action_with_email(&action_id).unwrap().unwrap();
        assert_eq!(row.action.draft_body.as_deref(), Some("hello world!"));
        assert_eq!(f.store.draft_context_receipts(&action_id).unwrap().len(), 1);
        assert_eq!(row.email.kind, "compose");
        f.store
            .mark_pending_superseded_by_ids(&[action_id.clone()], "synthetic replacement")
            .unwrap();
        assert!(matches!(
            approver.run_recompose(&action_id).await,
            ApprovalActionOutcome::Recomposed
        ));
        let row = f.store.get_action_with_email(&action_id).unwrap().unwrap();
        assert_eq!(row.email.kind, "compose");
        assert_eq!(row.action.status, "pending");
        assert!(f.store.list_imessage_outbox(10).unwrap().is_empty());
    }
}
