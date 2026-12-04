//! `/crm` slash command (#2798): `who`, `drifting`, `tag`, `stats` over the
//! wiki CRM, through the same reads and write rules as `augmentagent crm mcp`
//! (`augmentagent_wiki::crm_contacts`).
//!
//! Gating: only the configured owner may run it. Output may show the
//! owner-only `romantic` tag only in the owner's private surfaces — the
//! primary Jarvis query channel (and its threads) or a 1:1 DM with the bot.
//! Every other channel, including the extra conversation channels in other
//! servers, gets the shared view, and a tag edit there can neither add
//! `romantic` nor drop one it cannot see. Shared-surface replies are also
//! ephemeral, so CRM detail never lands in a team channel's history.

use std::path::Path;

use augmentagent_wiki::crm_contacts::{
    self, drifting, load_contacts, resolve, set_tags_user, stats, Audience, Contact, Resolved,
    STRONG_STRENGTH,
};
use chrono::NaiveDate;
use serenity::all::{
    CommandDataOptionValue, CommandInteraction, CommandOptionType, CreateCommand,
    CreateCommandOption,
};

const REPLY_LIMIT: usize = 1900;
const LIST_LIMIT: usize = 10;

pub(crate) fn crm_command() -> CreateCommand {
    CreateCommand::new("crm")
        .description("Look up and tag people in the wiki CRM")
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "who",
                "Show a person's CRM record",
            )
            .add_sub_option(
                CreateCommandOption::new(CommandOptionType::String, "name", "Name or page slug")
                    .required(true),
            ),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "drifting",
                "Strong contacts who have gone quiet",
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "days",
                    "Quiet for at least this many days",
                )
                .min_int_value(1),
            ),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "tag",
                "Set your tags for a person",
            )
            .add_sub_option(
                CreateCommandOption::new(CommandOptionType::String, "name", "Name or page slug")
                    .required(true),
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "tags",
                    "Comma-separated, e.g. friend, investor",
                )
                .required(true),
            ),
        )
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "stats",
            "CRM totals, strength and tags",
        ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CrmSub {
    Who(String),
    Drifting(Option<i64>),
    Tag { name: String, tags: Vec<String> },
    Stats,
}

/// Where a `/crm` reply is going, reduced to what decides the audience.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CrmSurface {
    pub is_owner: bool,
    /// A 1:1 DM with the bot (not a group DM).
    pub is_direct_message: bool,
    pub channel_id: u64,
    pub parent_id: Option<u64>,
    /// The owner's private Jarvis channel (`query_channel_id`).
    pub private_channel_id: Option<u64>,
}

/// The owner in their private channel, one of its threads, or a DM sees
/// everything; anything else is shared.
pub(crate) fn crm_audience(s: CrmSurface) -> Audience {
    let private = s.is_direct_message
        || s.private_channel_id
            .is_some_and(|p| p == s.channel_id || s.parent_id == Some(p));
    if s.is_owner && private {
        Audience::Owner
    } else {
        Audience::Shared
    }
}

pub(crate) fn parse_crm(command: &CommandInteraction) -> Option<CrmSub> {
    let sub = command.data.options.first()?;
    let CommandDataOptionValue::SubCommand(opts) = &sub.value else {
        return None;
    };
    let text = |key: &str| {
        opts.iter()
            .find(|o| o.name == key)
            .and_then(|o| match &o.value {
                CommandDataOptionValue::String(s) => Some(s.clone()),
                _ => None,
            })
    };
    match sub.name.as_str() {
        "who" => Some(CrmSub::Who(text("name")?)),
        "drifting" => Some(CrmSub::Drifting(
            opts.iter()
                .find(|o| o.name == "days")
                .and_then(|o| o.value.as_i64()),
        )),
        "tag" => Some(CrmSub::Tag {
            name: text("name")?,
            tags: split_tags(&text("tags")?),
        }),
        "stats" => Some(CrmSub::Stats),
        _ => None,
    }
}

