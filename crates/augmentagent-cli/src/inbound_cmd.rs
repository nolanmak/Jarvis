//! `augmentagent inbound …` — the owner surface for inbound trust (spec D15),
//! the PreToolUse hook acting agents run (D10), and the backfill / version
//! sweep (D4, D5).
//!
//! None of these are reachable from an agent preset except `inbound hook`,
//! which only answers allow/deny. (`augmentagent trust` is the separate
//! autonomy trusted-contacts command.)

use std::io::{IsTerminal, Read};

use anyhow::{bail, Context, Result};
use augmentagent_store::{rusqlite, Email, Store};
use augmentagent_trust::record::{ConversationFacts, GmailFacts};
use augmentagent_trust::{handle, Level, CLASSIFIER_VERSION};

#[derive(clap::Subcommand, Debug, Clone)]
pub enum Op {
    /// PreToolUse hook (run by acting agents): reads the hook JSON on stdin,
    /// exits 2 with a reason to deny a call carrying a low-trust link.
    Hook,
    /// Messages withheld or classified recently: metadata only, no text.
    List {
        /// junk, scam, unknown, bulk, known, trusted (default: junk and scam).
        #[arg(long)]
        level: Option<String>,
        /// Look back this many days.
        #[arg(long, default_value_t = 7)]
        days: i64,
    },
    /// Print one message in full. Owner only: needs --owner and a terminal.
    Show {
        platform: String,
        message_id: String,
        #[arg(long)]
        owner: bool,
    },
    /// Trust a sender or one message: an owner override (known or bulk).
    Release {
        platform: String,
        #[arg(long, conflicts_with = "message")]
        sender: Option<String>,
        #[arg(long)]
        message: Option<String>,
        #[arg(long, default_value = "known")]
        level: String,
        /// Gmail, message only: process it again on the next poll.
        #[arg(long)]
        reprocess: bool,
    },
    /// Quarantine a sender or one message as junk.
    Block {
        platform: String,
        #[arg(long, conflicts_with = "message")]
        sender: Option<String>,
        #[arg(long)]
        message: Option<String>,
    },
    /// Remove an override and re-classify what it covered.
    Revoke {
        platform: String,
        #[arg(long, conflicts_with = "message")]
        sender: Option<String>,
        #[arg(long)]
        message: Option<String>,
    },
    /// Classify stored iMessage and Gmail messages (D5); `--stale-only`
    /// re-classifies rows from an older classifier version (the startup sweep).
    Backfill {
        #[arg(long, default_value_t = 365)]
        days: i64,
        #[arg(long)]
        stale_only: bool,
    },
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub async fn run(store: &Store, op: Op) -> Result<()> {
    match op {
        Op::Hook => hook(store),
        Op::List { level, days } => list(store, level.as_deref(), days),
        Op::Show { platform, message_id, owner } => show(store, &platform, &message_id, owner),
        Op::Release { platform, sender, message, level, reprocess } => {
            let level = Level::parse(&level).filter(|l| matches!(l, Level::Known | Level::Bulk))
                .context("--level must be known or bulk")?;
            set_override(store, &platform, sender, message.clone(), Some(level))?;
            if reprocess {
                let Some(id) = message.filter(|_| platform == "gmail") else {
                    bail!("--reprocess applies to one Gmail --message");
                };
                store.with_conn(|c| {
                    c.execute("UPDATE emails SET agentProcessedAt = NULL, triageResult = NULL WHERE messageId = ?1", [&id])?;
                    c.execute("DELETE FROM actions WHERE messageId = ?1 AND status = 'skipped'", [&id])
                })?;
                println!("queued {id} to be processed again on the next poll (if it is still unread in Gmail)");
            }
            Ok(())
        }
        Op::Block { platform, sender, message } => set_override(store, &platform, sender, message, Some(Level::Junk)),
        Op::Revoke { platform, sender, message } => set_override(store, &platform, sender, message, None),
        Op::Backfill { days, stale_only } => {
            let n = backfill(store, days, stale_only, None)?;
            println!("classified {} gmail and {} imessage messages", n.0, n.1);
            Ok(())
        }
    }
}

/// D10 — a send/compose run by an agent refuses a body carrying a link
/// this agent session saw from a sender ranked `unknown` or lower. Run by
/// the owner from a terminal (no `AUGMENTAGENT_AGENT_SESSION`), nothing is
/// checked. This holds on every provider, including Codex, whose bridge
/// does not run the PreToolUse hook for Bash.
pub fn refuse_low_trust_links(store: &Store, text: &str) -> Result<()> {
    let Ok(session) = std::env::var("AUGMENTAGENT_AGENT_SESSION") else {
        return Ok(());
    };
    if let Some(domain) = augmentagent_trust::low_trust_link(store, &session, text) {
        bail!(
            "this message contains a link to {domain}, which came from a sender the owner does not know \
             (or one classified as junk or scam); it was not drafted. The owner can forward it themselves \
             or run `augmentagent inbound release` for that sender."
        );
    }
    Ok(())
}

/// D10 — allow (exit 0) or deny (exit 2, reason on stderr).
fn hook(store: &Store) -> Result<()> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let input: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
    let session = std::env::var("AUGMENTAGENT_AGENT_SESSION").ok();
    if let Some(reason) = augmentagent_trust::hook::decide(store, session.as_deref(), &input) {
        eprintln!("{reason}");
        std::process::exit(2);
    }
    Ok(())
}

