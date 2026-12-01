//! #3040: `autopr discord-relay --once` delivers autoship acknowledgements and
//! progress from a `worker-only` host over Discord REST. It runs the gateway's
//! own `drain_queued` unchanged; `RelayHandler` only points the existing
//! `autoship_discord_command` adapters at this host's workflow DB.
use crate::autoship_discord_command as command;
use crate::host_role_compat::{self, HostRole};
use anyhow::Result;
use augmentagent_approval_discord::autoship::{self, Context, DiscordTransport, ProgressDelivery, Reply, UncertainAcknowledgement, UncertainProgress};
use augmentagent_approval_discord::{AuditCtx, QueryHandler};
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Run one relay pass and exit; a timer provides the cadence.
    #[arg(long, required = true)]
    pub once: bool,
}

/// The autoship half of `QueryHandler` over this host's workflow DB. Each
/// method is one call into `autoship_discord_command`, as `WikiQuerier` makes.
pub(crate) struct RelayHandler { pub repo: PathBuf, pub path: PathBuf }

#[async_trait::async_trait]
impl QueryHandler for RelayHandler {
    async fn answer(&self, _: &AuditCtx, _: &str) -> Result<String> { anyhow::bail!("autoship relay does not answer chat") }
    fn autoship_bound(&self, context: &Context) -> Result<bool> { command::gateway_bound(&self.path, context) }
    async fn autoship_command(&self, context: &Context, text: &str) -> Result<Option<Reply>> { command::gateway_command(&self.repo, &self.path, context, text).await }
    fn autoship_acknowledged(&self, context: &Context, message: u64) -> Result<()> { command::gateway_acknowledged(&self.path, context, message) }
    fn autoship_pending(&self, bot: u64, owner: u64) -> Result<Vec<Context>> { command::gateway_pending(&self.path, bot, owner) }
    fn autoship_claim_ack(&self, context: &Context) -> Result<Option<Reply>> { command::gateway_claim_ack(&self.path, context) }
    fn autoship_ack_uncertain(&self, bot: u64, owner: u64) -> Result<Vec<UncertainAcknowledgement>> { command::ack_uncertain(&self.path, bot, owner) }
    fn autoship_progress_uncertain(&self, bot: u64, owner: u64) -> Result<Vec<UncertainProgress>> { command::progress_uncertain(&self.path, bot, owner) }
    fn autoship_progress_pending(&self, bot: u64, owner: u64) -> Result<Vec<ProgressDelivery>> { command::progress_pending(&self.path, bot, owner) }
    fn autoship_progress_claim(&self, delivery: &ProgressDelivery) -> Result<Option<Reply>> { command::progress_claim(&self.path, delivery) }
    fn autoship_progress_confirm(&self, delivery: &ProgressDelivery, message: u64) -> Result<()> { command::progress_confirm(&self.path, delivery, message) }
    fn autoship_progress_defer(&self, delivery: &ProgressDelivery, retry_after_ms: Option<i64>) -> Result<()> { command::progress_defer(&self.path, delivery, retry_after_ms) }
    fn autoship_progress_edit_target(&self, delivery: &ProgressDelivery) -> Result<Option<u64>> { command::progress_edit_target(&self.path, delivery) }
    fn autoship_progress_status_lost(&self, delivery: &ProgressDelivery) -> Result<()> { command::progress_status_lost(&self.path, delivery) }
}

/// A pass that ends early: `code` is the exit status, `reason` the stable refusal.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Stop { pub code: i32, pub reason: &'static str, pub detail: String }
fn stop(code: i32, reason: &'static str, detail: impl std::fmt::Display) -> Stop { Stop { code, reason, detail: detail.to_string() } }

/// Inputs to one pass. `api` overrides the Discord origin (tests only).
pub(crate) struct Pass<'a> {
    pub role: Result<HostRole>,
    pub token: Option<String>,
    pub owner: Option<String>,
    pub api: Option<&'a str>,
    pub handler: &'a RelayHandler,
}

fn snowflake(value: &Value) -> Option<u64> { value.as_str().and_then(|v| v.parse::<u64>().ok()).filter(|v| *v > 0) }

