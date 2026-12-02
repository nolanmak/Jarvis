use anyhow::{Context, Result};
use augmentagent_channel_core::{
    decision::DecisionKind,
    ingest::{spawn_ingest, IngestTrigger},
    reasoner::Reasoner,
};
use augmentagent_channel_whatsapp_history::{self as history, Config};
use augmentagent_store::Store;
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[derive(clap::Subcommand)]
pub enum Op {
    /// Pull an optional Git feed and import searchable history once; no LLM calls.
    PollOnce,
    /// Owner policy for existing and future WhatsApp chats, groups included
    /// (#1763). Every reply still needs Approve; explicit denials win.
    ContactDefaults {
        #[arg(long, required = true, action = clap::ArgAction::Set)]
        inbound: bool,
        #[arg(long, required = true, action = clap::ArgAction::Set)]
        outbound: bool,
    },
    /// Draft reply cards for a chat (its JID), lifting any denial.
    AllowInbound { jid: String },
    /// Never draft reply cards for a chat, even while defaults are on.
    DenyInbound { jid: String },
    /// Allow approved replies for a chat, lifting any denial.
    AllowOutbound { jid: String },
    /// Refuse approved replies for a chat (archive cards and the live
    /// channel), even while defaults are on.
    DenyOutbound { jid: String },
    /// Print defaults, explicit entries and denials for both directions.
    Allowlist,
    /// Approved replies still awaiting your paste, and ones never seen in the
    /// archive (marked error, never resent).
    Status,
    /// Draft a reply card now for a chat you haven't answered (its JID),
    /// skipping triage. Posts to Discord when the bot token is set; otherwise
    /// the daemon's approval queue posts it.
    Card { jid: String },
}

/// #2829 — the one seam where an approved WhatsApp card (an archive reply
/// card or a `whatsapp compose` card) turns into delivery. Compose and the
/// reply cards never send; `ReplyApprover` hands every approved WhatsApp
/// card to [`sender`]. Today that is [`ManualPaste`]; an automatic sender
/// plugs in here without touching compose or the cards.
#[async_trait::async_trait]
pub trait WhatsappSender: Send + Sync {
    async fn deliver(
        &self,
        store: &Store,
        action_id: &str,
        action: &augmentagent_store::ActionWithEmail,
    ) -> augmentagent_approval_discord::ApprovalActionOutcome;
}

/// The production sender: nothing is sent automatically ([`approve`]).
pub struct ManualPaste;

#[async_trait::async_trait]
impl WhatsappSender for ManualPaste {
    async fn deliver(
        &self,
        store: &Store,
        action_id: &str,
        action: &augmentagent_store::ActionWithEmail,
    ) -> augmentagent_approval_discord::ApprovalActionOutcome {
        approve(store, action_id, action)
    }
}

/// The sender approved WhatsApp cards go through: the Mac sender when
/// [`ENV_MAC_SEND`] is set, which itself falls back to [`ManualPaste`].
pub fn sender() -> &'static dyn WhatsappSender {
    static SENDER: std::sync::OnceLock<MacSender> = std::sync::OnceLock::new();
    SENDER.get_or_init(|| MacSender {
        enabled: std::env::var(ENV_MAC_SEND).is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes")),
    })
}

/// The text an approved WhatsApp card delivers, after the checks every
/// sender shares: a draft exists, it is not empty once card markers are
/// removed, and the chat is not on the outbound denial list (the card then
/// stays pending: Skip it, or `allow-outbound` to lift the denial).
fn approved_text(
    store: &Store,
    action: &augmentagent_store::ActionWithEmail,
) -> Result<String, augmentagent_approval_discord::ApprovalActionOutcome> {
    use augmentagent_approval_discord::ApprovalActionOutcome as Outcome;
    let Some(draft) = action.action.draft_body.as_deref() else {
        return Err(Outcome::Failed { message: "no draft body on action; nothing to send".into() });
    };
    // What is shown is exactly what is stored and matched later: a code
    // fence inside the draft would break the paste block, so neutralise it
    // here rather than only in the rendering (#1765).
    let text = augmentagent_approval_discord::strip_assumes_for_send(draft).replace("```", "'''");
    if text.trim().is_empty() {
        return Err(Outcome::Failed { message: "draft is empty after removing card markers".into() });
    }
    let jid = action.email.thread_id.as_deref().and_then(|t| t.strip_prefix(history::THREAD_PREFIX));
    match (jid, store.list_whatsapp_policy(true)) {
        (Some(jid), Ok((_, denied))) if denied.iter().any(|d| d == jid) => Err(Outcome::Failed {
            message: format!("replies to this chat are denied; run `augmentagent whatsapp-history allow-outbound {jid}` to lift it"),
        }),
        (_, Err(e)) => Err(Outcome::Failed { message: format!("checking the outbound policy failed: {e}") }),
        _ => Ok(text),
    }
}

