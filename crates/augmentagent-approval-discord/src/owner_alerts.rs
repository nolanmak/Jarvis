//! Prominent owner alerts bypass the serial approval carousel.
use crate::ApprovalBroker;
use augmentagent_store::{
    alert_schedule::AlertNotice,
    owner_alert_digest::AlertDayDigest,
    owner_alerts::{AlertState, OwnerAlert, Urgency},
    Store,
};
use serenity::all::{
    ButtonStyle, CreateActionRow, CreateAllowedMentions, CreateButton, CreateEmbed, CreateMessage,
    EditMessage, Embed, Nonce, UserId,
};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

fn clipped(text: &str, limit: usize) -> String {
    text.chars()
        .take(limit)
        .collect::<String>()
        .replace('@', "＠")
}

pub fn message(
    notice: &AlertNotice,
    owner: UserId,
    now: i64,
    text_status: Option<&str>,
) -> CreateMessage {
    let a = &notice.alert;
    let heading = heading(a, now);
    let subject = notice
        .details
        .as_ref()
        .map(|d| d.subject.as_str())
        .unwrap_or("Owner alert");
    let due = a
        .due_at_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|due| {
            let zone: chrono_tz::Tz = a.timezone.parse().unwrap_or(chrono_tz::UTC);
            format!(
                "{} · <t:{}:R>",
                due.with_timezone(&zone).format("%a %b %d, %H:%M %Z"),
                due.timestamp()
            )
        })
        .unwrap_or_else(|| "Unknown — confirm the deadline".into());
    let kind = notice
        .details
        .as_ref()
        .map(|d| d.deadline_kind.as_str())
        .unwrap_or("unknown");
    let mut description = format!(
        "**From:** {}\n**Action:** {}\n**Due:** {}\n**Why now:** {}\n[Open source]({})",
        clipped(&a.sender, 120),
        clipped(&a.action, 400),
        due,
        clipped(&a.reason, 400),
        a.source_url
    );
    if kind == "inferred_preparation" {
        description.push_str(
            "\nDeadline is an inferred preparation cutoff, not an explicit sender deadline.",
        );
    }
    if let Some(url) = notice
        .details
        .as_ref()
        .and_then(|d| d.meeting_url.as_deref())
        .filter(|url| url.starts_with("https://calendar.google.com/"))
    {
        description.push_str(&format!("\n[Open meeting]({url})"));
    }
    if let Some(status) = text_status.filter(|s| matches!(*s, "failed" | "unknown" | "expired")) {
        description.push_str(&format!(
            "\n**Text delivery: {status}.** Discord reminders remain active."
        ));
    }
    CreateMessage::new()
        .content(format!("<@{}> {heading}", owner.get()))
        .allowed_mentions(
            CreateAllowedMentions::new()
                .all_users(false)
                .all_roles(false)
                .everyone(false)
                .users([owner]),
        )
        .embed(
            CreateEmbed::new()
                .title(clipped(subject, 180))
                .description(description)
                .colour(if a.urgency == Urgency::Critical {
                    0xe53935
                } else {
                    0xffa000
                })
                .footer(serenity::all::CreateEmbedFooter::new(format!(
                    "Alert {} · notice {}",
                    a.id, notice.id
                ))),
        )
        .components(controls(a))
        .nonce(Nonce::String(crate::nonce::bounded_nonce(&format!("owner-alert-{}", notice.id))))
        .enforce_nonce(true)
}

fn heading(alert: &OwnerAlert, now: i64) -> String {
    if alert.state == AlertState::Resolved {
        return "✅ Done — reminders stopped".into();
    }
    if let Some(until) = alert.snoozed_until_ms.filter(|until| *until > now) {
        return format!("💤 Snoozed until <t:{}:t> — still open", until / 1000);
    }
    if alert.state == AlertState::Acknowledged {
        return "👀 Seen — still open; preparation reminders remain".into();
    }
    if alert.urgency == Urgency::Critical {
        "🚨 CRITICAL — action required".into()
    } else {
        "⚠️ Action required".into()
    }
}

fn controls(alert: &OwnerAlert) -> Vec<CreateActionRow> {
    if alert.state == AlertState::Resolved {
        return vec![];
    }
    vec![CreateActionRow::Buttons(vec![
        CreateButton::new(format!("oa:ack:{}", alert.id))
            .label("Mark as seen")
            .disabled(alert.state == AlertState::Acknowledged)
            .style(ButtonStyle::Primary),
        CreateButton::new(format!("oa:snooze:{}", alert.id))
            .label("Snooze 10 min")
            .style(ButtonStyle::Secondary),
        CreateButton::new(format!("oa:resolve:{}", alert.id))
            .label("Mark done / stop reminders")
            .style(ButtonStyle::Success),
    ])]
}