/// Usage for the typed `/crm` form (the app has no slash-command picker).
pub const CRM_TEXT_USAGE: &str = "\
**/crm** - your contacts\n\
`/crm who <name>` - one contact\n\
`/crm drifting [days]` - strong contacts gone quiet\n\
`/crm tag <name>: <tags>` - set your tags (commas or spaces)\n\
`/crm stats` - totals";

pub const CRM_NO_WIKI: &str = "The CRM needs a wiki directory (--wiki-dir).";

/// The typed `/crm …` form: `None` when the text is not a `/crm` command,
/// `Err(usage)` when it is one that does not parse.
pub(crate) fn parse_crm_text(text: &str) -> Option<Result<CrmSub, &'static str>> {
    let text = text.trim();
    let head = text.get(..4)?;
    if !head.eq_ignore_ascii_case("/crm") {
        return None;
    }
    let rest = &text[4..];
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let rest = rest.trim();
    let (verb, arg) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let arg = arg.trim();
    let sub = match verb.to_ascii_lowercase().as_str() {
        "who" if !arg.is_empty() => Some(CrmSub::Who(arg.to_string())),
        "drifting" if arg.is_empty() => Some(CrmSub::Drifting(None)),
        "drifting" => arg.parse().ok().map(|d| CrmSub::Drifting(Some(d))),
        "stats" if arg.is_empty() => Some(CrmSub::Stats),
        "tag" => arg.split_once(':').and_then(|(name, tags)| {
            let (name, tags) = (name.trim(), split_tags(tags));
            (!name.is_empty() && !tags.is_empty()).then(|| CrmSub::Tag { name: name.to_string(), tags })
        }),
        _ => None,
    };
    Some(sub.ok_or(CRM_TEXT_USAGE))
}

/// A `/crm …` typed in the owner's app: the owner audience, and a tag edit
/// holds the same per-page lock as wiki ingest, as on Discord. `None` when
/// the text is not a `/crm` command.
pub async fn web_crm_reply(wiki_root: Option<std::path::PathBuf>, text: &str, today: NaiveDate) -> Option<String> {
    let sub = match parse_crm_text(text)? {
        Ok(sub) => sub,
        Err(usage) => return Some(usage.to_string()),
    };
    let Some(root) = wiki_root else {
        return Some(CRM_NO_WIKI.to_string());
    };
    let lock = write_target(&root, &sub);
    let run = move || async move {
        tokio::task::spawn_blocking(move || run_crm(&root, &sub, Audience::Owner, today))
            .await
            .map_err(|e| anyhow::anyhow!(e))
    };
    let out = match lock {
        Some(path) => augmentagent_wiki::with_page_lock(&path, run).await,
        None => run().await,
    };
    Some(out.unwrap_or_else(|e| format!("The CRM command failed: {e}")))
}