/// The outcome for an action Approve could not move out of `pending`.
fn not_pending(store: &Store, action_id: &str) -> augmentagent_approval_discord::ApprovalActionOutcome {
    use augmentagent_approval_discord::ApprovalActionOutcome as Outcome;
    match store.get_action_with_email(action_id) {
        Ok(Some(row)) => Outcome::AlreadyResolved { status: row.action.status, detail: row.action.error_message },
        _ => Outcome::NotFound,
    }
}

/// #2838 — opt-in for the Mac sender. Unset: every approval is a manual paste.
pub const ENV_MAC_SEND: &str = "AUGMENTAGENT_WHATSAPP_MAC_SEND_ENABLED";
/// A sender heartbeat older than this means the Mac is away: hand off.
const MAC_SENDER_FRESH_MS: i64 = 3 * 60_000;

/// #2838 — types approved messages into WhatsApp Desktop on the Mac
/// (`scripts/whatsapp/send.py`). Approve queues the text; the archive
/// confirms it, as for a paste. Falls back to [`ManualPaste`] when disabled,
/// when the sender has not checked in recently or reports an error (for
/// example no Accessibility permission), or when the chat has no phone
/// number to address (groups, `@lid`).
pub struct MacSender {
    pub enabled: bool,
}

impl MacSender {
    /// The phone digits to send to, when the Mac sender can take this card.
    fn target(&self, store: &Store, action: &augmentagent_store::ActionWithEmail, now_ms: i64) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let link = action.email.thread_id.as_deref().and_then(history::reply::chat_link)?;
        let phone = link.rsplit('/').next()?.to_string();
        match store.whatsapp_sender_health() {
            Ok((Some(at), None)) if now_ms - at <= MAC_SENDER_FRESH_MS => Some(phone),
            _ => None,
        }
    }
}

#[async_trait::async_trait]
impl WhatsappSender for MacSender {
    async fn deliver(
        &self,
        store: &Store,
        action_id: &str,
        action: &augmentagent_store::ActionWithEmail,
    ) -> augmentagent_approval_discord::ApprovalActionOutcome {
        use augmentagent_approval_discord::ApprovalActionOutcome as Outcome;
        let Some(phone) = self.target(store, action, chrono::Utc::now().timestamp_millis()) else {
            return ManualPaste.deliver(store, action_id, action).await;
        };
        let text = match approved_text(store, action) {
            Ok(text) => text,
            Err(outcome) => return outcome,
        };
        match store.queue_whatsapp_send(action_id, &phone, &text) {
            Ok(true) => Outcome::Approved,
            Ok(false) => not_pending(store, action_id),
            Err(e) => Outcome::Failed { message: format!("queueing the WhatsApp send failed: {e}") },
        }
    }
}

/// #1765 — Approve on a WhatsApp archive card. Nothing is sent: the action
/// becomes `approved` with `MANUAL_SEND_PENDING`, the owner gets the text to
/// paste, and the archive later confirms it (`reply::WhatsappReplier`).
pub fn approve(
    store: &Store,
    action_id: &str,
    action: &augmentagent_store::ActionWithEmail,
) -> augmentagent_approval_discord::ApprovalActionOutcome {
    use augmentagent_approval_discord::ApprovalActionOutcome as Outcome;
    let text = match approved_text(store, action) {
        Ok(text) => text,
        Err(outcome) => return outcome,
    };
    match store.mark_manual_send_pending(action_id) {
        Ok(true) => {}
        Ok(false) => return not_pending(store, action_id),
        Err(e) => return Outcome::Failed { message: format!("recording the approval failed: {e}") },
    }
    // Keep the text the owner will paste on the row; confirmation matches it.
    if let Err(e) = store.with_conn(|c| {
        c.execute("UPDATE actions SET draftBody = ?2 WHERE id = ?1", augmentagent_store::rusqlite::params![action_id, text])
    }) {
        warn!(action_id, "storing the paste-ready text failed: {e}");
    }
    Outcome::ManualSendReady {
        link: action.email.thread_id.as_deref().and_then(history::reply::chat_link),
        text,
    }
}