/// Preserve the source embed while refreshing status and controls without pinging again.
pub fn status_update(alert: &OwnerAlert, now: i64, embeds: &[Embed]) -> EditMessage {
    let embeds = embeds
        .iter()
        .cloned()
        .map(|mut embed| {
            // Older preparation cards included dynamic state inside the source details.
            if let Some(description) = embed.description.as_mut() {
                *description = description
                    .lines()
                    .filter(|line| *line != "Seen, still unresolved — preparation reminder."
                        && *line != "Marked seen — still open. Preparation reminders continue until you choose *Mark done / stop reminders*.")
                    .map(|line| {
                        if line.starts_with("**Text delivery:") {
                            line.trim_end_matches(" Discord reminders remain active.")
                        } else {
                            line
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            CreateEmbed::from(embed)
        })
        .collect();
    EditMessage::new()
        .embeds(embeds)
        .content(heading(alert, now))
        .allowed_mentions(
            CreateAllowedMentions::new()
                .all_users(false)
                .all_roles(false)
                .everyone(false),
        )
        .components(controls(alert))
}

/// `(channel, message)` from the card link [`crate::ApprovalBroker::post_owner_alert`] returns.
pub fn card_ids(message_url: &str) -> Option<(u64, u64)> {
    let rest = message_url.strip_prefix("https://discord.com/channels/")?;
    let mut parts = rest.split('/');
    let (_guild, channel, message) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let id = |s: &str| s.parse::<u64>().ok().filter(|v| *v > 0);
    Some((id(channel)?, id(message)?))
}

/// Owner identity must be checked by the transport before invoking this function.
pub fn control(store: &Store, custom_id: &str, now: i64) -> anyhow::Result<String> {
    let Some(rest) = custom_id.strip_prefix("oa:") else {
        anyhow::bail!("not an owner alert control")
    };
    let Some((verb, id)) = rest.split_once(':') else {
        anyhow::bail!("invalid owner alert control")
    };
    let alert = store
        .owner_alert(id)?
        .ok_or_else(|| anyhow::anyhow!("This alert no longer exists"))?;
    if alert.state == AlertState::Resolved {
        return Ok("Already resolved. No further reminders are scheduled.".into());
    }
    match verb {
        "ack" => {
            store.set_owner_alert_state(id, AlertState::Acknowledged, now)?;
            store.record_owner_alert_discord_action(id, now)?;
            store.reconcile_owner_alert_texts(now)?;
            Ok("Marked as seen — still open. Ordinary follow-ups and queued text escalation are stopped; preparation reminders remain. To stop all reminders, click Mark done / stop reminders. No reply was sent.".into())
        }
        "resolve" => {
            store.set_owner_alert_state(id, AlertState::Resolved, now)?;
            store.record_owner_alert_discord_action(id, now)?;
            store.reconcile_owner_alert_texts(now)?;
            Ok("Marked done. Future reminders and queued text escalation are cancelled.".into())
        }
        "snooze" => {
            store.snooze_owner_alert(id, now + 600_000, false, now)?;
            Ok("Snoozed for 10 minutes. This does not mark the task complete.".into())
        }
        _ => anyhow::bail!("unknown owner alert control"),
    }
}

/// Opt-in: the daily digest explains a quiet phone, so it is never on by default.
const DIGEST_FLAG: &str = "AUGMENTAGENT_ALERT_DIGEST";

fn digest_enabled() -> bool {
    matches!(std::env::var(DIGEST_FLAG).as_deref(), Ok("1" | "true"))
}

/// Counts and eligible subjects only — no bodies, senders or handles.
fn digest_text(digest: &AlertDayDigest) -> String {
    let mut text = format!(
        "{} alert{} · {} high · {} texted you.",
        digest.alerts,
        if digest.alerts == 1 { "" } else { "s" },
        digest.high,
        digest.texted
    );
    if digest.subjects.is_empty() {
        text.push_str("\nNo high alert was handled here before its text went out.");
    } else {
        text.push_str("\nHigh alerts handled here, never texted:");
        for subject in &digest.subjects {
            text.push_str(&format!("\n• {}", clipped(subject, 120)));
        }
    }
    text
}

/// The local-date key is claimed inside the store transaction before the post,
/// so a failed post is not retried: one digest per local date stays strict.
async fn post_day_digest(
    store: &Store,
    broker: &dyn ApprovalBroker,
    now: i64,
) -> anyhow::Result<bool> {
    let Some(digest) = store.claim_owner_alert_day_digest(now)? else {
        return Ok(false);
    };
    let title = format!("Owner alerts · {} ({})", digest.local_date, digest.zone);
    if let Err(error) = broker.post_digest(&title, &digest_text(&digest)).await {
        tracing::warn!(local_date=%digest.local_date,"owner alert digest delivery failed: {error}");
        return Ok(false);
    }
    Ok(true)
}

pub async fn tick(store: &Store, broker: &dyn ApprovalBroker, now: i64) -> anyhow::Result<usize> {
    let started = std::time::Instant::now();
    let mut count = 0;
    for _ in 0..20 {
        let Some(notice) =
            store.claim_owner_alert_notice(now + started.elapsed().as_millis() as i64)?
        else {
            break;
        };
        match broker.post_owner_alert(&notice).await {
            Ok(url) => {
                store.complete_owner_alert_notice(
                    notice.id,
                    Some(&url),
                    None,
                    now + started.elapsed().as_millis() as i64,
                )?;
                count += 1;
            }
            Err(error) => {
                store.complete_owner_alert_notice(
                    notice.id,
                    None,
                    Some(&error.to_string()),
                    now + started.elapsed().as_millis() as i64,
                )?;
                tracing::warn!(alert_id=%notice.alert.id,"owner alert Discord delivery failed: {error}");
            }
        }
    }
    store.enqueue_owner_alert_texts(now + started.elapsed().as_millis() as i64)?;
    if digest_enabled() {
        post_day_digest(store, broker, now + started.elapsed().as_millis() as i64).await?;
    }
    Ok(count)
}

pub async fn run(store: Arc<Store>, broker: Arc<dyn ApprovalBroker>, shutdown: CancellationToken) {
    let mut timer = tokio::time::interval(Duration::from_secs(15));
    loop {
        tokio::select! {
            _=shutdown.cancelled()=>return,
            _=timer.tick()=>{
                if let Err(error)=tick(&store,broker.as_ref(),chrono::Utc::now().timestamp_millis()).await {
                    tracing::warn!("owner alert scheduler failed: {error:#}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn card_ids_reads_the_link_post_owner_alert_returns() {
        assert_eq!(card_ids("https://discord.com/channels/@me/12/34"), Some((12, 34)));
        assert_eq!(card_ids("https://discord.com/channels/9/12/34"), Some((12, 34)));
        assert_eq!(card_ids("https://discord.com/channels/9/12"), None);
        assert_eq!(card_ids("https://discord.com/channels/9/12/34/5"), None);
        assert_eq!(card_ids("https://example.test/channels/9/12/34"), None);
        assert_eq!(card_ids("https://discord.com/channels/9/0/34"), None);
    }
    #[test]
    fn notice_nonce_fits_discord_limit_for_any_notice_id() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path().join("test.db")).unwrap();
        store.insert_owner_alert(&augmentagent_store::owner_alerts::NewOwnerAlert {
            id: "sample", sender: "s", action: "a", reason: "r", urgency: Urgency::Critical,
            source_url: "https://example.test/1", due_at_ms: None, timezone: "UTC", meeting_id: None,
            expires_at_ms: 10000, text_after_ms: 1 }, 1).unwrap();
        let mut notice = store.claim_owner_alert_notice(2).unwrap().unwrap();
        let nonce = |notice: &AlertNotice| serde_json::to_value(message(notice, UserId::new(123), 2, None)).unwrap()["nonce"].as_str().unwrap().to_string();
        notice.id = 7;
        assert_eq!(nonce(&notice), "owner-alert-7", "small ids keep their deployed nonce");
        notice.id = i64::MAX;
        let large = nonce(&notice);
        assert!(large.chars().count() <= crate::nonce::MAX_NONCE_CHARS, "{large}");
        assert_eq!(large, nonce(&notice), "a retried notice reuses its nonce");
        notice.id = i64::MAX - 1;
        assert_ne!(nonce(&notice), large);
    }

    #[test]
    fn notice_mentions_only_the_owner_and_has_distinct_controls() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path().join("test.db")).unwrap();
        store
            .insert_owner_alert(
                &augmentagent_store::owner_alerts::NewOwnerAlert {
                    id: "sample",
                    sender: "@everyone",
                    action: "Review briefing",
                    reason: "Meeting starts soon",
                    urgency: Urgency::Critical,
                    source_url: "https://example.test/1",
                    due_at_ms: None,
                    timezone: "UTC",
                    meeting_id: None,
                    expires_at_ms: 10000,
                    text_after_ms: 1,
                },
                1,
            )
            .unwrap();
        let notice = store.claim_owner_alert_notice(2).unwrap().unwrap();
        let json =
            serde_json::to_value(message(&notice, UserId::new(123), 2, Some("unknown"))).unwrap();
        assert!(json["content"]
            .as_str()
            .unwrap()
            .contains("<@123> 🚨 CRITICAL"));
        assert_eq!(
            json["allowed_mentions"]["users"],
            serde_json::json!(["123"])
        );
        assert_eq!(json["allowed_mentions"]["parse"], serde_json::json!([]));
        assert!(json["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("Unknown — confirm"));
        assert_eq!(
            json["components"][0]["components"][0]["custom_id"],
            "oa:ack:sample"
        );
        assert_eq!(
            json["components"][0]["components"][0]["label"],
            "Mark as seen"
        );
        assert_eq!(
            json["components"][0]["components"][2]["label"],
            "Mark done / stop reminders"
        );
        let response = control(&store, "oa:ack:sample", 3).unwrap();
        assert!(response.contains("still open"));
        assert!(response.contains("Mark done / stop reminders"));
        let embeds: Vec<Embed> = serde_json::from_value(json["embeds"].clone()).unwrap();
        let seen = serde_json::to_value(status_update(
            &store.owner_alert("sample").unwrap().unwrap(),
            3,
            &embeds,
        ))
        .unwrap();
        assert!(seen["content"]
            .as_str()
            .unwrap()
            .contains("Seen — still open"));
        assert_eq!(seen["components"][0]["components"][0]["disabled"], true);
        assert_eq!(
            seen["components"][0]["components"][2]["custom_id"],
            "oa:resolve:sample"
        );
        assert_eq!(seen["allowed_mentions"]["parse"], serde_json::json!([]));
        assert_eq!(seen["embeds"][0]["title"], json["embeds"][0]["title"]);
        assert!(seen["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("Open source"));
        assert_eq!(
            store.owner_alert("sample").unwrap().unwrap().state,
            AlertState::Acknowledged
        );
        control(&store, "oa:snooze:sample", 4).unwrap_err(); // beyond expiry
        control(&store, "oa:resolve:sample", 5).unwrap();
        let mut old_embeds = embeds.clone();
        old_embeds[0]
            .description
            .as_mut()
            .unwrap()
            .push_str("\nSeen, still unresolved — preparation reminder.\nMarked seen — still open. Preparation reminders continue until you choose *Mark done / stop reminders*.");
        let done = serde_json::to_value(status_update(
            &store.owner_alert("sample").unwrap().unwrap(),
            5,
            &old_embeds,
        ))
        .unwrap();
        assert_eq!(done["content"], "✅ Done — reminders stopped");
        assert_eq!(done["components"], serde_json::json!([]));
        assert!(!done["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("still unresolved"));
        assert!(!done["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("reminders remain active"));
        assert!(!done["embeds"][0]["description"].as_str().unwrap().contains("Preparation reminders continue"));
        assert!(control(&store, "oa:ack:sample", 6)
            .unwrap()
            .contains("Already resolved"));
    }
    #[test]
    fn controls_name_outcomes_and_keep_their_custom_ids() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path().join("test.db")).unwrap();
        store
            .insert_owner_alert(
                &augmentagent_store::owner_alerts::NewOwnerAlert {
                    id: "sample",
                    sender: "Colleague",
                    action: "Review briefing",
                    reason: "Meeting starts soon",
                    urgency: Urgency::High,
                    source_url: "https://example.test/1",
                    due_at_ms: None,
                    timezone: "UTC",
                    meeting_id: None,
                    expires_at_ms: 10000,
                    text_after_ms: 1,
                },
                1,
            )
            .unwrap();
        let notice = store.claim_owner_alert_notice(2).unwrap().unwrap();
        let json = serde_json::to_value(message(&notice, UserId::new(123), 2, None)).unwrap();
        let buttons = json["components"][0]["components"].as_array().unwrap();
        let rendered: Vec<(&str, &str)> = buttons
            .iter()
            .map(|b| {
                (
                    b["label"].as_str().unwrap(),
                    b["custom_id"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            rendered,
            vec![
                ("Mark as seen", "oa:ack:sample"),
                ("Snooze 10 min", "oa:snooze:sample"),
                ("Mark done / stop reminders", "oa:resolve:sample"),
            ]
        );
        store
            .set_owner_alert_state("sample", AlertState::Acknowledged, 3)
            .unwrap();
        let notice = AlertNotice {
            alert: store.owner_alert("sample").unwrap().unwrap(),
            ..notice
        };
        let json = serde_json::to_value(message(&notice, UserId::new(123), 4, None)).unwrap();
        let heading = json["content"].as_str().unwrap();
        assert!(heading.contains("still open") && heading.contains("preparation reminders remain"), "{heading}");
        assert_eq!(json["components"][0]["components"][2]["label"], "Mark done / stop reminders");
    }
    #[test]
    fn persisted_state_strings_are_stable() {
        assert_eq!(AlertState::Acknowledged.as_str(), "acknowledged");
        assert_eq!(AlertState::Resolved.as_str(), "resolved");
        assert_eq!(AlertState::Open.as_str(), "open");
    }
    #[tokio::test]
    async fn seen_keeps_preparation_reminders_but_done_stops_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let now = 10_000_000;
        store
            .insert_owner_alert(
                &augmentagent_store::owner_alerts::NewOwnerAlert {
                    id: "prep",
                    sender: "Colleague",
                    action: "Prepare recommendation",
                    reason: "Meeting soon",
                    source_url: "https://example.test/1",
                    urgency: Urgency::High,
                    due_at_ms: Some(now + 3_600_000),
                    timezone: "UTC",
                    meeting_id: None,
                    expires_at_ms: now + 3_600_000,
                    text_after_ms: now + 600_000,
                },
                now,
            )
            .unwrap();
        store
            .attach_owner_alert_details(
                "prep",
                &augmentagent_store::alert_schedule::AlertDetails {
                    message_id: "prep-mail".into(),
                    thread_id: None,
                    account_id: None,
                    subject: "Quarterly review".into(),
                    evidence: "Agenda attached".into(),
                    deadline_kind: "inferred_preparation".into(),
                    meeting_start_ms: Some(now + 3_600_000),
                    meeting_url: None,
                    reply_resolves: false,
                },
                now,
            )
            .unwrap();
        let broker = AlertBroker {
            fail: false,
            posts: 0.into(),
        };
        assert_eq!(tick(&store, &broker, now).await.unwrap(), 1);
        let seen = control(&store, "oa:ack:prep", now + 1000).unwrap();
        assert!(seen.contains("still open"), "{seen}");
        assert!(seen.contains("Mark done / stop reminders"), "{seen}");
        assert_eq!(
            store.owner_alert("prep").unwrap().unwrap().state,
            AlertState::Acknowledged
        );
        assert!(store
            .owner_alerts_due_for_text(now + 2000)
            .unwrap()
            .is_empty());
        // Preparation reminders survive "Mark as seen".
        assert_eq!(
            tick(&store, &broker, now + 2_700_000).await.unwrap(),
            1,
            "preparation reminder must still fire after the alert is marked seen"
        );
        let done = control(&store, "oa:resolve:prep", now + 2_700_001).unwrap();
        assert!(done.starts_with("Marked done"), "{done}");
        assert_eq!(tick(&store, &broker, now + 3_300_000).await.unwrap(), 0);
        assert!(control(&store, "oa:ack:prep", now + 3_300_001)
            .unwrap()
            .contains("Already resolved"));
        assert_eq!(
            store.owner_alert("prep").unwrap().unwrap().state,
            AlertState::Resolved
        );
    }
    /// The opt-in is process-global, so digest tests take this lock and leave
    /// the flag unset.
    struct DigestOptIn {
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl DigestOptIn {
        fn disabled() -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            std::env::remove_var(DIGEST_FLAG);
            Self { _lock: lock }
        }
        fn enable(&self) {
            std::env::set_var(DIGEST_FLAG, "1");
        }
    }
    impl Drop for DigestOptIn {
        fn drop(&mut self) {
            std::env::remove_var(DIGEST_FLAG);
        }
    }

    struct DigestBroker {
        fail: bool,
        digests: std::sync::Mutex<Vec<(String, String)>>,
    }
    impl DigestBroker {
        fn new(fail: bool) -> Self {
            Self {
                fail,
                digests: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn posts(&self) -> Vec<(String, String)> {
            self.digests.lock().unwrap().clone()
        }
    }
    #[async_trait::async_trait]
    impl ApprovalBroker for DigestBroker {
        async fn post_approval(
            &self,
            _: &str,
            _: &augmentagent_store::Email,
            _: &str,
        ) -> Result<(), crate::ApprovalError> {
            panic!("the digest must bypass the approval carousel")
        }
        async fn post_flag_notice(
            &self,
            _: &augmentagent_store::Email,
            _: &str,
        ) -> Result<(), crate::ApprovalError> {
            panic!("the digest posts through post_digest")
        }
        async fn post_digest(&self, title: &str, body: &str) -> Result<(), crate::ApprovalError> {
            self.digests
                .lock()
                .unwrap()
                .push((title.into(), body.into()));
            if self.fail {
                Err(crate::ApprovalError::NotReady)
            } else {
                Ok(())
            }
        }
        async fn post_owner_alert(&self, _: &AlertNotice) -> Result<String, crate::ApprovalError> {
            panic!("handled alerts must not produce ordinary owner-alert posts")
        }
    }

    fn ms(at: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .timestamp_millis()
    }

    fn seed_alert(
        store: &Store,
        id: &str,
        urgency: Urgency,
        created: i64,
        text_after: i64,
        meeting: Option<&str>,
    ) {
        store
            .insert_owner_alert(
                &augmentagent_store::owner_alerts::NewOwnerAlert {
                    id,
                    source_url: "https://example.test/alert",
                    sender: "sender-handle",
                    action: "private-action-marker",
                    reason: "private-reason-marker",
                    urgency,
                    due_at_ms: None,
                    timezone: "America/New_York",
                    meeting_id: meeting,
                    expires_at_ms: ms("2026-12-01T00:00:00Z"),
                    text_after_ms: text_after,
                },
                created,
            )
            .unwrap();
        store
            .attach_owner_alert_details(
                id,
                &augmentagent_store::alert_schedule::AlertDetails {
                    message_id: format!("{id}-message"),
                    thread_id: None,
                    account_id: None,
                    subject: format!("{id} subject"),
                    evidence: "private-body-marker".into(),
                    deadline_kind: "explicit".into(),
                    meeting_start_ms: None,
                    meeting_url: None,
                    reply_resolves: false,
                },
                created,
            )
            .unwrap();
    }

    /// An alert becomes digest-eligible by being posted on Discord and
    /// acknowledged there, without ever reaching the phone.
    fn post_on_discord(store: &Store, id: &str, at: i64) {
        let notice = store.claim_owner_alert_notice(at).unwrap().unwrap();
        assert_eq!(notice.alert.id, id);
        store
            .complete_owner_alert_notice(notice.id, Some("https://example.test/posted"), None, at)
            .unwrap();
    }

    #[tokio::test]
    async fn digest_posts_once_per_local_date_across_a_reopened_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let opt_in = DigestOptIn::disabled();
        opt_in.enable();
        let yesterday = ms("2026-11-18T15:00:00Z"); // 10:00 America/New_York
        let morning = ms("2026-11-19T14:00:00Z"); // 09:00 America/New_York
        let store = Store::open(&path).unwrap();
        seed_alert(&store, "handled", Urgency::High, yesterday, morning, None);
        post_on_discord(&store, "handled", yesterday + 10);
        control(&store, "oa:ack:handled", yesterday + 11).unwrap();
        seed_alert(&store, "texted", Urgency::High, yesterday + 20, yesterday + 21, None);
        post_on_discord(&store, "texted", yesterday + 30);
        store
            .configure_owner_alert_texts(Some("+15555550123"), true)
            .unwrap();
        store.enqueue_owner_alert_texts(yesterday + 40).unwrap();
        store.claim_owner_alert_text(yesterday + 50).unwrap().unwrap();
        control(&store, "oa:ack:texted", yesterday + 60).unwrap();
        seed_alert(
            &store,
            "older",
            Urgency::Routine,
            ms("2026-11-17T15:00:00Z"),
            morning,
            None,
        );
        seed_alert(&store, "today", Urgency::Routine, morning, morning, None);

        let broker = DigestBroker::new(false);
        tick(&store, &broker, morning).await.unwrap();
        let posts = broker.posts();
        assert_eq!(posts.len(), 1, "{posts:?}");
        let (title, body) = &posts[0];
        assert!(
            title.contains("2026-11-18") && title.contains("America/New_York"),
            "{title}"
        );
        assert!(
            body.contains("2 alerts · 2 high · 1 texted"),
            "only the preceding local date counts: {body}"
        );
        assert!(body.contains("• handled subject"), "{body}");
        for leaked in [
            "texted subject",
            "older subject",
            "today subject",
            "private-action-marker",
            "private-body-marker",
            "private-reason-marker",
            "sender-handle",
            "+1555",
        ] {
            assert!(!body.contains(leaked), "digest leaked {leaked}: {body}");
        }

        drop(store);
        let reopened = Store::open(&path).unwrap();
        tick(&reopened, &broker, morning + 60_000).await.unwrap();
        assert_eq!(
            broker.posts().len(),
            1,
            "a claimed local date must not post again after a restart"
        );
    }

    #[tokio::test]
    async fn digest_needs_the_opt_in_and_claims_the_date_before_posting() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let yesterday = ms("2026-11-18T15:00:00Z");
        let morning = ms("2026-11-19T14:00:00Z");
        seed_alert(&store, "handled", Urgency::High, yesterday, morning, None);
        post_on_discord(&store, "handled", yesterday + 10);
        control(&store, "oa:ack:handled", yesterday + 11).unwrap();

        let opt_in = DigestOptIn::disabled();
        let broker = DigestBroker::new(false);
        tick(&store, &broker, morning).await.unwrap();
        assert!(broker.posts().is_empty(), "the opt-in is off");

        opt_in.enable();
        let failing = DigestBroker::new(true);
        tick(&store, &failing, morning + 1_000).await.unwrap();
        assert_eq!(failing.posts().len(), 1, "the disabled tick claimed nothing");
        tick(&store, &broker, morning + 60_000).await.unwrap();
        assert!(
            broker.posts().is_empty(),
            "the key is claimed before the post, so a failed post is not retried"
        );
    }

    /// Reconciliation resolves an alert on its own, after the Discord post and
    /// without the owner touching it there: that is not "handled here".
    #[tokio::test]
    async fn digest_lists_only_alerts_the_owner_handled_on_discord() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let opt_in = DigestOptIn::disabled();
        opt_in.enable();
        let yesterday = ms("2026-11-18T15:00:00Z");
        let morning = ms("2026-11-19T14:00:00Z");
        seed_alert(&store, "reconciled", Urgency::High, yesterday, morning, Some("m1"));
        seed_alert(&store, "pressed", Urgency::High, yesterday + 1, morning, None);
        post_on_discord(&store, "reconciled", yesterday + 10);
        post_on_discord(&store, "pressed", yesterday + 20);
        store.cancel_owner_alert_meeting("m1", yesterday + 30).unwrap();
        control(&store, "oa:ack:pressed", yesterday + 40).unwrap();

        let broker = DigestBroker::new(false);
        tick(&store, &broker, morning).await.unwrap();
        let body = broker.posts().remove(0).1;
        assert!(body.contains("• pressed subject"), "{body}");
        assert!(
            !body.contains("reconciled subject"),
            "an alert resolved away from Discord was not handled here: {body}"
        );
    }

    #[tokio::test]
    async fn digest_derives_the_prior_date_from_local_time_not_a_fixed_day() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let opt_in = DigestOptIn::disabled();
        opt_in.enable();
        // America/New_York fell back on 2026-11-01: that local date is 25 hours long.
        seed_alert(
            &store,
            "edt",
            Urgency::Routine,
            ms("2026-11-01T05:30:00Z"),
            ms("2026-12-01T00:00:00Z"),
            None,
        );
        seed_alert(
            &store,
            "est",
            Urgency::Routine,
            ms("2026-11-02T04:30:00Z"),
            ms("2026-12-01T00:00:00Z"),
            None,
        );

        let broker = DigestBroker::new(false);
        tick(&store, &broker, ms("2026-11-02T20:00:00Z")).await.unwrap();
        assert!(broker.posts().is_empty(), "15:00 local is not the morning");
        tick(&store, &broker, ms("2026-11-02T14:00:00Z")).await.unwrap();
        let posts = broker.posts();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].0.contains("2026-11-01"), "{}", posts[0].0);
        assert!(
            posts[0].1.contains("2 alerts · 0 high · 0 texted"),
            "both ends of a 25-hour local date count: {}",
            posts[0].1
        );
    }

    struct AlertBroker {
        fail: bool,
        posts: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl ApprovalBroker for AlertBroker {
        async fn post_approval(
            &self,
            _: &str,
            _: &augmentagent_store::Email,
            _: &str,
        ) -> Result<(), crate::ApprovalError> {
            panic!("alert must bypass approval carousel")
        }
        async fn post_flag_notice(
            &self,
            _: &augmentagent_store::Email,
            _: &str,
        ) -> Result<(), crate::ApprovalError> {
            panic!("alert must bypass digest")
        }
        async fn post_owner_alert(&self, _: &AlertNotice) -> Result<String, crate::ApprovalError> {
            self.posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail {
                Err(crate::ApprovalError::NotReady)
            } else {
                Ok("https://discord.com/channels/1/2/3".into())
            }
        }
    }
    #[tokio::test]
    async fn direct_scheduler_retries_failure_and_controls_persist_without_approval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let store = Store::open(&path).unwrap();
        let now = 10_000_000;
        let unrelated = augmentagent_store::Email {
            message_id: "ordinary".into(),
            thread_id: Some("ordinary-thread".into()),
            from: "colleague@example.test".into(),
            to: String::new(),
            cc: String::new(),
            subject: "Lunch".into(),
            body: "Lunch tomorrow?".into(),
            date: String::new(),
            attachments: vec![],
            account_entity_id: Some("account".into()),
            platform: "gmail".into(),
            kind: "dm".into(),
        };
        store.upsert_email(&unrelated).unwrap();
        let action = store
            .log_action(
                &unrelated.message_id,
                unrelated.thread_id.as_deref(),
                &unrelated.from,
                &unrelated.subject,
                Some(&unrelated.body),
                Some("Sure"),
                augmentagent_store::ActionStatus::Pending,
            )
            .unwrap();
        store
            .record_nudge(&action, chrono::Utc::now().timestamp_millis() + 21_600_000)
            .unwrap();
        assert!(store.find_active_nudge().unwrap().is_some());
        store
            .insert_owner_alert(
                &augmentagent_store::owner_alerts::NewOwnerAlert {
                    id: "test",
                    sender: "Colleague",
                    action: "Prepare recommendation",
                    reason: "Meeting soon",
                    source_url: "https://example.test/1",
                    urgency: Urgency::High,
                    due_at_ms: Some(now + 3_600_000),
                    timezone: "America/New_York",
                    meeting_id: None,
                    expires_at_ms: now + 3_600_000,
                    text_after_ms: now + 600_000,
                },
                now,
            )
            .unwrap();
        let failed = AlertBroker {
            fail: true,
            posts: 0.into(),
        };
        assert_eq!(tick(&store, &failed, now).await.unwrap(), 0);
        assert_eq!(
            store.owner_alerts_due_for_text(now + 1000).unwrap().len(),
            1
        );
        store
            .with_conn(|c| {
                c.execute(
                    "UPDATE owner_alerts SET urgency='critical' WHERE id='test'",
                    [],
                )
            })
            .unwrap();
        let good = AlertBroker {
            fail: false,
            posts: 0.into(),
        };
        assert_eq!(tick(&store, &good, now + 61_000).await.unwrap(), 1);
        control(&store, "oa:snooze:test", now + 61_001).unwrap();
        let snoozed = serde_json::to_value(status_update(
            &store.owner_alert("test").unwrap().unwrap(),
            now + 61_001,
            &[],
        ))
        .unwrap();
        assert!(snoozed["content"]
            .as_str()
            .unwrap()
            .contains("Snoozed until"));
        assert_eq!(
            snoozed["components"][0]["components"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        drop(store);
        let store = Store::open(path).unwrap();
        assert_eq!(tick(&store, &good, now + 650_000).await.unwrap(), 0);
        assert_eq!(tick(&store, &good, now + 661_002).await.unwrap(), 1);
        control(&store, "oa:ack:test", now + 661_003).unwrap();
        assert!(store
            .owner_alerts_due_for_text(now + 661_004)
            .unwrap()
            .is_empty());
        assert!(control(&store, "oa:snooze:test", now + 3_500_000).is_err());
        control(&store, "oa:resolve:test", now + 700_000).unwrap();
        assert_eq!(tick(&store, &good, now + 800_000).await.unwrap(), 0);
        assert!(control(&store, "oa:ack:test", now + 800_001)
            .unwrap()
            .contains("Already resolved"));
    }

    #[derive(Default)]
    struct CapturingBroker(std::sync::Mutex<Vec<AlertNotice>>);
    impl CapturingBroker {
        fn notices(&self) -> Vec<AlertNotice> {
            self.0.lock().unwrap().clone()
        }
    }
    #[async_trait::async_trait]
    impl ApprovalBroker for CapturingBroker {
        async fn post_approval(
            &self,
            _: &str,
            _: &augmentagent_store::Email,
            _: &str,
        ) -> Result<(), crate::ApprovalError> {
            panic!("a critical alert must bypass the approval carousel")
        }
        async fn post_flag_notice(
            &self,
            _: &augmentagent_store::Email,
            _: &str,
        ) -> Result<(), crate::ApprovalError> {
            panic!("a critical alert must bypass the flag digest")
        }
        async fn post_owner_alert(
            &self,
            notice: &AlertNotice,
        ) -> Result<String, crate::ApprovalError> {
            self.0.lock().unwrap().push(notice.clone());
            Ok("https://discord.com/channels/1/2/3".into())
        }
    }

    /// Offline acceptance check for the posted critical-alert format: a
    /// previous-day email needing preparation for a next-morning meeting. The
    /// live owner phone-visibility check is a separate manual follow-up
    /// recorded in `docs/OWNER_ALERTS.md`.
    #[tokio::test]
    async fn posted_critical_alert_states_action_deadline_in_owner_timezone_and_controls() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let arrived = ms("2026-11-18T15:00:00Z"); // 10:00 the previous morning
        let meeting = ms("2026-11-19T14:00:00Z"); // 09:00 the next morning
        store
            .insert_owner_alert(
                &augmentagent_store::owner_alerts::NewOwnerAlert {
                    id: "gmail:prep",
                    sender: "Colleague <colleague@example.test>",
                    action: "Review the attached brief and send three talking points",
                    reason: "The sender asked for input before tomorrow's review",
                    urgency: Urgency::Critical,
                    source_url: "https://mail.google.com/mail/u/0/#all/prep-thread",
                    due_at_ms: Some(meeting),
                    timezone: "America/New_York",
                    meeting_id: Some("m1"),
                    expires_at_ms: meeting,
                    text_after_ms: arrived + 600_000,
                },
                arrived,
            )
            .unwrap();
        store
            .attach_owner_alert_details(
                "gmail:prep",
                &augmentagent_store::alert_schedule::AlertDetails {
                    message_id: "prep-message".into(),
                    thread_id: Some("prep-thread".into()),
                    account_id: Some("account".into()),
                    subject: "Quarterly review prep".into(),
                    evidence: "can you pull together talking points".into(),
                    deadline_kind: "inferred_preparation".into(),
                    meeting_start_ms: Some(meeting),
                    meeting_url: Some("https://calendar.google.com/calendar/event?eid=m1".into()),
                    reply_resolves: false,
                },
                arrived,
            )
            .unwrap();

        // One evaluation cycle after arrival, with no approval card involved.
        let broker = CapturingBroker::default();
        assert_eq!(tick(&store, &broker, arrived + 15_000).await.unwrap(), 1);
        let notices = broker.notices();
        assert_eq!(notices.len(), 1);
        let json = serde_json::to_value(message(
            &notices[0],
            UserId::new(42),
            arrived + 15_000,
            None,
        ))
        .unwrap();

        assert_eq!(json["content"], "<@42> 🚨 CRITICAL — action required");
        assert_eq!(json["allowed_mentions"]["users"], serde_json::json!(["42"]));
        assert_eq!(json["allowed_mentions"]["parse"], serde_json::json!([]));
        assert_eq!(json["embeds"][0]["title"], "Quarterly review prep");
        let description = json["embeds"][0]["description"].as_str().unwrap();
        for expected in [
            "**Action:** Review the attached brief and send three talking points",
            "**Due:** Thu Nov 19, 09:00 EST",
            &format!("<t:{}:R>", meeting / 1000),
            "**Why now:** The sender asked for input before tomorrow's review",
            "Deadline is an inferred preparation cutoff",
            "[Open source](https://mail.google.com/mail/u/0/#all/prep-thread)",
            "[Open meeting](https://calendar.google.com/calendar/event?eid=m1)",
        ] {
            assert!(description.contains(expected), "missing {expected}: {description}");
        }
        assert!(description.contains("Colleague"), "{description}");
        assert!(
            !description.contains("colleague@example.test"),
            "the sender must not render as a live mention: {description}"
        );
        let buttons: Vec<(&str, &str)> = json["components"][0]["components"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                (
                    b["label"].as_str().unwrap(),
                    b["custom_id"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            buttons,
            vec![
                ("Mark as seen", "oa:ack:gmail:prep"),
                ("Snooze 10 min", "oa:snooze:gmail:prep"),
                ("Mark done / stop reminders", "oa:resolve:gmail:prep"),
            ]
        );
    }
}