pub(crate) fn split_tags(raw: &str) -> Vec<String> {
    raw.split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// The page a subcommand will write, for the caller's per-page lock.
pub(crate) fn write_target(wiki_root: &Path, sub: &CrmSub) -> Option<std::path::PathBuf> {
    let CrmSub::Tag { name, .. } = sub else {
        return None;
    };
    match resolve(&load_contacts(&wiki_root.join("people")), name) {
        Resolved::One(c) => Some(c.path.clone()),
        _ => None,
    }
}

/// Run one subcommand against the wiki and render the reply.
pub(crate) fn run_crm(
    wiki_root: &Path,
    sub: &CrmSub,
    audience: Audience,
    today: NaiveDate,
) -> String {
    let people = wiki_root.join("people");
    let all = load_contacts(&people);
    let reply = match sub {
        CrmSub::Who(name) => match resolve(&all, name) {
            Resolved::One(c) => render_who(c, audience, today),
            Resolved::Many(v) => ambiguous(name, &v),
            Resolved::None => format!("No one in the CRM matches `{name}`."),
        },
        CrmSub::Drifting(days) => {
            let rows = drifting(&all, today, *days, STRONG_STRENGTH);
            if rows.is_empty() {
                "Nobody strong has gone quiet. Nice.".to_string()
            } else {
                let mut s = format!("**Drifting** ({} strong contacts gone quiet)\n", rows.len());
                for d in rows.iter().take(LIST_LIMIT) {
                    s.push_str(&format!(
                        "- **{}** - strength {:.0}, {}d quiet{}\n",
                        d.contact.name,
                        d.contact.score(),
                        d.days,
                        tag_suffix(&d.contact.visible_tags(audience))
                    ));
                }
                s
            }
        }
        CrmSub::Tag { name, tags } => match resolve(&all, name) {
            Resolved::One(c) => {
                let slug = c.slug.clone();
                match crm_contacts::update_page(&people, &slug, |src| {
                    set_tags_user(src, tags, audience)
                }) {
                    Ok(path) => {
                        let shown = std::fs::read_to_string(&path)
                            .ok()
                            .and_then(|src| crm_contacts::parse_contact(&path, &src))
                            .map(|c| c.visible_tags(audience))
                            .unwrap_or_default();
                        format!(
                            "Tagged **{}**: {}",
                            c.name,
                            if shown.is_empty() {
                                "(none)".into()
                            } else {
                                shown.join(", ")
                            }
                        )
                    }
                    Err(e) => format!("Could not tag {}: {e}", c.name),
                }
            }
            Resolved::Many(v) => ambiguous(name, &v),
            Resolved::None => format!("No one in the CRM matches `{name}`."),
        },
        CrmSub::Stats => format!(
            "**CRM stats**\n{}",
            stats(&all, today, audience).render_table()
        ),
    };
    truncate(reply)
}

fn render_who(c: &Contact, audience: Audience, today: NaiveDate) -> String {
    let mut s = format!("**{}** (`people/{}.md`)\n", c.name, c.slug);
    let tags = c.visible_tags(audience);
    if !tags.is_empty() {
        s.push_str(&format!("Tags: {}\n", tags.join(", ")));
    }
    if let Some(st) = &c.strength {
        s.push_str(&format!("Strength: {:.0}/100", st.score));
        if let Some(n) = st.msgs_365d {
            s.push_str(&format!(", {n} messages this year"));
        }
        if !st.channels.is_empty() {
            s.push_str(&format!(" via {}", st.channels.join(", ")));
        }
        s.push('\n');
    }
    if let Some(d) = c.days_since_last(today) {
        s.push_str(&format!("Last contact: {d}d ago\n"));
    }
    if let Some(cad) = &c.cadence {
        s.push_str(&format!("Cadence: {cad}\n"));
    }
    if !c.topics.is_empty() {
        s.push_str(&format!("Topics: {}\n", c.topics.join(", ")));
    }
    let sections: [(&str, &Vec<String>); 2] =
        [("Notes", &c.notes), ("Interactions", &c.interactions)];
    for (label, items) in sections {
        if !items.is_empty() {
            s.push_str(&format!("{label}:\n"));
            for i in items.iter().rev().take(3) {
                s.push_str(&format!("- {i}\n"));
            }
        }
    }
    s
}

fn ambiguous(name: &str, v: &[&Contact]) -> String {
    let mut s = format!("`{name}` matches {} people; be more specific:\n", v.len());
    for c in v.iter().take(LIST_LIMIT) {
        s.push_str(&format!("- {} (`{}`)\n", c.name, c.slug));
    }
    s
}

fn tag_suffix(tags: &[String]) -> String {
    if tags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", tags.join(", "))
    }
}