fn list(store: &Store, level: Option<&str>, days: i64) -> Result<()> {
    let levels: Vec<String> = match level {
        Some(l) => vec![Level::parse(l).context("unknown level")?.as_str().to_string()],
        None => vec!["junk".into(), "scam".into()],
    };
    let since = now_ms() - days * 86_400_000;
    let rows: Vec<(String, String, String, String, String, i64)> = store.with_conn(|c| {
        let marks = (0..levels.len()).map(|i| format!("?{}", i + 2)).collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT platform, message_id, COALESCE(sender, ''), level, reasons, decided_at_ms FROM message_trust
             WHERE decided_at_ms >= ?1 AND level IN ({marks}) ORDER BY decided_at_ms DESC LIMIT 200"
        );
        let mut st = c.prepare(&sql)?;
        let mut params: Vec<rusqlite::types::Value> = vec![since.into()];
        params.extend(levels.iter().map(|l| rusqlite::types::Value::from(l.clone())));
        let rows = st.query_map(rusqlite::params_from_iter(params), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?;
        rows.collect()
    })?;
    if rows.is_empty() {
        println!("nothing at {} in the last {days} days", levels.join("/"));
    }
    for (platform, id, sender, level, reasons, at) in rows {
        let when = chrono::DateTime::from_timestamp_millis(at).map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
        println!("{when}  {level:<7} {platform:<8} {sender}  {id}  {reasons}");
    }
    Ok(())
}

fn show(store: &Store, platform: &str, message_id: &str, owner: bool) -> Result<()> {
    if !owner || !std::io::stdout().is_terminal() {
        bail!("trust show prints withheld text for the owner only: run it in a terminal with --owner");
    }
    let email = load_email(store, message_id)?.with_context(|| format!("no {platform} message {message_id}"))?;
    let verdict = store.message_trust(platform, message_id)?;
    println!("From: {}\nSubject: {}\nDate: {}", email.from, email.subject, email.date);
    if let Some(v) = verdict {
        println!("Trust: {} ({})", v.level, v.reasons.join(", "));
    }
    println!("\n{}", email.body);
    Ok(())
}