/// Plain REST calls on the same origin and token as the transport.
struct Api { client: reqwest::Client, base: String, auth: String }
impl Api {
    fn new(http: &serenity::http::Http) -> Result<Self> {
        let base = http.proxy.as_deref().unwrap_or("https://discord.com").trim_end_matches('/');
        Ok(Api { client: reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(20)).build()?,
            base: format!("{base}/api/v10"), auth: http.token().to_string() })
    }
    async fn request(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut request = self.client.request(method, format!("{}{path}", self.base)).header(reqwest::header::AUTHORIZATION, &self.auth);
        if let Some(body) = body { request = request.json(&body); }
        Ok(request.send().await?.error_for_status()?.json::<Value>().await?)
    }
}

/// Every refusal happens before the first network request.
pub(crate) async fn once(pass: Pass<'_>) -> Result<Value, Stop> {
    match &pass.role {
        Ok(HostRole::WorkerOnly) => {}
        Ok(role) => return Err(stop(2, "discord-relay-requires-worker-only", format!("host role is {role:?}"))),
        Err(error) => return Err(stop(2, "discord-relay-requires-worker-only", format!("{error:#}"))),
    }
    let token = pass.token.filter(|t| !t.trim().is_empty())
        .ok_or_else(|| stop(2, "discord-relay-identity-missing", "DISCORD_BOT_TOKEN required"))?;
    let owner = pass.owner.and_then(|o| o.trim().parse::<u64>().ok()).filter(|o| *o > 0)
        .ok_or_else(|| stop(2, "discord-relay-identity-missing", "DISCORD_ALLOWED_USER_ID required"))?;
    let mut http = serenity::http::HttpBuilder::new(&token);
    if let Some(api) = pass.api { http = http.proxy(api).ratelimiter_disabled(true); }
    let http = std::sync::Arc::new(http.build());
    let api = Api::new(&http).map_err(|e| stop(1, "discord-relay-failed", e))?;
    let me = api.request(reqwest::Method::GET, "/users/@me", None).await
        .map_err(|e| stop(1, "discord-relay-failed", format!("{e:#}")))?;
    let bot = snowflake(&me["id"]).filter(|id| me["bot"] == true && *id != owner)
        .ok_or_else(|| stop(2, "discord-relay-identity-missing", "bot identity missing from GET /users/@me"))?;
    let transport = DiscordTransport(http);
    let delivered = autoship::drain_queued(pass.handler, &transport, bot, owner).await
        .map_err(|e| stop(1, "discord-relay-failed", format!("{e:#}")))?;
    Ok(json!({"schema_version":1,"delivered":delivered}))
}

