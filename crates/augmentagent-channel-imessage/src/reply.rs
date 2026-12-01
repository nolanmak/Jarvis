//! Reply cards for inbound iMessages (#1306).
//!
//! After each bundle poll, every conversation the operator opted in with
//! `augmentagent imessage allow-inbound` whose newest entry is from the
//! other person gets triaged; a `reply` decision becomes a pending action
//! with a draft and one approval card, the same flow as Telegram. Approve
//! then queues the send (#1303). SMS/RCS and the first sync of a bundle never
//! produce cards. iMessage groups do (#1738), with a higher bar: the triage
//! prompt carries [`GROUP_TRIAGE_POLICY`], and Approve sends to the exported
//! chat guid only (`resolve_target`).

use std::path::PathBuf;
use std::sync::Arc;

use augmentagent_approval_discord::ApprovalBroker;
use augmentagent_channel_core::decision::{parse as parse_decision, DecisionKind};
use augmentagent_channel_core::prompt::{draft_user_message, triage_user_message};
use augmentagent_channel_core::reasoner::{draft_opts, triage_opts};
use augmentagent_channel_core::Reasoner;
use augmentagent_store::{ActionStatus, Email, Store, TriageResult, NUDGE_INTERVAL_MS};
use tracing::{info, warn};

use crate::bundle::synthetic_imessage_email;
use crate::sync::PollDelta;

/// Entries of context shown to triage and draft, newest last.
const CONTEXT_ENTRIES: usize = 10;

/// `emails.kind` of a message the owner started with `imessage compose`
/// (#1635). Such cards are never retired by inbound traffic.
pub const COMPOSE_KIND: &str = "compose";

/// Appended to the trusted part of the triage prompt for a group card
/// (#1738). The group's title and members ride in the card's Subject/To.
pub const GROUP_TRIAGE_POLICY: &str = "\n\nThis message is from an iMessage GROUP chat (members in To; the owner's own entries are marked `me`). The bar for \"reply\" is higher than in a 1:1: choose \"reply\" only when the newest message addresses the owner (by name, a direct question to them, or an answer to something they said) or asks something that is clearly the owner's to answer. General chatter, reactions, logistics between other members and questions addressed to someone else are \"skip\", not \"flag\". Choose \"flag\" only for something important the owner must see today.";

/// The group triage policy and draft note for `platform` (`email.platform`).
/// iMessage keeps the exact #1739 wording (#448: triage prompt changes are
/// measured, never incidental); other platforms swap in their own name.
pub fn group_notes(platform: &str) -> (String, String) {
    let name = match platform {
        "whatsapp" => "WhatsApp",
        _ => return (GROUP_TRIAGE_POLICY.into(), GROUP_DRAFT_NOTE.into()),
    };
    (
        GROUP_TRIAGE_POLICY.replace("an iMessage GROUP", &format!("a {name} GROUP")),
        GROUP_DRAFT_NOTE.replace("iMessage group", &format!("{name} group")),
    )
}

/// Appended to the draft prompt for a group card (#1738).
pub const GROUP_DRAFT_NOTE: &str = "\n\nThis reply goes to the whole iMessage group (members in To). Write one short message to the group; name the person you are answering when it would otherwise be unclear.";

#[derive(Debug, Clone)]
pub struct ImessageReplyConfig {
    pub skill_dir: PathBuf,
    pub wiki_root: Option<PathBuf>,
    /// #2283 — also card SMS/RCS threads (`AUGMENTAGENT_IMESSAGE_SMS_ENABLED`).
    pub phone_services: bool,
}