fn set_override(store: &Store, platform: &str, sender: Option<String>, message: Option<String>, level: Option<Level>) -> Result<()> {
    if !augmentagent_trust::classified(platform) {
        bail!("platform must be imessage or gmail");
    }
    let (kind, subject) = match (sender, message) {
        (Some(s), None) => ("sender", handle::sender_handle(platform, &s)),
        (None, Some(m)) => ("message", m),
        _ => bail!("pass exactly one of --sender or --message"),
    };
    store.set_trust_override(platform, kind, &subject, level.map(Level::as_str), "owner", now_ms())?;
    // D4 — re-classify what the override covers, now.
    let n = backfill(store, 36_500, false, Some((platform, kind, &subject)))?;
    let verb = match level { Some(l) => format!("set to {}", l.as_str()), None => "removed".into() };
    println!("override for {kind} {subject} {verb}; re-classified {} message(s)", n.0 + n.1);
    Ok(())
}

fn load_email(store: &Store, message_id: &str) -> Result<Option<Email>> {
    use augmentagent_store::rusqlite::OptionalExtension;
    Ok(store.with_conn(|c| {
        c.query_row(
            "SELECT messageId, threadId, fromEmail, COALESCE(toAddrs,''), COALESCE(ccAddrs,''), COALESCE(subject,''),
                    COALESCE(body,''), COALESCE(receivedAt,''), accountEntityId, COALESCE(platform,''), COALESCE(kind,'')
             FROM emails WHERE messageId = ?1",
            [message_id],
            row_email,
        )
        .optional()
    })?)
}

fn row_email(r: &rusqlite::Row<'_>) -> rusqlite::Result<Email> {
    Ok(Email {
        message_id: r.get(0)?,
        thread_id: r.get(1)?,
        from: r.get(2)?,
        to: r.get(3)?,
        cc: r.get(4)?,
        attachments: Vec::new(),
        subject: r.get(5)?,
        body: r.get(6)?,
        date: r.get(7)?,
        account_entity_id: r.get(8)?,
        platform: r.get(9)?,
        kind: r.get(10)?,
    })
}