pub(crate) async fn run(_args: &Args) -> i32 {
    let handler = match std::env::current_dir() {
        Ok(repo) => RelayHandler { repo, path: crate::autoship_workflow::default_path() },
        Err(error) => { println!("{}", json!({"schema_version":1,"reason":"discord-relay-failed","error":error.to_string()})); return 1; }
    };
    let pass = Pass {
        role: host_role_compat::current(),
        token: std::env::var("DISCORD_BOT_TOKEN").ok(),
        owner: std::env::var("DISCORD_ALLOWED_USER_ID").ok(),
        api: None,
        handler: &handler,
    };
    match once(pass).await {
        Ok(value) => { println!("{value}"); 0 }
        Err(stopped) => {
            println!("{}", json!({"schema_version":1,"reason":stopped.reason,"error":stopped.detail}));
            stopped.code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autoship_workflow::{delivery::Destination, submission, WorkflowStore};
    use mockito::Matcher;

    struct Fixture { root: tempfile::TempDir, handler: RelayHandler, workflow: String }
    /// One CLI workflow bound to the owner DM, with one due progress row.
    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workflow.db");
        let mut store = WorkflowStore::open(&path).unwrap();
        let request = submission::Request { repository: "owner/repo".into(), target: submission::Target::Pr(42), provider: None, until: submission::Milestone::Merged };
        let workflow = store.submit_authorized("cli-request", "github:owner", &request, 1).unwrap().workflow;
        assert!(store.bind_delivery(&workflow, "github:owner", Destination { bot: 11, owner: 22, channel: 33 }, 2).unwrap());
        Fixture { handler: RelayHandler { repo: root.path().to_path_buf(), path }, root, workflow }
    }
    fn role(root: &std::path::Path, content: Option<&str>) -> Result<HostRole> {
        let path = root.join("autopr-host-role");
        if let Some(content) = content { std::fs::write(&path, content).unwrap(); }
        host_role_compat::read_at(&path)
    }
    fn pass<'a>(fixture: &'a Fixture, api: &'a str, role_content: Option<&str>) -> Pass<'a> {
        Pass { role: role(fixture.root.path(), role_content), token: Some("test-only-token".into()), owner: Some("22".into()), api: Some(api), handler: &fixture.handler }
    }
    fn state(fixture: &Fixture) -> String {
        WorkflowStore::open(&fixture.handler.path).unwrap().progress_delivery(&fixture.workflow).unwrap().state
    }
    async fn identity(server: &mut mockito::ServerGuard) -> (mockito::Mock, mockito::Mock) {
        let me = server.mock("GET", "/api/v10/users/@me").with_status(200).with_header("content-type", "application/json")
            .with_body(r#"{"id":"11","bot":true,"username":"fixture","discriminator":"0","avatar":null}"#).create_async().await;
        let dm = server.mock("GET", "/api/v10/channels/33").with_status(200).with_header("content-type", "application/json")
            .with_body(json!({"id":"33","type":1,"recipients":[{"id":"22","username":"owner","discriminator":"0","avatar":null}],"last_message_id":null,"last_pin_timestamp":null}).to_string())
            .create_async().await;
        (me, dm)
    }

    #[tokio::test]
    async fn worker_only_relay_posts_pending_progress_and_confirms_once() {
        let fixture = fixture();
        let mut server = mockito::Server::new_async().await;
        let _identity = identity(&mut server).await;
        let post = server.mock("POST", "/api/v10/channels/33/messages").expect(1).with_status(200).with_header("content-type", "application/json")
            .with_body(r#"{"id":"55","channel_id":"33","author":{"id":"11","bot":true}}"#).create_async().await;
        let first = once(pass(&fixture, &server.url(), Some("worker-only\n"))).await.unwrap();
        assert_eq!(first, json!({"schema_version":1,"delivered":1}));
        assert_eq!(state(&fixture), "delivery-confirmed");
        let second = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(second, json!({"schema_version":1,"delivered":0}));
        post.assert_async().await;
    }

    #[tokio::test]
    async fn relay_refuses_off_worker_only_and_without_identity() {
        let fixture = fixture();
        let mut server = mockito::Server::new_async().await;
        let get = server.mock("GET", Matcher::Any).expect(0).create_async().await;
        let post = server.mock("POST", Matcher::Any).expect(0).create_async().await;
        let api = server.url();
        for content in [None, Some("combined"), Some("daemon-only\n"), Some("worker")] {
            let refused = once(pass(&fixture, &api, content)).await.unwrap_err();
            assert_eq!((refused.code, refused.reason), (2, "discord-relay-requires-worker-only"), "{content:?}");
        }
        for (token, owner) in [(None, Some("22")), (Some(" "), Some("22")), (Some("test-only-token"), None), (Some("test-only-token"), Some("0"))] {
            let refused = once(Pass { token: token.map(Into::into), owner: owner.map(Into::into), ..pass(&fixture, &api, Some("worker-only")) }).await.unwrap_err();
            assert_eq!((refused.code, refused.reason), (2, "discord-relay-identity-missing"), "{token:?} {owner:?}");
        }
        get.assert_async().await;
        post.assert_async().await;
        let me = server.mock("GET", "/api/v10/users/@me").with_status(200).with_header("content-type", "application/json")
            .with_body(r#"{"username":"fixture","bot":true}"#).create_async().await;
        let refused = once(pass(&fixture, &api, Some("worker-only"))).await.unwrap_err();
        assert_eq!((refused.code, refused.reason), (2, "discord-relay-identity-missing"));
        me.assert_async().await;
        assert_eq!(state(&fixture), "delivery-pending", "a refused pass leaves the row due");
    }

    #[tokio::test]
    async fn uncertain_send_stays_parked_and_is_not_resent() {
        let fixture = fixture();
        let mut server = mockito::Server::new_async().await;
        let _identity = identity(&mut server).await;
        let post = server.mock("POST", "/api/v10/channels/33/messages").expect(1).with_status(502).create_async().await;
        let history = server.mock("GET", "/api/v10/channels/33/messages").match_query(Matcher::Any).with_status(200)
            .with_header("content-type", "application/json").with_body("[]").create_async().await;
        let first = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(first["delivered"], 0);
        assert_eq!(state(&fixture), "delivery-uncertain");
        let second = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(second["delivered"], 0);
        assert_eq!(state(&fixture), "delivery-uncertain", "no history evidence: stays parked");
        post.assert_async().await;
        history.assert_async().await;
    }
}
