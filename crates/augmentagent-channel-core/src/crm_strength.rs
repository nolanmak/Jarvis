use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use augmentagent_store::{CrmStrengthRow, Store, NEVER_HEARD_DAYS};
use augmentagent_wiki::crm_contacts::Strength;
use augmentagent_wiki::{IdentityIndex, WikiLayout};
use serde::Serialize;
use tracing::{info, warn};
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

const W_VOLUME: f64 = 40.0;
const W_RECENCY: f64 = 25.0;
const W_BALANCE: f64 = 15.0;
const W_CHANNELS: f64 = 10.0;
const W_GROUPS: f64 = 10.0;
const VOLUME_FULL: f64 = 500.0;
const RECENCY_HALF_LIFE_DAYS: f64 = 90.0;
const CHANNELS_FULL: f64 = 3.0;
const GROUPS_FULL: f64 = 5.0;

#[derive(Debug, Clone)]
pub struct ScoreRunOpts {
    pub apply: bool,
    pub window_days: i64,
}

impl Default for ScoreRunOpts {
    fn default() -> Self {
        Self {
            apply: false,
            window_days: 365,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tally {
    pub dm_in: i64,
    pub dm_out: i64,
    pub email: i64,
    pub group_msgs: i64,
    pub shared_groups: i64,
    pub channels: Vec<String>,
    /// Days since their newest 1:1 message, over all time;
    /// [`NEVER_HEARD_DAYS`] when the index holds nothing from them.
    pub days_since_their_last: i64,
    /// Days the owner has owed a reply; 0 when the owner answered last.
    pub unanswered_days: i64,
}

/// An empty tally is a person nothing is known about, not one heard from
/// today: `days_since_their_last` starts at [`NEVER_HEARD_DAYS`].
impl Default for Tally {
    fn default() -> Self {
        Self {
            dm_in: 0,
            dm_out: 0,
            email: 0,
            group_msgs: 0,
            shared_groups: 0,
            channels: Vec::new(),
            days_since_their_last: NEVER_HEARD_DAYS,
            unanswered_days: 0,
        }
    }
}

impl Tally {
    pub fn msgs_365d(&self) -> i64 {
        self.dm_in + self.dm_out + self.email + self.group_msgs
    }

    /// DM balance 0-1 (a monologue scores 0); `None` without DMs.
    pub fn responsiveness(&self) -> Option<f64> {
        let hi = self.dm_in.max(self.dm_out);
        (hi > 0).then(|| self.dm_in.min(self.dm_out) as f64 / hi as f64)
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// The D2 formula: volume, recency, DM balance, channel breadth and shared
/// groups, each capped at its weight.
pub fn score(t: &Tally) -> f64 {
    let direct = (t.dm_in + t.dm_out + t.email) as f64;
    let volume = W_VOLUME * ((1.0 + direct).ln() / (1.0 + VOLUME_FULL).ln()).min(1.0);
    let recency = if t.days_since_their_last >= NEVER_HEARD_DAYS {
        0.0
    } else {
        let decay = t.days_since_their_last.max(0) as f64 / RECENCY_HALF_LIFE_DAYS;
        W_RECENCY * 0.5_f64.powf(decay)
    };
    let balance = W_BALANCE * t.responsiveness().unwrap_or(0.0);
    let channels = W_CHANNELS * (t.channels.len() as f64 / CHANNELS_FULL).min(1.0);
    let groups = W_GROUPS * (t.shared_groups as f64 / GROUPS_FULL).min(1.0);
    round1((volume + recency + balance + channels + groups).clamp(0.0, 100.0))
}

/// The page's mirror of a scored tally. Never heard from leaves
/// `days_since_last` off the page: unknown, not quiet, so nothing reads them
/// as a contact gone silent 27 years ago.
pub fn snapshot(t: &Tally, today: &str) -> Strength {
    Strength {
        score: score(t).round(),
        computed: Some(today.to_string()),
        msgs_365d: Some(t.msgs_365d()),
        days_since_last: (t.days_since_their_last < NEVER_HEARD_DAYS)
            .then_some(t.days_since_their_last),
        channels: t.channels.clone(),
    }
}

fn row(person_key: &str, t: &Tally, now_ms: i64) -> CrmStrengthRow {
    CrmStrengthRow {
        person_key: person_key.to_string(),
        score: score(t),
        msgs_365d: t.msgs_365d(),
        dm: t.dm_in + t.dm_out,
        email: t.email,
        group_msgs: t.group_msgs,
        shared_groups: t.shared_groups,
        days_since_their_last: t.days_since_their_last,
        responsiveness: t.responsiveness(),
        unanswered_days: t.unanswered_days,
        channels: t.channels.clone(),
        computed_ms: now_ms,
    }
}

/// The person a row belongs to: the counterpart of the owner's own message,
/// else the sender.
const PERSON_JOIN: &str = "JOIN message_people mp ON mp.handle = \
     CASE WHEN mi.from_me = 1 THEN mi.counterpart_handle ELSE mi.sender_handle END";

/// One tally per person with any message in the index, across every platform.
pub fn tallies(
    store: &Store,
    now_ms: i64,
    window_days: i64,
) -> anyhow::Result<BTreeMap<String, Tally>> {
    let since = now_ms - window_days * DAY_MS;
    let mut out: BTreeMap<String, Tally> = BTreeMap::new();
    let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut channels: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    store.with_conn(|c| {
        let mut stmt = c.prepare(&format!(
            "SELECT mp.person_key, mi.platform, mi.conv_kind, mi.conversation_id, mi.from_me \
             FROM message_index mi {PERSON_JOIN} \
             WHERE mi.ts_ms >= ?1 AND mi.conv_kind IN ('dm', 'email', 'group', 'channel')"
        ))?;
        let mut rows = stmt.query([since])?;
        while let Some(r) = rows.next()? {
            let key: String = r.get(0)?;
            let platform: String = r.get(1)?;
            let kind: String = r.get(2)?;
            let conversation: String = r.get(3)?;
            let from_me: i64 = r.get(4)?;
            let t = out.entry(key.clone()).or_default();
            match kind.as_str() {
                "dm" if from_me == 1 => t.dm_out += 1,
                "dm" => t.dm_in += 1,
                "email" => t.email += 1,
                _ => {
                    t.group_msgs += 1;
                    groups.entry(key.clone()).or_default().insert(conversation);
                }
            }
            channels.entry(key).or_default().insert(platform);
        }
        Ok(())
    })?;

    // Recency spans all of history: a contact last heard from two years ago is
    // quiet, not unknown. Group traffic does not count as 1:1 contact.
    let last: Vec<(String, Option<i64>, Option<i64>)> = store.with_conn(|c| {
        let mut stmt = c.prepare(&format!(
            "SELECT mp.person_key, MAX(CASE WHEN mi.from_me = 0 THEN mi.ts_ms END), \
             MAX(CASE WHEN mi.from_me = 1 THEN mi.ts_ms END) \
             FROM message_index mi {PERSON_JOIN} \
             WHERE mi.conv_kind IN ('dm', 'email') GROUP BY mp.person_key"
        ))?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    })?;
    let last: BTreeMap<String, (Option<i64>, Option<i64>)> = last
        .into_iter()
        .map(|(key, theirs, mine)| (key, (theirs, mine)))
        .collect();
    // Someone last heard from before the window still needs a tally.
    for key in last.keys() {
        out.entry(key.clone()).or_default();
    }

    let days = |ms: i64| ((now_ms - ms).max(0) / DAY_MS).min(NEVER_HEARD_DAYS - 1);
    for (key, t) in out.iter_mut() {
        let (their_last, my_last) = last.get(key).copied().unwrap_or((None, None));
        t.days_since_their_last = their_last.map_or(NEVER_HEARD_DAYS, days);
        t.unanswered_days = match (their_last, my_last) {
            (Some(theirs), mine) if Some(theirs) > mine => days(theirs),
            _ => 0,
        };
        t.shared_groups = groups.get(key).map_or(0, |g| g.len()) as i64;
        t.channels = channels
            .get(key)
            .map(|c| c.iter().cloned().collect())
            .unwrap_or_default();
    }
    Ok(out)
}

/// What the run did. Slugs and counts only; printed by the CLI and appended
/// to the nightly log.
#[derive(Debug, Default, Clone, Serialize, PartialEq)]
pub struct ScoreRunReport {
    pub dry_run: bool,
    /// People scored; the rows `crm_strength` holds after an `--apply` run.
    pub scored: usize,
    pub pages_written: usize,
    pub pages_unchanged: usize,
    /// Pages left out of the view (`crm_exclude:`).
    pub excluded: usize,
}

fn excluded(page: &str) -> bool {
    let front = page
        .strip_prefix("---\n")
        .and_then(|after| after.find("\n---").map(|end| &after[..end]))
        .unwrap_or("");
    // crm_exclude marks the owner's own pages, bots and services.
    front.lines().any(|line| {
        let Some((key, value)) = line.split_once(':') else {
            return false;
        };
        key.trim() == "crm_exclude"
            && matches!(
                value.trim().split_whitespace().next(),
                Some("true" | "True" | "TRUE")
            )
    })
}

fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("md.crm-strength.tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

/// One full run: tally, score, materialize, mirror (when `opts.apply`).
pub async fn run(
    store: &Store,
    wiki_root: &Path,
    opts: &ScoreRunOpts,
    now_ms: i64,
    today: &str,
) -> anyhow::Result<ScoreRunReport> {
    let tallies = tallies(store, now_ms, opts.window_days)?;
    let index = IdentityIndex::build(&WikiLayout::new(wiki_root))?;
    let mut report = ScoreRunReport {
        dry_run: !opts.apply,
        ..Default::default()
    };
    let mut rows = Vec::new();
    let mut pages: Vec<(PathBuf, Strength)> = Vec::new();
    for page in index.pages() {
        let Some(t) = tallies.get(&page.slug) else {
            continue;
        };
        let Ok(raw) = std::fs::read_to_string(&page.path) else {
            warn!(slug = %page.slug, "crm score: page unreadable");
            continue;
        };
        if excluded(&raw) {
            report.excluded += 1;
            continue;
        }
        rows.push(row(&page.slug, t, now_ms));
        pages.push((page.path.clone(), snapshot(t, today)));
    }
    report.scored = rows.len();
    if opts.apply {
        store.replace_crm_strength(&rows)?;
        for (path, snap) in pages {
            let target = path.clone();
            let changed = augmentagent_wiki::with_page_lock(&path, move || async move {
                // Re-read under the lock: an ingest may have edited the page.
                let fresh = std::fs::read_to_string(&target)?;
                match augmentagent_wiki::strength::apply(&fresh, &snap) {
                    Some(next) => {
                        write_atomic(&target, &next)?;
                        anyhow::Ok(true)
                    }
                    None => anyhow::Ok(false),
                }
            })
            .await?;
            if changed {
                report.pages_written += 1;
            } else {
                report.pages_unchanged += 1;
            }
        }
    }
    info!(
        scored = report.scored,
        pages_written = report.pages_written,
        dry_run = report.dry_run,
        "crm score: done"
    );
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_uses_all_relationship_signals() {
        let strong = Tally {
            dm_in: 250,
            dm_out: 250,
            shared_groups: 5,
            channels: vec!["imessage".into(), "email".into(), "chat".into()],
            days_since_their_last: 0,
            ..Tally::default()
        };
        assert_eq!(score(&strong), 100.0);
        assert!(score(&Tally::default()) < score(&strong));
    }
}
