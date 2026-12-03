//! `augmentagent crm ...` (#2790): self-maintaining CRM jobs over the wiki.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use augmentagent_channel_core::crm_review::{self, ReviewOpts};
use augmentagent_channel_core::crm_tags::{self, TagRunOpts};
use augmentagent_store::Store;
use clap::Subcommand;

/// Default-off gate for the nightly review (#2792).
const REVIEW_ENV: &str = "AUGMENTAGENT_CRM_REVIEW";

#[derive(Subcommand, Debug)]
pub enum CrmOp {
    /// Classify significant contacts into category tags with evidence (#2793).
    /// Writes `tags`, `tag_evidence` and `tags_computed` on person pages, never
    /// `tags_user`. Dry run unless `--apply`. Output lists public tags only;
    /// owner-only tags (romantic) are written to the page but never printed.
    /// Run nightly by `systemd/augmentagent-crm-tags.timer`.
    Tags {
        /// Write the pages. Without it, classify and report only.
        #[arg(long)]
        apply: bool,
        /// Most people classified this run (one model call each).
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Recent DM count that makes a contact significant without a
        /// `strength:` block.
        #[arg(long, default_value_t = 10)]
        min_messages: i64,
        /// Tags below this confidence are omitted.
        #[arg(long, default_value_t = 0.7)]
        min_confidence: f64,
        /// Reclassify pages reviewed within the last 7 days too.
        #[arg(long)]
        force: bool,
    },
    /// Nightly communication review (#2792): create a page for any contact
    /// that crosses the significance threshold, refresh the pages that
    /// already exist, and report a candidate whose slug is taken by an
    /// unrelated page rather than write to it. Disarmed unless `--enable` or
    /// `AUGMENTAGENT_CRM_REVIEW=1`; dry run unless `--apply`.
    Review {
        /// Arm the review for this run, like `AUGMENTAGENT_CRM_REVIEW=1`.
        #[arg(long)]
        enable: bool,
        /// Write pages and run the refresh calls. Without it, report only.
        #[arg(long)]
        apply: bool,
        /// Most candidates acted on this run.
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
}

pub async fn run(op: &CrmOp, store: Arc<Store>, wiki_dir: Option<&Path>) -> Result<()> {
    match op {
        CrmOp::Tags {
            apply,
            limit,
            min_messages,
            min_confidence,
            force,
        } => {
            let wiki = wiki_dir.context("crm tags needs --wiki-dir")?;
            anyhow::ensure!(wiki.is_dir(), "wiki dir {} does not exist", wiki.display());
            // The handle -> person cache is derived from the wiki; refresh it so
            // pages created since the daemon's last pass are counted.
            augmentagent_messages::people::resolve_people(&store, wiki)?;
            let opts = TagRunOpts {
                apply: *apply,
                limit: *limit,
                min_messages: *min_messages,
                min_confidence: *min_confidence,
                force: *force,
                ..TagRunOpts::default()
            };
            let now = chrono::Utc::now();
            let today = now.format("%Y-%m-%d").to_string();
            let reasoner = augmentagent_channel_core::build_reasoner();
            let report = crm_tags::run(
                &store,
                reasoner.as_ref(),
                wiki,
                &opts,
                now.timestamp_millis(),
                &today,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        CrmOp::Review { enable, apply, limit } => {
            let wiki = wiki_dir.context("crm review needs --wiki-dir")?;
            anyhow::ensure!(wiki.is_dir(), "wiki dir {} does not exist", wiki.display());
            let opts = ReviewOpts {
                enabled: *enable
                    || std::env::var(REVIEW_ENV)
                        .is_ok_and(|v| crate::channel_router::is_truthy(&v)),
                apply: *apply,
                limit: *limit,
                ..ReviewOpts::default()
            };
            let now = chrono::Utc::now();
            // Same schema the channels maintain the wiki with; without it the
            // review still reports, and each refresh is counted as a failure.
            let schema = std::fs::read_to_string("schema/wiki-skill.md").ok();
            let reasoner = augmentagent_channel_core::build_reasoner();
            let report = crm_review::run(
                &store,
                reasoner.as_ref(),
                wiki,
                schema.as_deref(),
                &opts,
                now.timestamp_millis(),
                &now.format("%Y-%m-%d").to_string(),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
    }
}