impl Default for ImessageReplyConfig {
    fn default() -> Self {
        Self {
            skill_dir: PathBuf::from("skills/imessage-triage"),
            wiki_root: None,
            phone_services: false,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReplyStats {
    pub own_sends: usize,
    pub manual_replies: usize,
    pub cards: usize,
    pub skipped: usize,
    pub flagged: usize,
    pub superseded: usize,
    pub errors: usize,
}

pub struct ImessageReplier {
    pub store: Arc<Store>,
    pub reasoner: Arc<dyn Reasoner>,
    pub approvals: Arc<dyn ApprovalBroker>,
    pub config: ImessageReplyConfig,
}

/// The card email for a delta, or `None` when no card is owed: first sync,
/// not iMessage, or the newest entry is the operator's own. A group card
/// names the group in the Subject and every member in To (#1738).
pub fn reply_email(delta: &PollDelta) -> Option<Email> {
    reply_email_for(delta, false)
}

/// [`reply_email`], also carding SMS/RCS threads when `phone_services` is
/// set (#2283). Their Subject names the service ("SMS (Android): …") so the
/// owner sees how the reply will go out before approving it.
pub fn reply_email_for(delta: &PollDelta, phone_services: bool) -> Option<Email> {
    let conv = &delta.conversation;
    let phone = phone_services && crate::target::PHONE_SERVICES.contains(&conv.service.as_str());
    if delta.first_run || (conv.service != "iMessage" && !phone) {
        return None;
    }
    let (idx, newest) = delta.new_entries.last()?;
    if newest.sender == "me" {
        return None;
    }
    let mut email = synthetic_imessage_email(conv, *idx, newest);
    email.body = context_body(&delta.new_entries);
    let service = if phone {
        crate::target::service_label(&conv.service)
    } else {
        "iMessage".to_string()
    };
    if conv.is_group() {
        email.subject = format!("{service} group: {}", conv.title);
        email.to = conv.participants.join(", ");
    } else if phone {
        email.subject = format!("{service}: {}", conv.title);
    }
    Some(email)
}

/// The last [`CONTEXT_ENTRIES`] entries as a card body, newest last. Shared
/// by every bundle-backed replier (iMessage, WhatsApp #1764).
pub fn context_body(entries: &[(usize, crate::bundle::MessageEntry)]) -> String {
    let start = entries.len().saturating_sub(CONTEXT_ENTRIES);
    entries[start..]
        .iter()
        .map(|(_, e)| {
            let mut s = format!("### [{}] {}\n{}", e.timestamp, e.sender, e.body);
            for a in &e.attachments {
                s.push('\n');
                s.push_str(a);
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The recipient's own recent messages from a bundle-backed card body
/// ([`context_body`]), for the register check (#2014). Only the person being
/// answered is evidence: the owner's `me` entries say nothing about the
/// register this reply has to mirror, and in a group neither do the other
/// members. A body that is not a context digest (an owner-started compose)
/// yields nothing, so such a draft is left unclassified rather than guessed.
fn recipient_samples(email: &Email) -> Vec<String> {
    crate::bundle::parse_entries(&email.body)
        .into_iter()
        .filter(|e| e.sender == email.from)
        .map(|e| e.body)
        .collect()
}

/// What [`draft_card`] did with one card email.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handled {
    Card { superseded: usize },
    Skipped,
    Flagged,
}

/// The platform-neutral half of a bundle reply: triage, then draft, then one
/// approval card that supersedes the thread's older card. Platforms keep
/// their own gating (allowlists, own-send echoes) and call this (#1764).
pub struct CardDrafter<'a> {
    pub store: &'a Store,
    pub reasoner: &'a dyn Reasoner,
    pub approvals: &'a dyn ApprovalBroker,
    pub config: &'a ImessageReplyConfig,
}

/// True when every new entry is the agent's own send coming back, so the
/// delta holds nothing new to learn from (#1307).
pub fn only_own_sends(store: &Store, delta: &PollDelta) -> bool {
    let (own, _) = split_own_entries(store, delta);
    own > 0 && own == delta.new_entries.len()
}

/// How close an entry's timestamp must be to an outbox row's completion for
/// the entry to be that send. The bundle carries no message guid.
const OWN_SEND_WINDOW_MS: i64 = 10 * 60_000;

/// In the self-chat, each send also arrives as an incoming copy from the
/// operator's own handle. A newest entry that matches a sent outbox row is
/// that echo, not someone writing in.
fn newest_is_echo_of_own_send(store: &Store, delta: &PollDelta) -> bool {
    let Some((_, newest)) = delta.new_entries.last() else {
        return false;
    };
    let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&newest.timestamp) else {
        return false;
    };
    let ts = ts.timestamp_millis();
    let conv = &delta.conversation;
    std::iter::once(&conv.identifier)
        .chain(conv.chat_guid.as_ref())
        .filter_map(|t| store.sent_imessage_outbox_for_target(t, 0).ok())
        .flatten()
        .any(|r| {
            r.body == newest.body
                && r.completed_at_ms
                    .is_some_and(|c| (ts - c).abs() <= OWN_SEND_WINDOW_MS)
        })
}

/// Split the delta's `me` entries into (agent's own sends, manual replies).
/// Each sent outbox row accounts for at most one entry.
fn split_own_entries(store: &Store, delta: &PollDelta) -> (usize, usize) {
    split_own_entries_since(store, delta, None)
}

fn split_own_entries_since(store: &Store, delta: &PollDelta, after: Option<i64>) -> (usize, usize) {
    let mine: Vec<&crate::bundle::MessageEntry> = delta
        .new_entries
        .iter()
        .map(|(_, e)| e)
        .filter(|e| e.sender == "me")
        .filter(|e| after.is_none_or(|after| chrono::DateTime::parse_from_rfc3339(&e.timestamp)
            .is_ok_and(|ts| ts.timestamp_millis() > after)))
        .collect();
    if mine.is_empty() {
        return (0, 0);
    }
    let conv = &delta.conversation;
    let mut rows = Vec::new();
    for target in std::iter::once(&conv.identifier).chain(conv.chat_guid.as_ref()) {
        match store.sent_imessage_outbox_for_target(target, 0) {
            Ok(r) => rows.extend(r),
            Err(e) => warn!("imessage outbox lookup failed: {e}"),
        }
    }
    let mut used = std::collections::HashSet::new();
    let mut own = 0;
    for entry in &mine {
        let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&entry.timestamp) else {
            continue;
        };
        let ts = ts.timestamp_millis();
        let hit = rows.iter().find(|r| {
            !used.contains(&r.id)
                && r.body == entry.body
                && r.completed_at_ms
                    .is_some_and(|c| (ts - c).abs() <= OWN_SEND_WINDOW_MS)
        });
        if let Some(r) = hit {
            used.insert(r.id);
            own += 1;
        }
    }
    (own, mine.len() - own)
}

impl ImessageReplier {
    pub async fn handle_deltas(&self, deltas: &[PollDelta]) -> ReplyStats {
        let mut stats = ReplyStats::default();
        for delta in deltas {
            if delta.conversation.chat_guid.as_deref().is_some_and(|guid|self.store.is_imessage_owner_conversation(guid).unwrap_or(true)) {
                continue;
            }
            if !delta.first_run {
                let (own, manual) = split_own_entries(&self.store, delta);
                stats.own_sends += own;
                stats.manual_replies += manual;
                if manual > 0 {
                    // The operator answered by hand; the pending draft is stale.
                    let thread = format!("imessage:{}", delta.conversation.identifier);
                    match self.store.pending_action_ids_for_thread_kind(&thread, COMPOSE_KIND) {
                        Ok(ids) => for id in ids {
                            if let Ok(Some(row)) = self.store.get_action_with_email(&id) {
                                let Ok(created) = chrono::DateTime::parse_from_rfc3339(&row.action.created_at) else { continue; };
                                if split_own_entries_since(&self.store, delta, Some(created.timestamp_millis())).1 == 0 { continue; }
                                // #2064 — once per draft revision. The note says
                                // Approve still sends the composed text; repeating
                                // it on every later manual text was 46 identical
                                // alerts for one compose left pending for days.
                                let revision = augmentagent_approval_discord::interaction::draft_revision(
                                    row.action.draft_body.as_deref().unwrap_or_default());
                                if self.store.compose_activity_noted(&id, &revision).unwrap_or(false) { continue; }
                                match self.approvals.note_compose_activity(&id, &row.email).await {
                                    Ok(()) => if let Err(error) = self.store.mark_compose_activity_noted(&id, &revision) {
                                        warn!(action_id=%id, "compose manual-activity note not recorded: {error}");
                                    },
                                    Err(error) => {
                                        warn!(action_id=%id, "compose manual-activity note failed: {error}");
                                        stats.errors += 1;
                                    }
                                }
                            }
                        },
                        Err(error) => warn!("compose manual-activity lookup failed: {error}"),
                    }
                    // #1640 — a *scheduled* reply goes stale the same way once
                    // the owner answers by hand after arming it. Scheduled
                    // composes are kept, for the #1635 reason below.
                    match self.store.scheduled_actions_for_thread_except_kind(&thread, COMPOSE_KIND) {
                        Ok(rows) => for (id, armed_at) in rows {
                            if split_own_entries_since(&self.store, delta, Some(armed_at)).1 == 0 { continue; }
                            // Snapshot the notice first: the supersede keeps
                            // the pointers, but nothing else will retire them
                            // once the row is no longer scheduled.
                            let notice = self.store.action_notice(&id).ok().flatten();
                            match self.store.mark_scheduled_superseded(
                                &id,
                                "superseded: you replied by hand after scheduling",
                                "imessage-manual-reply",
                            ) {
                                Ok(true) => {
                                    stats.superseded += 1;
                                    if let Some((chan, msg)) = notice {
                                        if let (Ok(c), Ok(m)) = (chan.parse::<u64>(), msg.parse::<u64>()) {
                                            if let Err(e) = self.approvals.delete_message(c, m).await {
                                                warn!(action_id=%id, "scheduled notice delete failed: {e}");
                                            }
                                        }
                                        let _ = self.store.clear_action_notice(&id);
                                    }
                                }
                                Ok(false) => {}
                                Err(e) => {
                                    warn!(action_id=%id, "cancelling a scheduled reply after a manual reply failed: {e}");
                                    stats.errors += 1;
                                }
                            }
                        },
                        Err(e) => warn!("scheduled reply lookup failed: {e}"),
                    }
                    // #1635 — a pending *compose* (a text the owner started)
                    // is not answered by the owner texting something else;
                    // only drafted replies go stale.
                    match self.store.mark_pending_drafts_superseded_by_thread_except_kind(
                        &thread,
                        "superseded by manual reply",
                        COMPOSE_KIND,
                    ) {
                        Ok(ids) => stats.superseded += ids.len(),
                        Err(e) => {
                            warn!("imessage supersede on manual reply failed: {e}");
                            stats.errors += 1;
                        }
                    }
                }
            }
            let Some(email) = reply_email_for(delta, self.config.phone_services) else {
                continue;
            };
            if newest_is_echo_of_own_send(&self.store, delta) {
                continue;
            }
            match self
                .store
                .is_imessage_inbound_allowed(&delta.conversation.identifier)
            {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    warn!("imessage inbound allowlist read failed: {e}");
                    stats.errors += 1;
                    continue;
                }
            }
            match self.handle_one(email, delta.conversation.is_group()).await {
                Ok(Handled::Card { superseded }) => {
                    stats.cards += 1;
                    stats.superseded += superseded;
                }
                Ok(Handled::Skipped) => stats.skipped += 1,
                Ok(Handled::Flagged) => stats.flagged += 1,
                Err(e) => {
                    warn!("imessage reply card failed: {e:#}");
                    stats.errors += 1;
                }
            }
        }
        stats
    }

    async fn handle_one(&self, email: Email, group: bool) -> anyhow::Result<Handled> {
        CardDrafter {
            store: &self.store,
            reasoner: self.reasoner.as_ref(),
            approvals: self.approvals.as_ref(),
            config: &self.config,
        }
        .draft(email, group, "superseded by a newer iMessage")
        .await
    }
}

impl CardDrafter<'_> {
    fn log(&self, email: &Email, draft: Option<&str>, status: ActionStatus) -> anyhow::Result<String> {
        Ok(self.store.log_action(
            &email.message_id,
            email.thread_id.as_deref(),
            &email.from,
            &email.subject,
            Some(&email.body),
            draft,
            status,
        )?)
    }

    /// `supersede_reason` names the platform in the older card's status.
    pub async fn draft(&self, email: Email, group: bool, supersede_reason: &str) -> anyhow::Result<Handled> {
        // Inbound trust (D6): junk and scam never reach triage; an unknown
        // sender's links are defanged and their images are not shown.
        let mut email = email;
        if augmentagent_trust::classified(&email.platform) { match augmentagent_trust::view(
            self.store,
            &email.platform,
            &email.message_id,
            &email.body,
            augmentagent_trust::Purpose::Triage,
            None,
        ) {
            augmentagent_trust::TrustedView::Withheld => {
                info!(message_id = %email.message_id, "[skip:trust] quarantined sender, no card");
                return Ok(Handled::Skipped);
            }
            augmentagent_trust::TrustedView::Altered(text) => {
                email.body = text;
                email.attachments.retain(|line| crate::draft_images::image_refs_in(line).is_none());
            }
            augmentagent_trust::TrustedView::Full(_) => {}
        } }
        let mut baseline = if augmentagent_channel_core::draft_workflow::enabled_for(&email.platform) {
            augmentagent_channel_core::draft_context::load_seed(
                self.store, &email, self.config.wiki_root.as_deref(),
            )?.prompt()
        } else { String::new() };
        let (group_policy, _) = group_notes(&email.platform);
        if group {
            baseline.push_str(&group_policy);
        }
        let triage = triage_opts(self.config.wiki_root.clone());
        // #2332 — triage sees the message's images, not just their names.
        let images = crate::draft_images::fetch(&email).await;
        let mut triage_prompt = triage_user_message(&email, &baseline, "");
        triage_prompt.push_str(&images.prompt_lines());
        let raw = self.reasoner.call(&triage, &triage_prompt).await?;
        drop(images);
        let decision = parse_decision(&raw)?;
        match decision.decision {
            DecisionKind::Reply => {}
            DecisionKind::Flag => {
                self.log(&email, None, ActionStatus::Flagged)?;
                self.store
                    .mark_email_processed(&email.message_id, TriageResult::Flag)?;
                let reason = decision.reason.as_deref().unwrap_or("flagged");
                if let Err(e) = self.approvals.post_flag_notice(&email, reason).await {
                    warn!("imessage flag notice failed: {e}");
                }
                return Ok(Handled::Flagged);
            }
            _ => {
                self.log(&email, None, ActionStatus::Skipped)?;
                self.store
                    .mark_email_processed(&email.message_id, TriageResult::Skip)?;
                return Ok(Handled::Skipped);
            }
        }
        self.card(email, group, supersede_reason).await
    }

    /// Draft and post a card without triage: the caller (the owner, asking
    /// for one) has already decided this message deserves a reply.
    pub async fn card(&self, email: Email, group: bool, supersede_reason: &str) -> anyhow::Result<Handled> {
        let (_, group_note) = group_notes(&email.platform);
        let skill = std::fs::read_to_string(self.config.skill_dir.join("SKILL.md"))
            .unwrap_or_default();
        let context = augmentagent_channel_core::draft_workflow::prepare(
            self.store, self.reasoner, &email,
            "Draft a response to the latest incoming message using relevant conversation and cross-platform evidence.",
            self.config.wiki_root.as_deref(),
        ).await?;
        let draft_opts = draft_opts(skill, self.config.wiki_root.clone());
        let mut evidence = context.prompt();
        if group {
            evidence.push_str(&group_note);
        }
        // #2014 — tell the drafter how this person writes, so the card is
        // mirrored at generation, not only flagged afterwards.
        let samples = recipient_samples(&email);
        let mut prompt = augmentagent_approval_discord::register::with_register_guidance(
            draft_user_message(&email, &evidence, "", "", "", ""),
            samples.iter().map(|s| s.as_str()),
        );
        // #2332 — the drafter looks at the images it is replying to.
        let images = crate::draft_images::fetch(&email).await;
        prompt.push_str(&images.prompt_lines());
        let drafted = self
            .reasoner
            .call(&draft_opts, &prompt)
            .await?
            .trim()
            .to_string();
        drop(images);
        if drafted.is_empty() {
            anyhow::bail!("draft came back empty");
        }
        let drafted = context.guard_draft(&drafted);
        // #2014 — hold the draft to the register the recipient writes in and
        // carry a mismatch to the card. Advisory: the card is still posted
        // and Approve still sends.
        let (drafted, register) = augmentagent_approval_discord::register::attach_dm_register_warning(
            samples.iter().map(|s| s.as_str()),
            &drafted,
        );
        if let Some(note) = &register {
            info!(message_id = %email.message_id, "imessage draft register mismatch: {note}");
        }
        // One live reply card per conversation: the newer message replaces
        // it. A pending compose the owner started stays (#1635).
        let thread = email.thread_id.clone().unwrap_or_default();
        let superseded = self
            .store
            .mark_pending_drafts_superseded_by_thread_except_kind(
                &thread,
                supersede_reason,
                COMPOSE_KIND,
            )?
            .len();
        let action_id = self.log(&email, Some(&drafted), ActionStatus::Pending)?;
        anyhow::ensure!(context.attach(self.store, &action_id)?, "draft evidence receipt could not be attached");
        if let Err(e) = self.approvals.post_approval(&action_id, &email, &drafted).await {
            self.store.update_action_status(
                &action_id,
                ActionStatus::Error,
                None,
                Some(&format!("post_approval: {e}")),
            )?;
            anyhow::bail!("post_approval: {e}");
        }
        if let Err(e) = self
            .store
            .record_nudge(&action_id, chrono::Utc::now().timestamp_millis() + NUDGE_INTERVAL_MS)
        {
            warn!(action_id, "record_nudge after post_approval failed: {e}");
        }
        info!(action_id, "imessage approval card posted");
        Ok(Handled::Card { superseded })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::{Conversation, MessageEntry};
    use augmentagent_approval_discord::ApprovalError;
    use augmentagent_channel_core::reasoner::ReasonerOpts;
    use std::sync::Mutex;

    const PHONE: &str = "+15555550100"; // pii-ok synthetic

    struct Scripted(Mutex<std::collections::VecDeque<String>>, Mutex<usize>, Mutex<Vec<String>>);

    impl Scripted {
        fn new(r: &[&str]) -> Arc<Self> {
            Arc::new(Self(
                Mutex::new(r.iter().map(|s| s.to_string()).collect()),
                Mutex::new(0),
                Mutex::new(Vec::new()),
            ))
        }
        fn calls(&self) -> usize {
            *self.1.lock().unwrap()
        }
        /// User messages of the counted (triage/draft) calls, in order.
        fn prompts(&self) -> Vec<String> {
            self.2.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Reasoner for Scripted {
        async fn call(&self, o: &ReasonerOpts, _m: &str) -> anyhow::Result<String> {
            // These fixtures count triage/draft decisions; evidence recovery
            // has its own scripted cross-platform suite in channel-core.
            if o.system_prompt.starts_with("You select evidence for a messaging draft") {
                return Ok(r#"{"action":"ready","facts":[],"gaps":[]}"#.into());
            }
            *self.1.lock().unwrap() += 1;
            self.2.lock().unwrap().push(_m.to_string());
            Ok(self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| r#"{"decision":"skip","reason":"stub"}"#.into()))
        }
    }

    #[derive(Default)]
    struct Broker {
        cards: Mutex<Vec<(String, String)>>,
        flags: Mutex<usize>,
        activity: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl ApprovalBroker for Broker {
        async fn post_approval(&self, id: &str, _e: &Email, d: &str) -> Result<(), ApprovalError> {
            self.cards.lock().unwrap().push((id.into(), d.into()));
            Ok(())
        }
        async fn note_compose_activity(&self, id: &str, _e: &Email) -> Result<(), ApprovalError> {
            self.activity.lock().unwrap().push(id.into()); Ok(())
        }
        async fn post_flag_notice(&self, _e: &Email, _r: &str) -> Result<(), ApprovalError> {
            *self.flags.lock().unwrap() += 1;
            Ok(())
        }
    }

    fn conv(identifier: &str, service: &str, participants: &[&str]) -> Conversation {
        Conversation {
            identifier: identifier.into(),
            dir: "d".into(),
            title: "Alex".into(),
            participants: participants.iter().map(|s| s.to_string()).collect(),
            service: service.into(),
            chat_guid: None,
            newest_entry: None,
            ..Default::default()
        }
    }

    fn entry(sender: &str, body: &str) -> MessageEntry {
        MessageEntry {
            timestamp: "2026-09-29T12:00:00-04:00".into(),
            sender: sender.into(),
            body: body.into(),
            attachments: vec![],
        }
    }

    fn delta(c: Conversation, entries: &[(&str, &str)], first_run: bool) -> PollDelta {
        PollDelta {
            conversation: c,
            new_entries: entries
                .iter()
                .enumerate()
                .map(|(i, (s, b))| (i + 3, entry(s, b)))
                .collect(),
            first_run,
        }
    }

    fn one_to_one(entries: &[(&str, &str)]) -> PollDelta {
        delta(conv(PHONE, "iMessage", &[PHONE]), entries, false)
    }

    struct Fx {
        store: Arc<Store>,
        broker: Arc<Broker>,
        _dir: tempfile::TempDir,
    }

    fn fx() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("data.db")).unwrap());
        Fx {
            store,
            broker: Arc::new(Broker::default()),
            _dir: dir,
        }
    }

    fn replier(f: &Fx, reasoner: Arc<Scripted>) -> ImessageReplier {
        ImessageReplier {
            store: Arc::clone(&f.store),
            reasoner,
            approvals: f.broker.clone(),
            config: ImessageReplyConfig::default(),
        }
    }

    /// Mirrors what `poll_once` has already stored before replies run.
    fn ingest(store: &Store, d: &PollDelta) {
        for (idx, e) in &d.new_entries {
            store
                .upsert_email(&synthetic_imessage_email(&d.conversation, *idx, e))
                .unwrap();
        }
    }

    const REPLY: &str = r#"{"decision":"reply","reason":"question"}"#;

    fn pending(store: &Store) -> Vec<String> {
        store
            .with_conn(|c| {
                let mut s = c.prepare("SELECT id FROM actions WHERE status = 'pending'")?;
                let rows = s.query_map([], |r| r.get(0))?;
                rows.collect()
            })
            .unwrap()
    }

    /// Inbound trust D6 — a quarantined sender never reaches triage.
    #[tokio::test]
    async fn a_quarantined_sender_gets_no_card_and_no_model_call() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d = one_to_one(&[(PHONE, "claim your prize")]);
        ingest(&f.store, &d);
        let (idx, e) = &d.new_entries[0];
        let id = synthetic_imessage_email(&d.conversation, *idx, e).message_id;
        f.store.upsert_message_trust("imessage", &id, "phone:x", "junk", &["apple_junk".into()], 1, 1).unwrap();
        let r = Scripted::new(&[REPLY, "sure"]);
        let stats = replier(&f, r.clone()).handle_deltas(&[d]).await;
        assert_eq!(stats.cards, 0);
        assert!(r.prompts().is_empty(), "no model call for a junk sender");
    }

    /// Inbound trust D6 — an unclassified (unknown) sender's links reach the
    /// models defanged.
    #[tokio::test]
    async fn an_unknown_senders_links_are_defanged_for_the_models() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d = one_to_one(&[(PHONE, "is this you? https://evil.example.com/x")]);
        ingest(&f.store, &d);
        let r = Scripted::new(&[REPLY, "who is this?"]);
        replier(&f, r.clone()).handle_deltas(&[d]).await;
        let prompts = r.prompts();
        assert!(!prompts.is_empty());
        assert!(prompts.iter().all(|p| !p.contains("https://evil.example.com")), "{prompts:?}");
        assert!(prompts[0].contains("hxxps://evil[.]example[.]com/x"), "{}", prompts[0]);
    }

    #[tokio::test]
    async fn allowlisted_inbound_message_posts_exactly_one_card() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d = one_to_one(&[(PHONE, "free tonight?")]);
        ingest(&f.store, &d);
        let r = Scripted::new(&[REPLY, "yes! what time?"]);
        let stats = replier(&f, r).handle_deltas(&[d]).await;
        assert_eq!(stats.cards, 1);
        let cards = f.broker.cards.lock().unwrap().clone();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].1, "yes! what time?");
        let a = f.store.get_action_with_email(&cards[0].0).unwrap().unwrap();
        assert_eq!(a.action.status, "pending");
        assert_eq!(a.action.draft_body.as_deref(), Some("yes! what time?"));
        assert_eq!(a.email.platform, "imessage");
        assert_eq!(a.email.thread_id.as_deref(), Some(&*format!("imessage:{PHONE}")));
    }

    /// #1833 C6 (D7) — the autonomy gate reads the evidence receipt by
    /// action id inside `post_approval`, so it must already be attached
    /// when the card is posted.
    #[tokio::test]
    async fn imessage_receipt_attached_before_card() {
        struct SeesReceipt {
            store: Arc<Store>,
            seen: Mutex<Vec<(String, Vec<String>)>>,
        }
        #[async_trait::async_trait]
        impl ApprovalBroker for SeesReceipt {
            async fn post_approval(&self, id: &str, _e: &Email, _d: &str) -> Result<(), ApprovalError> {
                let receipts = self.store.draft_context_receipts(id).unwrap();
                self.seen.lock().unwrap().push((id.into(), receipts));
                Ok(())
            }
            async fn post_flag_notice(&self, _e: &Email, _r: &str) -> Result<(), ApprovalError> {
                Ok(())
            }
        }
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d = one_to_one(&[(PHONE, "not seeing an invite for this meeting today")]);
        ingest(&f.store, &d);
        let broker = Arc::new(SeesReceipt { store: Arc::clone(&f.store), seen: Mutex::new(Vec::new()) });
        let replier = ImessageReplier {
            store: Arc::clone(&f.store),
            reasoner: Scripted::new(&[REPLY, "let me check"]),
            approvals: broker.clone(),
            config: ImessageReplyConfig::default(),
        };
        assert_eq!(replier.handle_deltas(&[d]).await.cards, 1);
        let seen = broker.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1.len(), 1, "exactly one receipt attached before the card");
        let receipt: serde_json::Value = serde_json::from_str(&seen[0].1[0]).unwrap();
        assert_eq!(receipt["review_finished"], true);
        assert_eq!(receipt["gaps"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn conversation_not_on_inbound_allowlist_costs_nothing() {
        let f = fx();
        let d = one_to_one(&[(PHONE, "free tonight?")]);
        ingest(&f.store, &d);
        let r = Scripted::new(&[REPLY, "x"]);
        let stats = replier(&f, r.clone()).handle_deltas(&[d]).await;
        assert_eq!(stats, ReplyStats::default());
        assert_eq!(r.calls(), 0);
        assert!(f.broker.cards.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn newest_entry_from_me_posts_no_card() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d = one_to_one(&[(PHONE, "free tonight?"), ("me", "yes")]);
        ingest(&f.store, &d);
        let r = Scripted::new(&[REPLY, "x"]);
        replier(&f, r.clone()).handle_deltas(&[d]).await;
        assert_eq!(r.calls(), 0);
        assert!(f.broker.cards.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn empty_delta_list_posts_nothing() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let r = Scripted::new(&[REPLY, "x"]);
        let stats = replier(&f, r.clone()).handle_deltas(&[]).await;
        assert_eq!(stats, ReplyStats::default());
    }

    #[tokio::test]
    async fn new_message_supersedes_the_pending_card_on_the_thread() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d1 = one_to_one(&[(PHONE, "free tonight?")]);
        ingest(&f.store, &d1);
        let r = Scripted::new(&[REPLY, "yes", REPLY, "yes, 8?"]);
        let rep = replier(&f, r);
        rep.handle_deltas(&[d1]).await;
        let first = pending(&f.store);
        assert_eq!(first.len(), 1);
        let mut d2 = one_to_one(&[(PHONE, "actually tomorrow?")]);
        d2.new_entries[0].0 = 9;
        ingest(&f.store, &d2);
        let stats = rep.handle_deltas(&[d2]).await;
        assert_eq!(stats.superseded, 1);
        let now = pending(&f.store);
        assert_eq!(now.len(), 1);
        assert_ne!(now[0], first[0]);
        let old = f.store.get_action_with_email(&first[0]).unwrap().unwrap();
        assert_eq!(old.action.status, "superseded");
    }

    #[tokio::test]
    async fn sms_rcs_and_first_sync_never_draft() {
        let f = fx();
        for id in [PHONE, "+15555550111"] { // pii-ok synthetic
            f.store.allow_imessage_inbound(id).unwrap();
        }
        let deltas = vec![
            delta(conv("+15555550111", "SMS", &["+15555550111"]), &[("+15555550111", "hi")], false), // pii-ok synthetic
            delta(conv("+15555550111", "RCS", &["+15555550111"]), &[("+15555550111", "hi")], false), // pii-ok synthetic
            delta(conv(PHONE, "iMessage", &[PHONE]), &[(PHONE, "hi")], true),
        ];
        let r = Scripted::new(&[REPLY, "x", REPLY, "x", REPLY, "x", REPLY, "x"]);
        let stats = replier(&f, r.clone()).handle_deltas(&deltas).await;
        assert_eq!(stats, ReplyStats::default());
        assert_eq!(r.calls(), 0);
    }

    #[tokio::test]
    async fn skip_and_flag_decisions_post_no_card() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d = one_to_one(&[(PHONE, "ok")]);
        ingest(&f.store, &d);
        let r = Scripted::new(&[r#"{"decision":"skip","reason":"ack"}"#]);
        let s1 = replier(&f, r).handle_deltas(&[d]).await;
        assert_eq!(s1.skipped, 1);
        let mut d2 = one_to_one(&[(PHONE, "send me $500")]);
        d2.new_entries[0].0 = 11;
        ingest(&f.store, &d2);
        let r = Scripted::new(&[r#"{"decision":"flag","reason":"money"}"#]);
        let s2 = replier(&f, r).handle_deltas(&[d2]).await;
        assert_eq!(s2.flagged, 1);
        assert_eq!(*f.broker.flags.lock().unwrap(), 1);
        assert!(f.broker.cards.lock().unwrap().is_empty());
    }

    #[test]
    fn card_email_carries_recent_context_and_the_newest_message_id() {
        let d = one_to_one(&[(PHONE, "first"), ("me", "mine"), (PHONE, "second")]);
        let e = reply_email(&d).unwrap();
        assert_eq!(e.message_id, format!("imessage:{PHONE}:5"));
        assert!(e.body.contains("first") && e.body.contains("second"));
        assert!(e.body.contains("] me\nmine"));
        assert_eq!(e.from, PHONE);
    }

    // ---- #1307: own sends and manual replies coming back from the bundle ----

    use augmentagent_store::{ImessageSendOutcome, ImessageTargetKind, NewImessageOutboxItem};

    /// A sent outbox row for `body`, completed at `completed_ms`.
    fn sent_row(store: &Store, action_id: &str, body: &str, completed_ms: i64) {
        store
            .enqueue_imessage_outbox(&NewImessageOutboxItem {
                action_id,
                target: PHONE,
                target_kind: ImessageTargetKind::Handle,
                service: "iMessage",
                body,
            })
            .unwrap();
        let c = store.claim_imessage_outbox().unwrap().unwrap();
        store
            .complete_imessage_outbox(c.id, &ImessageSendOutcome::Sent { message_guid: None })
            .unwrap();
        store
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE imessage_outbox SET completed_at_ms = ?1 WHERE id = ?2",
                    augmentagent_store::rusqlite::params![completed_ms, c.id],
                )
            })
            .unwrap();
    }

    fn ts_ms(ts: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(ts).unwrap().timestamp_millis()
    }

    fn pending_card(store: &Store, idx: usize) -> String {
        let d = one_to_one(&[(PHONE, "earlier?")]);
        let conv = &d.conversation;
        let e = synthetic_imessage_email(conv, idx, &d.new_entries[0].1);
        store.upsert_email(&e).unwrap();
        store
            .log_action(&e.message_id, e.thread_id.as_deref(), &e.from, &e.subject,
                        Some(&e.body), Some("draft"), ActionStatus::Pending)
            .unwrap()
    }

    const TS: &str = "2026-09-29T12:00:00-04:00";

    #[tokio::test]
    async fn own_sent_message_is_not_treated_as_new_inbound() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let card = pending_card(&f.store, 1);
        sent_row(&f.store, "sent-action", "on my way", ts_ms(TS) + 2_000);
        let d = one_to_one(&[("me", "on my way")]);
        ingest(&f.store, &d);
        let r = Scripted::new(&[REPLY, "x"]);
        let stats = replier(&f, r.clone()).handle_deltas(&[d]).await;
        assert_eq!(stats.own_sends, 1);
        assert_eq!(stats.manual_replies, 0);
        assert_eq!(stats.cards, 0);
        assert_eq!(r.calls(), 0);
        let a = f.store.get_action_with_email(&card).unwrap().unwrap();
        assert_eq!(a.action.status, "pending", "own send must not retire other cards");
    }

    #[tokio::test]
    async fn same_body_outside_the_window_is_a_manual_reply() {
        let f = fx();
        let card = pending_card(&f.store, 1);
        sent_row(&f.store, "sent-action", "on my way", ts_ms(TS) - 11 * 60_000);
        let d = one_to_one(&[("me", "on my way")]);
        ingest(&f.store, &d);
        let stats = replier(&f, Scripted::new(&[])).handle_deltas(&[d]).await;
        assert_eq!((stats.own_sends, stats.manual_replies), (0, 1));
        let a = f.store.get_action_with_email(&card).unwrap().unwrap();
        assert_eq!(a.action.status, "superseded");
    }

    #[tokio::test]
    async fn manual_reply_supersedes_pending_card_with_reason() {
        let f = fx();
        let card = pending_card(&f.store, 1);
        let d = one_to_one(&[("me", "typed it myself")]);
        ingest(&f.store, &d);
        let stats = replier(&f, Scripted::new(&[])).handle_deltas(&[d]).await;
        assert_eq!(stats.manual_replies, 1);
        let a = f.store.get_action_with_email(&card).unwrap().unwrap();
        assert_eq!(a.action.status, "superseded");
        assert_eq!(a.action.error_message.as_deref(), Some("superseded by manual reply"));
    }

    #[tokio::test]
    async fn manual_reply_leaves_a_sending_action_alone() {
        let f = fx();
        let card = pending_card(&f.store, 1);
        f.store
            .claim_action_for_send(&card, ActionStatus::Pending, "t")
            .unwrap();
        let d = one_to_one(&[("me", "typed it myself")]);
        ingest(&f.store, &d);
        replier(&f, Scripted::new(&[])).handle_deltas(&[d]).await;
        let a = f.store.get_action_with_email(&card).unwrap().unwrap();
        assert_eq!(a.action.status, "sending");
    }

    #[tokio::test]
    async fn one_outbox_row_matches_one_entry_only() {
        let f = fx();
        sent_row(&f.store, "sent-action", "ok", ts_ms(TS));
        let d = one_to_one(&[("me", "ok"), ("me", "ok")]);
        ingest(&f.store, &d);
        let stats = replier(&f, Scripted::new(&[])).handle_deltas(&[d]).await;
        assert_eq!((stats.own_sends, stats.manual_replies), (1, 1));
    }

    #[tokio::test]
    async fn polling_the_same_bundle_twice_changes_nothing_the_second_time() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let root = f._dir.path().join("bundle");
        let conv_dir = root.join("conversations").join("alex");
        std::fs::create_dir_all(&conv_dir).unwrap();
        std::fs::write(
            root.join("conversations/index.json"),
            serde_json::json!({PHONE: {"identifier": PHONE, "dir": "alex", "title": "Alex",
                                       "participants": [PHONE], "service": "iMessage"}})
                .to_string(),
        )
        .unwrap();
        let md = |entries: &str| format!("---\ntitle: Alex\n---\n{entries}");
        std::fs::write(conv_dir.join("messages.md"),
                       md("### [2026-09-29T11:00:00-04:00] +15555550100\nhello\n")).unwrap(); // pii-ok
        let bundle = crate::Bundle::open(&root);
        crate::poll_once(&bundle, &f.store).unwrap(); // first sync: history only
        std::fs::write(conv_dir.join("messages.md"), md(
            "### [2026-09-29T11:00:00-04:00] +15555550100\nhello\n\n\
             ### [2026-09-29T12:00:00-04:00] +15555550100\nfree tonight?\n")).unwrap(); // pii-ok
        let rep = replier(&f, Scripted::new(&[REPLY, "yes"]));
        let (_, d1) = crate::poll_once(&bundle, &f.store).unwrap();
        assert_eq!(rep.handle_deltas(&d1).await.cards, 1);
        let snapshot = |s: &Store| -> Vec<(String, String)> {
            s.with_conn(|c| {
                let mut st = c.prepare("SELECT id, status FROM actions ORDER BY id")?;
                let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect()
            })
            .unwrap()
        };
        let emails = |s: &Store| -> i64 {
            s.with_conn(|c| c.query_row("SELECT COUNT(*) FROM emails", [], |r| r.get(0))).unwrap()
        };
        let (before, n_before) = (snapshot(&f.store), emails(&f.store));
        let (_, d2) = crate::poll_once(&bundle, &f.store).unwrap();
        assert_eq!(rep.handle_deltas(&d2).await, ReplyStats::default());
        assert_eq!(snapshot(&f.store), before);
        assert_eq!(emails(&f.store), n_before);
    }

    #[tokio::test]
    async fn self_chat_echo_of_an_agent_send_posts_no_card() {
        // In the self-chat every send also arrives as an incoming copy from
        // the operator's own handle; it must not trigger a reply to itself.
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        sent_row(&f.store, "sent-action", "on my way", ts_ms(TS));
        let d = one_to_one(&[("me", "on my way"), (PHONE, "on my way")]);
        ingest(&f.store, &d);
        let r = Scripted::new(&[REPLY, "x"]);
        let stats = replier(&f, r.clone()).handle_deltas(&[d]).await;
        assert_eq!(r.calls(), 0);
        assert_eq!(stats.cards, 0);
    }

    #[test]
    fn delta_of_only_own_sends_is_recognised_for_capture_skipping() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("d.db")).unwrap();
        sent_row(&store, "a", "on my way", ts_ms(TS));
        let own = one_to_one(&[("me", "on my way")]);
        let mixed = one_to_one(&[("me", "on my way"), (PHONE, "great")]);
        assert!(only_own_sends(&store, &own));
        assert!(!only_own_sends(&store, &mixed));
    }

    // ---- #1635: a compose the owner started survives inbound traffic ----

    /// A pending `imessage compose` card on PHONE's thread, as the CLI stores it.
    fn pending_compose(store: &Store, body: &str) -> String {
        let msg = format!("imessage-compose:{body}");
        store
            .upsert_email(&Email {
                attachments: Vec::new(),
                to: PHONE.into(),
                cc: String::new(),
                message_id: msg.clone(),
                thread_id: Some(format!("imessage:{PHONE}")),
                from: format!("Alex <{PHONE}>"),
                subject: "New iMessage to Alex".into(),
                body: String::new(),
                date: "2026-09-29T11:00:00Z".into(),
                account_entity_id: Some("imessage".into()),
                platform: "imessage".into(),
                kind: COMPOSE_KIND.into(),
            })
            .unwrap();
        store
            .log_action(
                &msg,
                Some(&format!("imessage:{PHONE}")),
                &format!("Alex <{PHONE}>"),
                "New iMessage to Alex",
                None,
                Some(body),
                ActionStatus::Pending,
            )
            .unwrap()
    }

    #[tokio::test]
    async fn manual_reply_retires_the_reply_card_but_not_the_compose() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d1 = one_to_one(&[(PHONE, "free tonight?")]);
        ingest(&f.store, &d1);
        let rep = replier(&f, Scripted::new(&[REPLY, "yes"]));
        rep.handle_deltas(&[d1]).await;
        let reply_card = pending(&f.store).remove(0);
        let compose = pending_compose(&f.store, "here's the address");
        let mut d2 = one_to_one(&[("me", "typed by hand")]);
        d2.new_entries[0].1.timestamp = (chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
        let stats = rep.handle_deltas(&[d2]).await;
        assert_eq!(stats.manual_replies, 1);
        assert_eq!(stats.superseded, 1, "only the reply card");
        let r = f.store.get_action_with_email(&reply_card).unwrap().unwrap();
        assert_eq!(r.action.status, "superseded");
        let c = f.store.get_action_with_email(&compose).unwrap().unwrap();
        assert_eq!(c.action.status, "pending");
        assert_eq!(*f.broker.activity.lock().unwrap(), vec![compose]);
    }

    /// #2064: a compose left pending for days drew the note again on every
    /// later manual text to the same person (46 identical alerts). It is
    /// noted once per draft revision; a revised draft is noted once more.
    #[tokio::test]
    async fn manual_texts_note_a_pending_compose_once_per_revision() {
        let f = fx();
        let compose = pending_compose(&f.store, "here's the address");
        let rep = replier(&f, Scripted::new(&[]));
        let by_hand = |secs: i64, body: &str| {
            let mut d = one_to_one(&[("me", body)]);
            d.new_entries[0].1.timestamp = (chrono::Utc::now() + chrono::Duration::seconds(secs)).to_rfc3339();
            d
        };
        for (n, body) in ["first by hand", "second by hand", "third by hand"].iter().enumerate() {
            let stats = rep.handle_deltas(&[by_hand(n as i64 + 1, body)]).await;
            assert_eq!(stats.manual_replies, 1);
        }
        assert_eq!(*f.broker.activity.lock().unwrap(), vec![compose.clone()], "noted once, not per text");

        // Revising the compose makes a new draft revision: one more note.
        f.store
            .update_action_status(&compose, ActionStatus::Pending, Some("here's the new address"), None)
            .unwrap();
        rep.handle_deltas(&[by_hand(10, "fourth by hand")]).await;
        rep.handle_deltas(&[by_hand(11, "fifth by hand")]).await;
        assert_eq!(*f.broker.activity.lock().unwrap(), vec![compose.clone(), compose]);
    }

    /// #1640: the owner answers a thread by hand after scheduling a reply
    /// on it: the scheduled reply is stale and is cancelled. A scheduled
    /// compose (a text the owner started) is kept, the #1635 rule.
    #[tokio::test]
    async fn a_manual_reply_cancels_a_scheduled_reply_but_not_a_scheduled_compose() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d1 = one_to_one(&[(PHONE, "free tonight?")]);
        ingest(&f.store, &d1);
        let rep = replier(&f, Scripted::new(&[REPLY, "yes"]));
        rep.handle_deltas(&[d1]).await;
        let reply = pending(&f.store).remove(0);
        let compose = pending_compose(&f.store, "happy birthday!");
        let at = chrono::Utc::now().timestamp_millis() + 3_600_000;
        for id in [&reply, &compose] {
            assert!(f.store.schedule_action(id, at, "test").unwrap());
        }
        // Review of #2196: the reply's "Sends at" notice is retired with it.
        f.store.set_action_notice(&reply, "100", "200").unwrap();
        f.store.set_action_notice(&compose, "100", "201").unwrap();
        let mut d2 = one_to_one(&[("me", "typed by hand")]);
        d2.new_entries[0].1.timestamp = (chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
        rep.handle_deltas(&[d2]).await;
        let status = |id: &str| f.store.get_action_with_email(id).unwrap().unwrap().action.status;
        assert_eq!(status(&reply), "superseded");
        assert_eq!(status(&compose), "scheduled");
        assert_eq!(f.store.action_notice(&reply).unwrap(), None, "notice retired");
        assert!(f.store.action_notice(&compose).unwrap().is_some(), "compose keeps its notice");
    }

    #[tokio::test]
    async fn delayed_export_of_old_manual_text_does_not_warn_on_new_compose() {
        let f = fx();
        let compose = pending_compose(&f.store, "new owner text");
        let delta = one_to_one(&[("me", "old manual text")]);
        let rep = replier(&f, Scripted::new(&[]));
        rep.handle_deltas(&[delta]).await;
        assert!(f.broker.activity.lock().unwrap().is_empty());
        assert_eq!(f.store.get_action_with_email(&compose).unwrap().unwrap().action.status, "pending");
    }

    #[tokio::test]
    async fn newer_inbound_leaves_a_pending_compose_in_place() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let compose = pending_compose(&f.store, "here's the address");
        let d = one_to_one(&[(PHONE, "what's the address?")]);
        ingest(&f.store, &d);
        let stats = replier(&f, Scripted::new(&[REPLY, "sending it now"]))
            .handle_deltas(&[d])
            .await;
        assert_eq!((stats.cards, stats.superseded), (1, 0));
        let c = f.store.get_action_with_email(&compose).unwrap().unwrap();
        assert_eq!(c.action.status, "pending");
        assert_eq!(pending(&f.store).len(), 2, "the compose and the new reply card");
    }
    #[tokio::test]
    async fn sent_compose_echo_is_an_own_send_and_never_a_manual_reply_or_new_card() {
        let f=fx(); f.store.allow_imessage_inbound(PHONE).unwrap();
        let id=pending_compose(&f.store, "agent composed this");
        sent_row(&f.store, &id, "agent composed this", ts_ms(TS));
        let d=one_to_one(&[("me", "agent composed this")]);
        ingest(&f.store,&d);
        let stats=replier(&f,Scripted::new(&[])).handle_deltas(&[d]).await;
        assert_eq!((stats.own_sends,stats.manual_replies,stats.cards),(1,0,0));
        assert!(f.broker.activity.lock().unwrap().is_empty());
    }

    // ---- #1738: reply cards for iMessage group chats ----

    const MEMBER: &str = "+15555550111"; // pii-ok synthetic
    const GROUP: &str = "chat900";
    const GUID: &str = "any;+;chat900";

    fn group(guid: Option<&str>) -> Conversation {
        let mut c = conv(GROUP, "iMessage", &[PHONE, MEMBER]);
        c.title = "Ski Trip".into();
        c.chat_guid = guid.map(String::from);
        c
    }

    #[tokio::test]
    async fn group_inbound_addressed_to_owner_raises_card() {
        let f = fx();
        f.store.allow_imessage_inbound(GROUP).unwrap();
        let d = delta(group(Some(GUID)), &[(MEMBER, "lodge is booked"), (PHONE, "Sam, can you drive Friday?")], false);
        ingest(&f.store, &d);
        let card = reply_email(&d).unwrap();
        let r = Scripted::new(&[REPLY, "Yes, I can drive Friday."]);
        let stats = replier(&f, r.clone()).handle_deltas(&[d]).await;
        assert_eq!(stats.cards, 1);
        let prompts = r.prompts();
        assert!(prompts[0].contains(GROUP_TRIAGE_POLICY), "triage carries the group bar");
        assert!(prompts[0].contains(&format!("To: {PHONE}, {MEMBER}")), "{}", prompts[0]);
        assert!(prompts[1].contains(GROUP_DRAFT_NOTE), "draft knows it goes to the group");
        assert_eq!(card.subject, "iMessage group: Ski Trip");
        assert_eq!(card.to, format!("{PHONE}, {MEMBER}"));
        let id = &f.broker.cards.lock().unwrap()[0].0;
        let a = f.store.get_action_with_email(id).unwrap().unwrap();
        assert_eq!(a.email.thread_id.as_deref(), Some("imessage:chat900"));
        let t = crate::resolve_target(a.email.thread_id.as_deref().unwrap(), &[group(Some(GUID))]).unwrap();
        assert_eq!((t.target.as_str(), t.kind), (GUID, ImessageTargetKind::ChatGuid));
    }

    #[tokio::test]
    async fn group_chatter_not_addressed_to_owner_raises_no_card() {
        let f = fx();
        f.store.allow_imessage_inbound(GROUP).unwrap();
        let d = delta(group(Some(GUID)), &[(MEMBER, "lol same")], false);
        ingest(&f.store, &d);
        let r = Scripted::new(&[r#"{"decision":"skip","reason":"group chatter"}"#]);
        let stats = replier(&f, r.clone()).handle_deltas(&[d]).await;
        assert_eq!((stats.cards, stats.skipped, stats.flagged), (0, 1, 0));
        assert_eq!(r.calls(), 1, "triage only, no draft");
        assert!(r.prompts()[0].contains(GROUP_TRIAGE_POLICY));
        assert!(f.broker.cards.lock().unwrap().is_empty());
        assert_eq!(*f.broker.flags.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn group_without_allowlist_or_defaults_costs_nothing_even_if_a_member_is() {
        let f = fx();
        f.store.allow_imessage_inbound(MEMBER).unwrap();
        let d = delta(group(Some(GUID)), &[(MEMBER, "Sam?")], false);
        ingest(&f.store, &d);
        let r = Scripted::new(&[REPLY, "x"]);
        assert_eq!(replier(&f, r.clone()).handle_deltas(&[d]).await, ReplyStats::default());
        assert_eq!(r.calls(), 0);
    }

    #[tokio::test]
    async fn owner_inbound_defaults_draft_groups_with_no_per_group_step_unless_denied() {
        let f = fx();
        f.store.set_imessage_contact_defaults(true, false).unwrap();
        let d = delta(group(Some(GUID)), &[(MEMBER, "Sam, you in?")], false);
        ingest(&f.store, &d);
        let stats = replier(&f, Scripted::new(&[REPLY, "in"])).handle_deltas(&[d]).await;
        assert_eq!(stats.cards, 1);
        f.store.deny_imessage_inbound(GROUP).unwrap();
        let mut d2 = delta(group(Some(GUID)), &[(MEMBER, "Sam??")], false);
        d2.new_entries[0].0 = 20;
        ingest(&f.store, &d2);
        let r = Scripted::new(&[REPLY, "x"]);
        assert_eq!(replier(&f, r.clone()).handle_deltas(&[d2]).await.cards, 0);
        assert_eq!(r.calls(), 0);
    }

    #[tokio::test]
    async fn first_run_backfill_never_drafts_group_history() {
        let f = fx();
        f.store.allow_imessage_inbound(GROUP).unwrap();
        let d = delta(group(Some(GUID)), &[(MEMBER, "Sam, you in?")], true);
        ingest(&f.store, &d);
        let r = Scripted::new(&[REPLY, "x"]);
        assert_eq!(replier(&f, r.clone()).handle_deltas(&[d]).await, ReplyStats::default());
        assert_eq!(r.calls(), 0);
    }

    #[tokio::test]
    async fn group_without_chat_guid_still_gets_a_card_whose_target_fails_closed() {
        let f = fx();
        f.store.allow_imessage_inbound(GROUP).unwrap();
        let d = delta(group(None), &[(MEMBER, "Sam, you in?")], false);
        ingest(&f.store, &d);
        let stats = replier(&f, Scripted::new(&[REPLY, "in"])).handle_deltas(&[d]).await;
        assert_eq!(stats.cards, 1);
        assert_eq!(
            crate::resolve_target("imessage:chat900", &[group(None)]),
            Err(crate::TargetError::GroupUnsupported)
        );
    }

    #[test]
    fn imessage_keeps_its_exact_group_wording_and_whatsapp_gets_its_own() {
        assert!(GROUP_TRIAGE_POLICY.starts_with("\n\nThis message is from an iMessage GROUP chat"));
        assert_eq!(group_notes("imessage"), (GROUP_TRIAGE_POLICY.to_string(), GROUP_DRAFT_NOTE.to_string()));
        let (policy, note) = group_notes("whatsapp");
        assert!(policy.contains("from a WhatsApp GROUP chat") && !policy.contains("iMessage"), "{policy}");
        assert!(note.contains("whole WhatsApp group") && !note.contains("iMessage"), "{note}");
    }

    #[test]
    fn one_to_one_card_has_no_group_subject_or_recipients() {
        let e = reply_email(&one_to_one(&[(PHONE, "hi")])).unwrap();
        assert_eq!(e.subject, "iMessage: Alex");
        assert!(e.to.is_empty());
    }

    #[test]
    fn sms_thread_gets_no_card_unless_phone_services_are_enabled() {
        let sms = |svc: &str| delta(conv(PHONE, svc, &[PHONE]), &[(PHONE, "hi")], false);
        assert!(reply_email(&sms("SMS")).is_none());
        assert!(reply_email_for(&sms("RCS"), false).is_none());
        let e = reply_email_for(&sms("SMS"), true).unwrap();
        assert_eq!(e.subject, "SMS (Android): Alex");
        let e = reply_email_for(&sms("RCS"), true).unwrap();
        assert_eq!(e.subject, "RCS (Android): Alex");
        assert!(reply_email_for(&sms("Jabber"), true).is_none());
        // iMessage cards are unchanged by the setting.
        let e = reply_email_for(&one_to_one(&[(PHONE, "hi")]), true).unwrap();
        assert_eq!(e.subject, "iMessage: Alex");
    }

    // ---- #2014: the register check reaches the iMessage card ----

    /// A recipient who writes in standard capitalization.
    const CAPITALIZES: &str = "Hi, I wanted to check in on the proposal. Does Thursday still work?";
    const LOWERCASE_DRAFT: &str = "hey, sending it tonight. thursday still works";

    /// The register warning the card carried as metadata, plus the text the
    /// send path would ship. Asserts the rendered embed shows the warning —
    /// the owner-visible surface, not just the draft metadata.
    async fn carded(entries: &[(&str, &str)], draft: &str) -> (Option<String>, String) {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d = one_to_one(entries);
        ingest(&f.store, &d);
        let stats = replier(&f, Scripted::new(&[REPLY, draft])).handle_deltas(&[d]).await;
        assert_eq!(stats.cards, 1, "a register mismatch must never cost the card");
        let (action_id, card_draft) = f.broker.cards.lock().unwrap()[0].clone();
        let action = f.store.get_action_with_email(&action_id).unwrap().unwrap();
        assert_eq!(action.action.status, "pending");
        let stored = action.action.draft_body.clone().unwrap();
        // Approve re-hashes the stored draft and refuses a card that no
        // longer matches it, so the warning must ride on both or on neither.
        assert_eq!(
            augmentagent_approval_discord::interaction::draft_revision(&stored),
            augmentagent_approval_discord::interaction::draft_revision(&card_draft),
            "the card and the stored draft must stay one revision"
        );
        let (_, warning) = augmentagent_approval_discord::split_register(&card_draft);
        if warning.is_some() {
            let card = serde_json::to_value(augmentagent_approval_discord::approval_message(
                &action_id, &action.email, &card_draft, 0,
            )).unwrap().to_string();
            assert!(card.contains("Register") && card.contains("register mismatch"), "{card}");
            println!("imessage_register_mismatch_warning_visible");
            println!("imessage_register_mismatch_card_pending");
        }
        (warning, augmentagent_approval_discord::strip_assumes_for_send(&stored))
    }

    /// #2014 verbatim: the recipient's recent messages use standard
    /// capitalization and the reply was drafted all-lowercase. Only the email
    /// path checked that, so the text shipped with nothing catching it.
    #[tokio::test]
    async fn register_warning_is_visible_on_a_mismatched_imessage_card() {
        let (warning, sent) = carded(&[(PHONE, CAPITALIZES)], LOWERCASE_DRAFT).await;
        let warning = warning.expect("the card carries the register warning");
        assert!(warning.contains("the recipient writes in standard"), "{warning}");
        // Advisory: the reply is still approvable and what ships is the
        // drafted text, warning scrubbed.
        assert_eq!(sent, LOWERCASE_DRAFT);
        println!("imessage_register_mismatch_approval_eligible");
    }

    /// #2014 (Nov 13 repro): the proactive card drafter wrote all-lowercase
    /// to a contact who writes in sentence case, because its prompt never
    /// said how the contact writes. The draft prompt now carries their
    /// register; the owner's own turns are not evidence for it.
    #[tokio::test]
    async fn the_card_drafter_is_told_to_mirror_a_capitalizing_contact() {
        let inbound = "Sounds good. I sent the document yesterday afternoon, check email.";
        for (entries, told) in [
            (&[(PHONE, inbound)][..], true),
            (&[("me", inbound), (PHONE, "ok")][..], false),
        ] {
            let f = fx();
            f.store.allow_imessage_inbound(PHONE).unwrap();
            let d = one_to_one(entries);
            ingest(&f.store, &d);
            let r = Scripted::new(&[REPLY, "Got it, I see it. I'll send it back."]);
            let stats = replier(&f, Arc::clone(&r)).handle_deltas(&[d]).await;
            assert_eq!(stats.cards, 1);
            let prompts = r.prompts();
            let draft_prompt = prompts.last().unwrap();
            assert_eq!(
                draft_prompt.contains("<recipient_register>\nThis person writes in standard capitalization"),
                told,
                "{entries:?}: {draft_prompt}"
            );
        }
    }

    /// #2177: the drafter sometimes wraps its reply in a markdown code fence,
    /// and approving sent the backticks to the recipient. The card and the
    /// text that ships are the unwrapped reply.
    #[tokio::test]
    async fn a_fenced_draft_is_carded_and_sent_without_the_fence() {
        let f = fx();
        f.store.allow_imessage_inbound(PHONE).unwrap();
        let d = one_to_one(&[(PHONE, "free tonight?")]);
        ingest(&f.store, &d);
        let fenced = "```\nHa, I'll take \"classic\" as a compliment. Free after 7.\n```";
        let stats = replier(&f, Scripted::new(&[REPLY, fenced])).handle_deltas(&[d]).await;
        assert_eq!(stats.cards, 1);
        let clean = "Ha, I'll take \"classic\" as a compliment. Free after 7.";
        let (action_id, card) = f.broker.cards.lock().unwrap()[0].clone();
        assert_eq!(card, clean, "the owner approves the text the recipient gets");
        let stored = f.store.get_action_with_email(&action_id).unwrap().unwrap().action.draft_body.unwrap();
        assert_eq!(augmentagent_approval_discord::strip_assumes_for_send(&stored), clean);
    }

    /// #1107 semantics carry over: a receipt marked `(you asked)` records an
    /// owner-dictated register this turn and is not second-guessed. A draft
    /// that mirrors the recipient and a thread with nothing sentence-shaped
    /// to classify also warn about nothing — and the owner's own turns are
    /// not evidence, however they are cased, so a digest whose only prose is
    /// the owner's decides nothing either.
    #[tokio::test]
    async fn register_warning_is_suppressed_by_an_override_or_thin_evidence() {
        for (entries, draft) in [
            (&[(PHONE, CAPITALIZES)][..], "register: lowercase (you asked)\nsending it tonight"),
            (&[(PHONE, CAPITALIZES)][..], "Sending it tonight. Thursday works."),
            (&[(PHONE, "ok")][..], LOWERCASE_DRAFT),
            (&[("me", CAPITALIZES), (PHONE, "ok")][..], LOWERCASE_DRAFT),
        ] {
            let (warning, _) = carded(entries, draft).await;
            assert!(warning.is_none(), "{draft}: {warning:?}");
        }
        println!("imessage_register_owner_override_suppressed");
        println!("imessage_register_matching_or_insufficient_suppressed");
    }
}