/// #2838 — the Mac sender's side of the queue (`scripts/whatsapp/send.py`).
/// Sender-only; never on a reasoner allowlist.
#[derive(clap::Subcommand, Debug, Clone)]
pub enum OutboxOp {
    /// Hand the oldest queued message to the sender. Prints
    /// `{"version":1,"item":{action_id,phone,body}|null}`.
    Claim {
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        json: bool,
    },
    /// The sender checked in; `--error` carries a fixed diagnostic (for
    /// example a missing Accessibility permission) and pauses automatic sends.
    Heartbeat {
        #[arg(long)]
        error: Option<String>,
    },
    /// Report a claimed message: `dispatched` (typed and sent; the archive
    /// confirms it), `failed` (nothing was sent) or `unknown`.
    Complete {
        action_id: String,
        #[arg(long, value_parser = ["dispatched", "failed", "unknown"])]
        status: String,
        #[arg(long)]
        reason: Option<String>,
    },
}

pub fn outbox_command(store: &Store, op: &OutboxOp) -> Result<()> {
    use augmentagent_store::whatsapp_outbox::WhatsappDispatch;
    match op {
        OutboxOp::Claim { .. } => {
            let item = store.claim_whatsapp_outbox()?;
            println!("{}", serde_json::json!({"version": 1, "item": item}));
        }
        OutboxOp::Heartbeat { error } => {
            store.record_whatsapp_sender_heartbeat(error.as_deref().filter(|e| !e.trim().is_empty()))?;
            println!("{}", serde_json::json!({"version": 1}));
        }
        OutboxOp::Complete { action_id, status, reason } => {
            let reason = reason.clone().filter(|r| !r.trim().is_empty());
            let outcome = match status.as_str() {
                "dispatched" => WhatsappDispatch::Dispatched,
                "failed" => WhatsappDispatch::Failed(reason.unwrap_or_else(|| "no reason given".into())),
                _ => WhatsappDispatch::Unknown(reason.unwrap_or_else(|| "no reason given".into())),
            };
            let recorded = store.complete_whatsapp_outbox(action_id, &outcome)?;
            println!("{}", serde_json::json!({"version": 1, "recorded": recorded}));
        }
    }
    Ok(())
}

/// Owner-only policy commands (#1763). Never on a reasoner allowlist.
pub fn policy_command(store: &Store, op: &Op) -> Result<()> {
    let checked = |jid: &str| -> Result<String> {
        let jid = jid.trim();
        anyhow::ensure!(
            augmentagent_store::whatsapp_default_coverable(jid),
            "{jid:?} is not a WhatsApp person or group JID (<digits>@s.whatsapp.net, <digits>@lid, <id>@g.us)"
        );
        Ok(jid.to_string())
    };
    match op {
        Op::PollOnce => unreachable!("poll-once is async; see poll_command"),
        Op::ContactDefaults { inbound, outbound } => {
            store.set_whatsapp_contact_defaults(*inbound, *outbound)?
        }
        Op::AllowInbound { jid } => store.allow_whatsapp_inbound(&checked(jid)?)?,
        Op::DenyInbound { jid } => store.deny_whatsapp_inbound(&checked(jid)?)?,
        Op::AllowOutbound { jid } => store.allow_whatsapp_outbound(&checked(jid)?)?,
        Op::DenyOutbound { jid } => store.deny_whatsapp_outbound(&checked(jid)?)?,
        Op::Allowlist => {}
        Op::Status => {
            print!("{}", render_status(store)?);
            return Ok(());
        }
        Op::Card { .. } => unreachable!("card is async; see card_command"),
    }
    print!("{}", render_policy(store)?);
    Ok(())
}

pub fn render_status(store: &Store) -> Result<String> {
    let (awaiting, unconfirmed) = store.manual_send_counts()?;
    let mut out = format!(
        "manual sends awaiting paste\t{awaiting}\nmanual sends not confirmed in the archive\t{unconfirmed}\n"
    );
    if unconfirmed > 0 {
        out.push_str("Check WhatsApp for those chats: nothing was sent automatically, and nothing will be resent.\n");
    }
    Ok(out)
}

pub fn render_policy(store: &Store) -> Result<String> {
    let mut out = String::new();
    for (label, outbound) in [("inbound", false), ("outbound", true)] {
        let default = if store.whatsapp_contact_default(outbound)? {
            "all WhatsApp chats, groups included (approval required for replies)"
        } else {
            "explicit allowlist only"
        };
        out.push_str(&format!("{label} defaults\t{default}\n"));
        let (entries, denials) = store.list_whatsapp_policy(outbound)?;
        for jid in entries {
            out.push_str(&format!("{label}\t{jid}\n"));
        }
        for jid in denials {
            out.push_str(&format!("{label} denied\t{jid}\n"));
        }
    }
    Ok(out)
}

