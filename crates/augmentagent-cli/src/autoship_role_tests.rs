//! #3039: on a `daemon-only` host the daemon's autoship Discord path is inert.
use super::*;
use augmentagent_approval_discord::autoship::{self, Context, Reply, Transport};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

#[derive(Default)]
struct Recording { verifies: AtomicUsize, sends: AtomicUsize }
#[async_trait]
impl Transport for Recording {
    async fn verify_owner_dm(&self, _: &Context) -> anyhow::Result<bool> { self.verifies.fetch_add(1, SeqCst); Ok(true) }
    async fn send(&self, _: &Context, _: &Reply) -> anyhow::Result<u64> { Ok(500 + self.sends.fetch_add(1, SeqCst) as u64) }
    async fn send_progress(&self, _: &Context, _: &Reply) -> anyhow::Result<u64> { Ok(600 + self.sends.fetch_add(1, SeqCst) as u64) }
}

struct Fixture { root: tempfile::TempDir, querier: WikiQuerier, _guard: autoship_role_override::Guard }
impl Fixture {
    /// `role`: None leaves the role file absent.
    fn new(role: Option<&str>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let role_path = root.path().join("config/augmentagent/autopr-host-role");
        if let Some(role) = role {
            std::fs::create_dir_all(role_path.parent().unwrap()).unwrap();
            std::fs::write(&role_path, role).unwrap();
        }
        let guard = autoship_role_override::set(role_path, root.path().join("state/workflow.db"));
        let reasoner = Arc::new(FallbackReasoner::for_tests(Vec::new(),
            augmentagent_channel_core::cooldown::CooldownLatch::at(root.path().join("cooldowns.json"))));
        let querier = WikiQuerier {
            reasoner, wiki_root: root.path().join("wiki"), repo_root: root.path().to_path_buf(),
            conversation_store: None,
            conversation_scheduler: Arc::new(augmentagent_approval_discord::conversation::ConversationScheduler::new()),
            voice_enabled: false,
            phone_tools: std::sync::OnceLock::new(), voice_tools: std::sync::OnceLock::new(),
            running_text_turns: Default::default(), final_spoken_turns: dashmap::DashMap::new(),
        };
        Fixture { root, querier, _guard: guard }
    }
    fn db(&self) -> PathBuf { self.root.path().join("state/workflow.db") }
    /// One Discord-admitted workflow bound to the DM, with a queued ack and a
    /// due progress row.
    fn seed(&self) {
        use autoship_workflow::{delivery::Destination, discord_ingress::DiscordOrigin, submission::*};
        std::fs::create_dir_all(self.db().parent().unwrap()).unwrap();
        let mut store = autoship_workflow::WorkflowStore::open(&self.db()).unwrap();
        let request = Request { repository: "owner/repo".into(), target: Target::Pr(42), provider: None, until: Milestone::Merged };
        let origin = DiscordOrigin { bot: 11, owner: 22, channel: 33, message: 44 };
        let id = store.submit_discord_authorized(&origin, &request, &"a".repeat(64), 1).unwrap().admission.workflow;
        store.bind_delivery(&id, "github:owner", Destination { bot: 11, owner: 22, channel: 33 }, 2).unwrap();
    }
}

fn context(message: u64) -> Context { Context { bot: 11, owner: Some(22), author: 22, channel: 33, message, guild: None } }

#[tokio::test]
async fn daemon_only_consumes_autoship_command_without_db_or_reply() {
    for role in ["daemon-only\n", "not-a-role"] {
        let fixture = Fixture::new(Some(role));
        let wire = Recording::default();
        let consumed = autoship::dispatch(&fixture.querier, &wire, &context(45), "!autoship pause --workflow owner/repo#42").await.unwrap();
        assert!(consumed, "{role:?}: a recognized command never falls through to chat");
        assert_eq!(wire.sends.load(SeqCst), 0, "{role:?}: the worker host's relay answers it");
        assert!(!fixture.db().exists() && !fixture.db().parent().unwrap().exists(), "{role:?}: no workflow DB is created");
    }
}

#[tokio::test]
async fn daemon_only_drain_sends_nothing_and_ordinary_dm_reaches_chat() {
    for role in ["daemon-only", "  worker\n"] {
        let fixture = Fixture::new(Some(role));
        fixture.seed();
        let before = std::fs::read(fixture.db()).unwrap();
        let wire = Recording::default();
        assert_eq!(autoship::drain_queued(&fixture.querier, &wire, 11, 22).await.unwrap(), 0, "{role:?}");
        assert_eq!(wire.sends.load(SeqCst), 0, "{role:?}");
        let q = &fixture.querier;
        assert!(!q.autoship_bound(&context(46)).unwrap(), "{role:?}: ordinary DMs go to chat");
        assert!(!autoship::dispatch(q, &wire, &context(46), "fix the failing test").await.unwrap(), "{role:?}");
        assert!(q.autoship_pending(11, 22).unwrap().is_empty() && q.autoship_ack_uncertain(11, 22).unwrap().is_empty()
            && q.autoship_progress_pending(11, 22).unwrap().is_empty() && q.autoship_progress_uncertain(11, 22).unwrap().is_empty());
        let delivery = autoship::ProgressDelivery { context: context(44), workflow: "owner/repo/pr/42".into(), sequence: 1 };
        for error in [q.autoship_claim_ack(&context(44)).map(|_| ()), q.autoship_acknowledged(&context(44), 9),
            q.autoship_progress_claim(&delivery).map(|_| ()), q.autoship_progress_confirm(&delivery, 9),
            q.autoship_progress_defer(&delivery, None), q.autoship_progress_edit_target(&delivery).map(|_| ()),
            q.autoship_progress_status_lost(&delivery)] {
            assert_eq!(error.unwrap_err().to_string(), "autoship-hosted-remotely", "{role:?}");
        }
        assert!(q.autoship_command(&context(47), "!autoship status").await.unwrap().is_none());
        assert_eq!(std::fs::read(fixture.db()).unwrap(), before, "{role:?}: the stale DB is never written");
    }
}

#[tokio::test]
async fn absent_or_combined_role_keeps_db_backed_dispatch() {
    for role in [None, Some("combined\n"), Some("worker-only")] {
        let fixture = Fixture::new(role);
        fixture.seed();
        let wire = Recording::default();
        assert!(fixture.querier.autoship_bound(&context(46)).unwrap(), "{role:?}: the DM stays bound");
        assert_eq!(autoship::drain_queued(&fixture.querier, &wire, 11, 22).await.unwrap(), 2, "{role:?}: ack and progress delivered");
        assert_eq!(autoship::drain_queued(&fixture.querier, &wire, 11, 22).await.unwrap(), 0, "{role:?}");
        assert!(autoship::dispatch(&fixture.querier, &wire, &context(46), "fix the failing test").await.unwrap());
        assert_eq!(wire.sends.load(SeqCst), 3, "{role:?}: the bound follow-up is answered from the DB");
    }
}