fn truncate(s: String) -> String {
    if s.chars().count() <= REPLY_LIMIT {
        return s;
    }
    let cut: String = s.chars().take(REPLY_LIMIT).collect();
    // Keep a code block closed if the cut landed inside one.
    if cut.matches("```").count() % 2 == 1 {
        format!("{cut}\n```\n...")
    } else {
        format!("{cut}\n...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "---\nkind: person\ntags: [coworker]\ntags_user: [friend, romantic]\ntopics: [climbing]\nstrength:\n  score: 75\n  computed: 2026-11-28\n  days_since_last: 50\n---\n\n# Jordan Fixture\n";

    fn wiki() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("people")).unwrap();
        std::fs::write(d.path().join("people/jordan-fixture.md"), PAGE).unwrap();
        std::fs::write(
            d.path().join("people/jordan-other.md"),
            "---\nkind: person\n---\n\n# Jordan Other\n",
        )
        .unwrap();
        d
    }

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 28).unwrap()
    }

    const PRIVATE: u64 = 100;

    fn surface(is_owner: bool, dm: bool, channel: u64, parent: Option<u64>) -> CrmSurface {
        CrmSurface {
            is_owner,
            is_direct_message: dm,
            channel_id: channel,
            parent_id: parent,
            private_channel_id: Some(PRIVATE),
        }
    }

    #[test]
    fn text_form_parses_each_subcommand() {
        assert_eq!(parse_crm_text("hello"), None);
        assert_eq!(parse_crm_text("/crmx who a"), None);
        assert_eq!(parse_crm_text("/crm who Jordan Fixture"), Some(Ok(CrmSub::Who("Jordan Fixture".into()))));
        assert_eq!(parse_crm_text("/crm drifting"), Some(Ok(CrmSub::Drifting(None))));
        assert_eq!(parse_crm_text("/crm drifting 30"), Some(Ok(CrmSub::Drifting(Some(30)))));
        assert_eq!(parse_crm_text("/CRM Stats"), Some(Ok(CrmSub::Stats)));
        assert_eq!(
            parse_crm_text("/crm tag Jordan Fixture: friend, family"),
            Some(Ok(CrmSub::Tag { name: "Jordan Fixture".into(), tags: vec!["friend".into(), "family".into()] }))
        );
        for bad in ["/crm", "/crm help", "/crm who", "/crm tag Jordan", "/crm drifting soon", "/crm nope"] {
            assert_eq!(parse_crm_text(bad), Some(Err(CRM_TEXT_USAGE)), "{bad}");
        }
    }

    #[tokio::test]
    async fn web_reply_is_owner_audience_and_writes_tags() {
        let d = wiki();
        let root = Some(d.path().to_path_buf());
        assert_eq!(web_crm_reply(root.clone(), "not crm", today()).await, None);
        let who = web_crm_reply(root.clone(), "/crm who Jordan Fixture", today()).await.unwrap();
        assert!(who.contains("romantic"), "owner sees private tags: {who}");
        let tagged = web_crm_reply(root.clone(), "/crm tag Jordan Fixture: friend family", today()).await.unwrap();
        assert!(tagged.starts_with("Tagged **Jordan Fixture**"), "{tagged}");
        let page = std::fs::read_to_string(d.path().join("people/jordan-fixture.md")).unwrap();
        assert!(page.contains("family"), "{page}");
        assert_eq!(web_crm_reply(None, "/crm stats", today()).await.as_deref(), Some(CRM_NO_WIKI));
    }

    #[test]
    fn audience_is_owner_only_in_private_surfaces() {
        assert_eq!(
            crm_audience(surface(true, false, PRIVATE, None)),
            Audience::Owner
        );
        assert_eq!(
            crm_audience(surface(true, false, 555, Some(PRIVATE))),
            Audience::Owner,
            "thread under private"
        );
        assert_eq!(
            crm_audience(surface(true, true, 777, None)),
            Audience::Owner,
            "owner DM"
        );
        assert_eq!(
            crm_audience(surface(true, false, 200, None)),
            Audience::Shared,
            "other server channel"
        );
        assert_eq!(
            crm_audience(surface(true, false, 201, Some(200))),
            Audience::Shared
        );
        assert_eq!(
            crm_audience(surface(false, false, PRIVATE, None)),
            Audience::Shared,
            "not the owner"
        );
        let unset = CrmSurface {
            private_channel_id: None,
            ..surface(true, false, PRIVATE, None)
        };
        assert_eq!(
            crm_audience(unset),
            Audience::Shared,
            "no private channel configured"
        );
    }

    #[test]
    fn who_strips_romantic_outside_private_surfaces() {
        let d = wiki();
        let shared = run_crm(
            d.path(),
            &CrmSub::Who("jordan fixture".into()),
            Audience::Shared,
            today(),
        );
        assert!(
            shared.contains("Jordan Fixture") && shared.contains("Tags: friend\n"),
            "{shared}"
        );
        assert!(!shared.contains("romantic"), "{shared}");
        let owner = run_crm(
            d.path(),
            &CrmSub::Who("jordan fixture".into()),
            Audience::Owner,
            today(),
        );
        assert!(owner.contains("Tags: friend, romantic"), "{owner}");
    }

    #[test]
    fn who_lists_ambiguous_matches() {
        let d = wiki();
        let r = run_crm(
            d.path(),
            &CrmSub::Who("jordan".into()),
            Audience::Shared,
            today(),
        );
        assert!(r.contains("matches 2 people"), "{r}");
    }

    #[test]
    fn drifting_and_stats_strip_romantic_when_shared() {
        let d = wiki();
        for sub in [CrmSub::Drifting(None), CrmSub::Stats] {
            let shared = run_crm(d.path(), &sub, Audience::Shared, today());
            assert!(!shared.contains("romantic"), "{sub:?}: {shared}");
            let owner = run_crm(d.path(), &sub, Audience::Owner, today());
            assert!(owner.contains("romantic"), "{sub:?}: {owner}");
        }
        assert!(
            run_crm(d.path(), &CrmSub::Drifting(None), Audience::Shared, today())
                .contains("Jordan Fixture")
        );
    }

    #[test]
    fn tag_in_shared_surface_cannot_add_or_drop_romantic() {
        let d = wiki();
        let path = d.path().join("people/jordan-fixture.md");
        let r = run_crm(
            d.path(),
            &CrmSub::Tag {
                name: "jordan-fixture".into(),
                tags: vec!["romantic".into()],
            },
            Audience::Shared,
            today(),
        );
        assert!(r.starts_with("Could not tag"), "{r}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            PAGE,
            "refused edit wrote nothing"
        );

        let r = run_crm(
            d.path(),
            &CrmSub::Tag {
                name: "jordan-fixture".into(),
                tags: split_tags("investor, entrepreneur"),
            },
            Audience::Shared,
            today(),
        );
        assert_eq!(r, "Tagged **Jordan Fixture**: investor, entrepreneur");
        let page = std::fs::read_to_string(&path).unwrap();
        assert!(
            page.contains("tags_user: [investor, entrepreneur, romantic]\n"),
            "{page}"
        );
        assert!(
            page.contains("tags: [coworker]\n"),
            "classifier tags untouched"
        );
    }

    #[test]
    fn tag_rejects_unknown_tags() {
        let d = wiki();
        let r = run_crm(
            d.path(),
            &CrmSub::Tag {
                name: "jordan-fixture".into(),
                tags: vec!["vip".into()],
            },
            Audience::Owner,
            today(),
        );
        assert!(r.contains("unknown tag `vip`"), "{r}");
    }

    #[test]
    fn tag_accepts_family_and_tech_friend() {
        let d = wiki();
        let r = run_crm(
            d.path(),
            &CrmSub::Tag {
                name: "jordan-fixture".into(),
                tags: split_tags("friend, tech-friend family"),
            },
            Audience::Shared,
            today(),
        );
        assert_eq!(r, "Tagged **Jordan Fixture**: friend, tech-friend, family");
    }

    #[test]
    fn split_tags_accepts_commas_and_spaces() {
        assert_eq!(
            split_tags("friend, investor  ship-lead"),
            vec!["friend", "investor", "ship-lead"]
        );
    }

    #[test]
    fn command_has_the_four_subcommands() {
        let v = serde_json::to_value(crm_command()).unwrap();
        let names: Vec<_> = v["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, vec!["who", "drifting", "tag", "stats"]);
    }

    #[test]
    fn long_replies_are_cut_with_closed_code_block() {
        let s = format!("```\n{}", "x".repeat(3000));
        let t = truncate(s);
        assert!(t.chars().count() < 2000);
        assert_eq!(t.matches("```").count() % 2, 0);
    }
}