async fn poll(config: &Config, store: Arc<Store>) -> Result<history::Report> {
    if let Err(e) = history::refresh(config).await {
        warn!("{e:#}; reading the last on-disk WhatsApp bundle");
    }
    let directory = config.directory.clone();
    tokio::task::spawn_blocking(move || history::poll_once(&directory, &store)).await?
}

pub async fn poll_command(store: Arc<Store>) -> Result<()> {
    let config = Config::load()?.context("AUGMENTAGENT_WHATSAPP_HISTORY_DIR is required")?;
    let report = poll(&config, store).await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// `whatsapp-history card <jid>`: one owner-requested reply card.
pub async fn card_command(store: Arc<Store>, jid: &str, wiki_root: Option<PathBuf>) -> Result<()> {
    let config = Config::load()?.context("AUGMENTAGENT_WHATSAPP_HISTORY_DIR is required")?;
    let delta = history::conversation_delta(&config.directory, jid.trim(), 20)?;
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let broker: Arc<dyn augmentagent_approval_discord::ApprovalBroker> =
        match (env("DISCORD_BOT_TOKEN"), env("DISCORD_CHANNEL_ID"), env("DISCORD_ALLOWED_USER_ID")) {
            (Some(token), Some(channel), Some(owner)) => Arc::new(
                augmentagent_approval_discord::DiscordApprovalBroker::post_only(
                    &token,
                    channel.parse().context("DISCORD_CHANNEL_ID must be numeric")?,
                    owner.parse().context("DISCORD_ALLOWED_USER_ID must be numeric")?,
                    Arc::clone(&store),
                ),
            ),
            _ => anyhow::bail!("DISCORD_BOT_TOKEN, DISCORD_CHANNEL_ID and DISCORD_ALLOWED_USER_ID are required"),
        };
    let replier = history::reply::WhatsappReplier::new(
        Arc::clone(&store),
        augmentagent_channel_core::build_reasoner() as Arc<dyn Reasoner>,
        broker,
        wiki_root,
    );
    match replier.card_requested(&delta, chrono::Utc::now().timestamp_millis()).await? {
        augmentagent_channel_imessage::Handled::Card { superseded } => {
            println!("card posted for {} (superseded {superseded} older card(s))", delta.conversation.title)
        }
        other => println!("no card: {other:?}"),
    }
    Ok(())
}

pub async fn run_loop<R: Reasoner + 'static>(
    config: Config,
    store: Arc<Store>,
    reasoner: Arc<R>,
    broker: Arc<dyn augmentagent_approval_discord::ApprovalBroker>,
    wiki_root: Option<PathBuf>,
    wiki_schema: Option<String>,
    shutdown: CancellationToken,
) -> Result<()> {
    let wiki_capture = augmentagent_channel_imessage::history_wiki_capture_enabled();
    let poll_interval = history::poll_interval();
    let mut interval = tokio::time::interval(poll_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // #1764 — reply cards for chats the owner's policy covers.
    let replier = history::reply::WhatsappReplier::new(
        Arc::clone(&store),
        Arc::clone(&reasoner) as Arc<dyn Reasoner>,
        broker,
        wiki_root.clone(),
    );
    info!(
        wiki_capture,
        poll_secs = poll_interval.as_secs(),
        "WhatsApp history poller started"
    );
    loop {
        tokio::select! { _ = shutdown.cancelled() => return Ok(()), _ = interval.tick() => {} }
        let report = tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            result = poll(&config, Arc::clone(&store)) => match result {
                Ok(report) => report,
                Err(e) => { warn!("WhatsApp history poll failed: {e:#}"); continue; }
            }
        };
        info!(
            inserted = report.inserted,
            conversations = report.conversations_with_new,
            skipped = report.skipped,
            "WhatsApp history poll complete"
        );
        let replies = replier.handle_deltas(&report.deltas).await;
        if replies != Default::default() {
            info!(?replies, "WhatsApp reply cards");
        }
        if !wiki_capture {
            continue;
        }
        let (Some(root), Some(schema)) = (&wiki_root, &wiki_schema) else {
            continue;
        };
        for delta in report.deltas.iter().filter(|d| !d.first_run) {
            spawn_ingest(
                Arc::clone(&reasoner),
                root.clone(),
                schema.clone(),
                history::capture_email(delta),
                DecisionKind::Capture,
                Some("WhatsApp history sync".into()),
                None,
                IngestTrigger::WhatsappHistory,
            );
        }
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[test]
    fn whatsapp_history_allowlist_prints_defaults_entries_and_denials() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("d.db")).unwrap();
        let group = "120363001234567890@g.us";
        policy_command(&store, &Op::ContactDefaults { inbound: true, outbound: false }).unwrap();
        policy_command(&store, &Op::DenyInbound { jid: group.into() }).unwrap();
        policy_command(&store, &Op::AllowOutbound { jid: "14155550123@s.whatsapp.net".into() }).unwrap(); // pii-ok synthetic
        let text = render_policy(&store).unwrap();
        assert!(text.contains("inbound defaults\tall WhatsApp chats, groups included"), "{text}");
        assert!(text.contains("outbound defaults\texplicit allowlist only"), "{text}");
        assert!(text.contains(&format!("inbound denied\t{group}")), "{text}");
        assert!(text.contains("outbound\t14155550123@s.whatsapp.net"), "{text}"); // pii-ok synthetic
        assert!(!store.is_whatsapp_inbound_allowed(group).unwrap());
    }

    #[test]
    fn policy_commands_refuse_broadcast_and_malformed_jids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("d.db")).unwrap();
        for jid in ["status@broadcast", "1@newsletter", "Ski Trip", ""] {
            let err = policy_command(&store, &Op::AllowInbound { jid: jid.into() }).unwrap_err();
            assert!(err.to_string().contains("not a WhatsApp person or group JID"), "{err}");
        }
        assert_eq!(store.list_whatsapp_policy(false).unwrap(), (vec![], vec![]));
    }
}