/// Classify stored messages from the last `days`. `stale_only` keeps rows
/// already at the current classifier version; `only` limits to one override
/// subject `(platform, "sender" | "message", subject)`. Returns
/// `(gmail, imessage)` counts.
pub fn backfill(store: &Store, days: i64, stale_only: bool, only: Option<(&str, &str, &str)>) -> Result<(usize, usize)> {
    let since = now_ms() - days * 86_400_000;
    let rows: Vec<Email> = store.with_conn(|c| {
        let mut st = c.prepare(
            "SELECT e.messageId, e.threadId, e.fromEmail, COALESCE(e.toAddrs,''), COALESCE(e.ccAddrs,''), COALESCE(e.subject,''),
                    COALESCE(e.body,''), COALESCE(e.receivedAt,''), e.accountEntityId, e.platform, COALESCE(e.kind,'')
             FROM emails e LEFT JOIN message_trust t ON t.platform = e.platform AND t.message_id = e.messageId
             WHERE e.platform IN ('gmail','imessage') AND e.firstSeenAt >= ?1 AND COALESCE(e.kind,'') != 'compose'
               AND (?2 = 0 OR t.classifier_version IS NULL OR t.classifier_version < ?3)",
        )?;
        let rows = st.query_map(rusqlite::params![since, stale_only as i64, CLASSIFIER_VERSION], row_email)?;
        rows.collect()
    })?;
    let owners: Vec<String> = store
        .get_active_gmail_accounts()?
        .into_iter()
        .map(|a| a.email.to_ascii_lowercase())
        .collect();
    let conversations: std::collections::HashMap<String, ConversationFacts> =
        augmentagent_channel_imessage::ImessageConfig::load()
            .and_then(|cfg| augmentagent_channel_imessage::Bundle::open(&cfg.repo_dir).conversations().ok())
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.identifier.clone(), ConversationFacts { contacts: c.contacts, is_filtered: c.is_filtered }))
            .collect();
    let (mut gmail, mut imessage) = (0, 0);
    for email in rows {
        let platform = email.platform.clone();
        let signals = if platform == "gmail" {
            let facts = GmailFacts {
                automated: !augmentagent_channel_email::sigextract::is_human_sender(&email.from, &email.body),
                owner_addresses: &owners,
            };
            augmentagent_trust::record::gmail_signals(store, &email, &facts)?
        } else {
            let conv = email
                .thread_id
                .as_deref()
                .and_then(|t| t.strip_prefix("imessage:"))
                .and_then(|id| conversations.get(id))
                .cloned()
                .unwrap_or_default();
            augmentagent_trust::record::imessage_signals(store, &email, &conv)?
        };
        if let Some((p, kind, subject)) = only {
            let matches = p == platform
                && match kind {
                    "message" => email.message_id == subject,
                    _ => signals.sender == subject,
                };
            if !matches {
                continue;
            }
        }
        augmentagent_trust::record::record(store, &platform, &email.message_id, &signals)?;
        if platform == "gmail" { gmail += 1 } else { imessage += 1 }
    }
    Ok((gmail, imessage))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("t.db")).unwrap();
        (dir, s)
    }

    fn put(s: &Store, id: &str, from: &str, body: &str) {
        s.upsert_email(&Email {
            message_id: id.into(),
            thread_id: Some(format!("t-{id}")),
            from: from.into(),
            to: String::new(),
            cc: String::new(),
            attachments: vec![],
            subject: "s".into(),
            body: body.into(),
            date: "2026-11-30T10:00:00Z".into(),
            account_entity_id: Some("acc".into()),
            platform: "gmail".into(),
            kind: "dm".into(),
        })
        .unwrap();
    }

    #[test]
    fn backfill_classifies_and_the_stale_sweep_skips_current_rows() {
        let (_d, s) = store();
        put(&s, "g1", "Deals <noreply@shop.example>", "50% off");
        put(&s, "g2", "Pal <pal@x.example>", "lunch?");
        assert_eq!(backfill(&s, 30, false, None).unwrap(), (2, 0));
        assert_eq!(s.message_trust("gmail", "g1").unwrap().unwrap().level, "bulk");
        assert_eq!(backfill(&s, 30, true, None).unwrap(), (0, 0), "nothing stale");
    }

    #[test]
    fn release_block_and_revoke_reclassify_the_subject_now() {
        let (_d, s) = store();
        put(&s, "g1", "Pal <pal@x.example>", "lunch?");
        backfill(&s, 30, false, None).unwrap();
        assert_eq!(s.message_trust("gmail", "g1").unwrap().unwrap().level, "unknown");
        set_override(&s, "gmail", None, Some("g1".into()), Some(Level::Junk)).unwrap();
        assert_eq!(s.message_trust("gmail", "g1").unwrap().unwrap().level, "junk");
        set_override(&s, "gmail", Some("pal@x.example".into()), None, Some(Level::Known)).unwrap();
        assert_eq!(s.message_trust("gmail", "g1").unwrap().unwrap().level, "junk", "a message override still wins");
        set_override(&s, "gmail", None, Some("g1".into()), None).unwrap();
        assert_eq!(s.message_trust("gmail", "g1").unwrap().unwrap().level, "known", "the sender release now applies");
        assert!(set_override(&s, "whatsapp", Some("x".into()), None, Some(Level::Known)).is_err());
        assert!(set_override(&s, "gmail", None, None, Some(Level::Known)).is_err());
    }

    #[test]
    fn show_is_refused_without_owner_and_a_terminal() {
        let (_d, s) = store();
        put(&s, "g1", "a@b.example", "secret");
        assert!(show(&s, "gmail", "g1", false).is_err());
        // cargo test's stdout is not a terminal, so even --owner refuses here.
        assert!(show(&s, "gmail", "g1", true).is_err());
    }
}