#[cfg(test)]
mod approve_tests {
    use super::*;
    use augmentagent_approval_discord::ApprovalActionOutcome;
    use augmentagent_store::ActionStatus;

    const DM: &str = "14155550123@s.whatsapp.net"; // pii-ok synthetic
    const GROUP: &str = "120363001234567890@g.us";

    fn seed(store: &Store, jid: &str, draft: &str) -> String {
        let email = augmentagent_store::Email {
            message_id: format!("{}{jid}:3", history::THREAD_PREFIX),
            thread_id: Some(format!("{}{jid}", history::THREAD_PREFIX)),
            from: "Jane <+14155550123>".into(), // pii-ok synthetic
            to: String::new(),
            cc: String::new(),
            attachments: vec![],
            subject: "WhatsApp: Jane".into(),
            body: "dinner?".into(),
            date: "2026-11-01T12:00:00-04:00".into(),
            account_entity_id: Some(history::ACCOUNT.into()),
            platform: "whatsapp".into(),
            kind: "dm".into(),
        };
        store.upsert_email(&email).unwrap();
        store
            .log_action(&email.message_id, email.thread_id.as_deref(), &email.from, &email.subject,
                        Some(&email.body), Some(draft), ActionStatus::Pending)
            .unwrap()
    }

    fn fixture() -> (Arc<Store>, crate::ReplyApprover, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path().join("d.db")).unwrap());
        let approver = crate::test_support::approver_with_store(Arc::clone(&store));
        (store, approver, dir)
    }

    #[tokio::test]
    async fn approve_history_card_has_no_side_effects_and_shows_copyable_text() {
        let (store, approver, _d) = fixture();
        let id = seed(&store, DM, "yes, 7 works");
        let outbox_before: i64 = store.with_conn(|c| c.query_row("SELECT COUNT(*) FROM imessage_outbox", [], |r| r.get(0))).unwrap();
        // Routed through the real Approve ladder: never Gmail, never the sidecar.
        let out = approver.run_approve(&id).await;
        let ApprovalActionOutcome::ManualSendReady { text, link } = out else { panic!("{out:?}") };
        assert_eq!(text, "yes, 7 works");
        assert_eq!(link.as_deref(), Some("https://wa.me/14155550123")); // pii-ok synthetic
        let row = store.get_action_with_email(&id).unwrap().unwrap();
        assert_eq!(row.action.status, "approved");
        assert_eq!(row.action.error_message.as_deref(), Some(augmentagent_store::MANUAL_SEND_PENDING));
        let outbox_after: i64 = store.with_conn(|c| c.query_row("SELECT COUNT(*) FROM imessage_outbox", [], |r| r.get(0))).unwrap();
        assert_eq!(outbox_before, outbox_after);
        let described = augmentagent_approval_discord::outcome::describe(&ApprovalActionOutcome::ManualSendReady { text, link });
        assert!(described.contains("not sent automatically") && described.contains("```\nyes, 7 works\n```"), "{described}");
        // A second click never re-approves.
        assert!(matches!(approver.run_approve(&id).await, ApprovalActionOutcome::AlreadyResolved { .. }));
    }

    #[tokio::test]
    async fn approve_strips_assume_markers_and_group_cards_have_no_link() {
        let (store, approver, _d) = fixture();
        let draft = augmentagent_approval_discord::append_assumes_marker("See you all there.", &["Friday".to_string()]);
        let id = seed(&store, GROUP, &draft);
        let ApprovalActionOutcome::ManualSendReady { text, link } = approver.run_approve(&id).await else { panic!() };
        assert_eq!(text.trim(), "See you all there.");
        assert_eq!(link, None);
        let row = store.get_action_with_email(&id).unwrap().unwrap();
        assert_eq!(row.action.draft_body.as_deref().map(str::trim), Some("See you all there."), "stored text is what gets matched");
    }

    struct Redraft;

    #[async_trait::async_trait]
    impl augmentagent_channel_core::Reasoner for Redraft {
        async fn call(&self, o: &augmentagent_channel_core::reasoner::ReasonerOpts, _m: &str) -> anyhow::Result<String> {
            if o.system_prompt.contains("You select evidence") {
                return Ok(r#"{"action":"ready","facts":[],"gaps":[]}"#.into());
            }
            Ok("a warmer reply".into())
        }
    }

    #[tokio::test]
    async fn revise_and_skip_route_to_the_history_paths_never_gmail() {
        let (store, mut approver, dir) = fixture();
        approver.reasoner = Arc::new(augmentagent_channel_core::fallback::FallbackReasoner::for_tests(
            vec![(augmentagent_channel_core::ProviderKind::Claude, Arc::new(Redraft) as Arc<dyn augmentagent_channel_core::Reasoner>)],
            augmentagent_channel_core::cooldown::CooldownLatch::at(dir.path().join("latch.json")),
        ));
        let id = seed(&store, DM, "yes");
        // The Gmail tail would fail here (no Google route, fake Composio key).
        match approver.run_revise(&id, "warmer").await {
            ApprovalActionOutcome::Revised { draft, .. } => assert_eq!(draft, "a warmer reply"),
            other => panic!("expected Revised, got {other:?}"),
        }
        // A group card reposted after Revise keeps its subject and every member.
        let mut conv = augmentagent_channel_imessage::Conversation {
            identifier: GROUP.into(),
            title: "Ski Trip".into(),
            participants: vec!["+14155550999".into(), "111@lid".into()], // pii-ok synthetic
            service: "WhatsApp".into(),
            ..Default::default()
        };
        conv.participant_names.insert("111@lid".into(), "Ana".into());
        let entry = augmentagent_channel_imessage::MessageEntry {
            timestamp: "2026-11-01T12:00:00-04:00".into(),
            sender: "111@lid".into(),
            body: "Sam, can you drive?".into(),
            attachments: vec![],
        };
        // Stored the way `poll_once` stores it.
        let stored = history::email(&conv, 4, &entry);
        store.upsert_email_backfill(&stored, 1).unwrap();
        store.record_reply_recipients(&stored).unwrap();
        let gid = store
            .log_action(&stored.message_id, stored.thread_id.as_deref(), &stored.from, "WhatsApp group: Ski Trip",
                        Some(&stored.body), Some("yes"), ActionStatus::Pending)
            .unwrap();
        match approver.run_revise(&gid, "shorter").await {
            ApprovalActionOutcome::Revised { email, .. } => {
                assert_eq!(email.subject, "WhatsApp group: Ski Trip");
                assert_eq!(email.to, "+14155550999, Ana <111@lid>"); // pii-ok synthetic
            }
            other => panic!("expected Revised, got {other:?}"),
        }
        let row = store.get_action_with_email(&id).unwrap().unwrap();
        assert_eq!((row.action.status.as_str(), row.draft_id.as_deref()), ("pending", None));
        assert_eq!(row.action.draft_body.as_deref(), Some("a warmer reply"));
        assert!(matches!(approver.run_skip(&id).await, ApprovalActionOutcome::Skipped));
        assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, "rejected");
    }

    #[tokio::test]
    async fn shown_and_stored_text_are_identical_even_with_code_fences() {
        let (store, approver, _d) = fixture();
        let id = seed(&store, DM, "run ```ls``` first");
        let ApprovalActionOutcome::ManualSendReady { text, link } = approver.run_approve(&id).await else { panic!() };
        assert_eq!(text, "run QQQlsQQQ first".replace("QQQ", "'''"));
        let stored = store.get_action_with_email(&id).unwrap().unwrap().action.draft_body.unwrap();
        assert_eq!(stored, text, "confirmation compares against exactly what was shown");
        let shown = augmentagent_approval_discord::outcome::describe(&ApprovalActionOutcome::ManualSendReady { text: text.clone(), link });
        assert!(shown.contains(&format!("```\n{text}\n```")), "{shown}");
    }

    #[tokio::test]
    async fn deny_outbound_refuses_an_archive_card_and_leaves_it_pending() {
        let (store, approver, _d) = fixture();
        store.deny_whatsapp_outbound(GROUP).unwrap();
        let id = seed(&store, GROUP, "see you all");
        let ApprovalActionOutcome::Failed { message } = approver.run_approve(&id).await else { panic!() };
        assert!(message.contains(&format!("allow-outbound {GROUP}")), "{message}");
        assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, "pending");
        store.allow_whatsapp_outbound(GROUP).unwrap();
        assert!(matches!(approver.run_approve(&id).await, ApprovalActionOutcome::ManualSendReady { .. }));
        // Outbound defaults stay off: only a denial refuses, never the absence of an entry.
        let other = seed(&store, DM, "hi");
        assert!(!store.is_whatsapp_outbound_allowed(DM).unwrap());
        assert!(matches!(approver.run_approve(&other).await, ApprovalActionOutcome::ManualSendReady { .. }));
    }

    #[test]
    fn status_reports_awaiting_and_unconfirmed_manual_sends() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("d.db")).unwrap();
        let a = seed(&store, DM, "one");
        let b = seed(&store, GROUP, "two");
        assert!(store.mark_manual_send_pending(&a).unwrap() && store.mark_manual_send_pending(&b).unwrap());
        store.with_conn(|c| c.execute("UPDATE actions SET updatedAt = 0 WHERE id = ?1", [&b])).unwrap();
        assert_eq!(store.expire_manual_sends(1).unwrap(), vec![b]);
        let text = render_status(&store).unwrap();
        assert!(text.contains("awaiting paste\t1") && text.contains("not confirmed in the archive\t1"), "{text}");
        assert!(text.contains("nothing will be resent"), "{text}");
    }

    #[tokio::test]
    async fn live_whatsapp_rows_never_take_the_history_path() {
        let (store, approver, _d) = fixture();
        let id = seed(&store, DM, "hi");
        store.with_conn(|c| c.execute("UPDATE emails SET accountEntityId = 'whatsapp:+14155550000'", [])).unwrap(); // pii-ok synthetic
        let out = approver.run_approve(&id).await;
        assert!(!matches!(out, ApprovalActionOutcome::ManualSendReady { .. }), "{out:?}");
        assert_ne!(store.get_action_with_email(&id).unwrap().unwrap().action.error_message.as_deref(), Some(augmentagent_store::MANUAL_SEND_PENDING));
    }
}

#[cfg(test)]
mod mac_sender_tests {
    use super::*;
    use augmentagent_approval_discord::ApprovalActionOutcome;
    use augmentagent_store::ActionStatus;

    const DM: &str = "14155550123@s.whatsapp.net"; // pii-ok synthetic
    const GROUP: &str = "120363001234567890@g.us";

    fn seed(store: &Store, jid: &str, draft: &str) -> String {
        let email = augmentagent_store::Email {
            message_id: format!("{}{jid}:9", history::THREAD_PREFIX),
            thread_id: Some(format!("{}{jid}", history::THREAD_PREFIX)),
            from: "Jane <+14155550123>".into(), // pii-ok synthetic
            to: String::new(),
            cc: String::new(),
            attachments: vec![],
            subject: "WhatsApp: Jane".into(),
            body: "dinner?".into(),
            date: "2026-11-01T12:00:00-04:00".into(),
            account_entity_id: Some(history::ACCOUNT.into()),
            platform: "whatsapp".into(),
            kind: "dm".into(),
        };
        store.upsert_email(&email).unwrap();
        store
            .log_action(&email.message_id, email.thread_id.as_deref(), &email.from, &email.subject,
                        Some(&email.body), Some(draft), ActionStatus::Pending)
            .unwrap()
    }

    fn fx() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("d.db")).unwrap();
        (dir, store)
    }

    async fn approve(sender: &MacSender, store: &Store, id: &str) -> ApprovalActionOutcome {
        let row = store.get_action_with_email(id).unwrap().unwrap();
        sender.deliver(store, id, &row).await
    }

    /// A fake Mac sender: claim → dispatched through the CLI ops.
    fn fake_mac_sends(store: &Store) -> Vec<augmentagent_store::whatsapp_outbox::WhatsappOutboxItem> {
        let mut sent = vec![];
        while let Some(item) = store.claim_whatsapp_outbox().unwrap() {
            outbox_command(store, &OutboxOp::Complete { action_id: item.action_id.clone(), status: "dispatched".into(), reason: None }).unwrap();
            sent.push(item);
        }
        sent
    }

    #[tokio::test]
    async fn approve_queues_one_send_for_a_healthy_mac_and_the_archive_confirms_it() {
        let (_d, store) = fx();
        outbox_command(&store, &OutboxOp::Heartbeat { error: None }).unwrap();
        let id = seed(&store, DM, "yes, 7 works\n\n<!--aa:assumes\ndinner is on\n-->");
        let mac = MacSender { enabled: true };
        assert!(matches!(approve(&mac, &store, &id).await, ApprovalActionOutcome::Approved));
        // A second Approve queues nothing.
        assert!(matches!(approve(&mac, &store, &id).await, ApprovalActionOutcome::AlreadyResolved { .. }));
        let sent = fake_mac_sends(&store);
        assert_eq!(sent.len(), 1, "one send per approved action");
        assert_eq!((sent[0].phone.as_str(), sent[0].body.as_str()), ("14155550123", "yes, 7 works")); // pii-ok synthetic
        // Dispatched is not sent: the action waits for the archive.
        assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, "approved");
        let pending = store.manual_sends_pending_for_thread(&format!("{}{DM}", history::THREAD_PREFIX)).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1, "yes, 7 works");
        assert!(store.confirm_manual_send(&id).unwrap());
        assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, "sent");
    }

    #[tokio::test]
    async fn hand_off_when_disabled_stale_erroring_or_unaddressable() {
        let (_d, store) = fx();
        let manual = |o: &ApprovalActionOutcome| matches!(o, ApprovalActionOutcome::ManualSendReady { .. });
        // Disabled.
        outbox_command(&store, &OutboxOp::Heartbeat { error: None }).unwrap();
        let id = seed(&store, DM, "a");
        assert!(manual(&approve(&MacSender { enabled: false }, &store, &id).await));
        // Never checked in / stale.
        let (_d2, fresh) = fx();
        let id = seed(&fresh, DM, "b");
        assert!(manual(&approve(&MacSender { enabled: true }, &fresh, &id).await));
        let (_d3, stale) = fx();
        stale.record_whatsapp_sender_heartbeat(None).unwrap();
        stale.with_conn(|c| c.execute("UPDATE whatsapp_sender_health SET heartbeat_at_ms = heartbeat_at_ms - 600000", [])).unwrap();
        let id = seed(&stale, DM, "c");
        assert!(manual(&approve(&MacSender { enabled: true }, &stale, &id).await));
        // Reporting a missing Accessibility permission.
        let (_d4, denied) = fx();
        outbox_command(&denied, &OutboxOp::Heartbeat { error: Some("Accessibility permission missing".into()) }).unwrap();
        let id = seed(&denied, DM, "d");
        assert!(manual(&approve(&MacSender { enabled: true }, &denied, &id).await));
        // A group has no phone to address.
        let (_d5, group) = fx();
        outbox_command(&group, &OutboxOp::Heartbeat { error: None }).unwrap();
        let id = seed(&group, GROUP, "e");
        assert!(manual(&approve(&MacSender { enabled: true }, &group, &id).await));
        for s in [&store, &fresh, &stale, &denied, &group] {
            assert_eq!(s.claim_whatsapp_outbox().unwrap(), None, "nothing queued on hand-off");
        }
    }

    #[tokio::test]
    async fn denied_chats_are_never_queued() {
        let (_d, store) = fx();
        outbox_command(&store, &OutboxOp::Heartbeat { error: None }).unwrap();
        store.deny_whatsapp_outbound(DM).unwrap();
        let id = seed(&store, DM, "hi");
        let out = approve(&MacSender { enabled: true }, &store, &id).await;
        assert!(matches!(&out, ApprovalActionOutcome::Failed { message } if message.contains("allow-outbound")), "{out:?}");
        assert_eq!(store.claim_whatsapp_outbox().unwrap(), None);
        assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, "pending");
    }

    #[test]
    fn a_failed_mac_send_fails_the_action_for_a_manual_send() {
        let (_d, store) = fx();
        let id = seed(&store, DM, "hi");
        assert!(store.queue_whatsapp_send(&id, "14155550123", "hi").unwrap()); // pii-ok synthetic
        store.claim_whatsapp_outbox().unwrap().unwrap();
        outbox_command(&store, &OutboxOp::Complete { action_id: id.clone(), status: "failed".into(), reason: Some("WhatsApp is not running".into()) }).unwrap();
        let row = store.get_action_with_email(&id).unwrap().unwrap();
        assert_eq!(row.action.status, "error");
        assert!(row.action.error_message.unwrap().contains("Send it by hand"));
    }
}
