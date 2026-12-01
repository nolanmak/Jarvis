//! #3040: `autopr discord-relay --once` delivers autoship acknowledgements and
//! progress from a `worker-only` host over Discord REST. It runs the gateway's
//! own `drain_queued` unchanged; `RelayHandler` only points the existing
//! `autoship_discord_command` adapters at this host's workflow DB.
//!
//! #3041: before draining, each pass reads new owner-DM messages after a
//! private cursor and hands owner-authored `!autoship` commands to the
//! gateway's own `dispatch`. Replays are safe: ingress is keyed by message id.
use crate::autoship_discord_command as command;
use crate::host_role_compat::{self, HostRole};
use anyhow::Result;
use augmentagent_approval_discord::autoship::{self, Context, DiscordTransport, ProgressDelivery, Reply, UncertainAcknowledgement, UncertainProgress};
use augmentagent_approval_discord::{AuditCtx, QueryHandler};
use serde_json::{json, Value};
use anyhow::Context as _;
use std::path::{Path, PathBuf};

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
    /// The owner-DM cursor: one decimal snowflake.
    pub cursor: PathBuf,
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
    let commands = poll(&api, &transport, pass.handler, bot, owner, &pass.cursor).await
        .map_err(|e| stop(1, "discord-relay-failed", format!("{e:#}")))?;
    let delivered = autoship::drain_queued(pass.handler, &transport, bot, owner).await
        .map_err(|e| stop(1, "discord-relay-failed", format!("{e:#}")))?;
    Ok(json!({"schema_version":1,"delivered":delivered,"commands":commands}))
}

/// The owner-DM cursor. `None` (no file) means this is the first run.
fn read_cursor(path: &Path) -> Result<Option<u64>> {
    let meta = match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other.context("relay cursor unreadable")?,
    };
    anyhow::ensure!(meta.file_type().is_file() && meta.len() <= 32, "relay cursor is not a small regular file");
    let text = std::fs::read_to_string(path).context("relay cursor unreadable")?;
    Ok(Some(text.trim().parse::<u64>().context("relay cursor is not a snowflake")?))
}

/// Owner-private and atomic: a crash leaves either the old or the new cursor.
fn write_cursor(path: &Path, id: u64) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let parent = path.parent().context("relay cursor has no parent")?;
    std::fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".autoship-discord-relay-cursor.{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temp)?;
    file.write_all(format!("{id}\n").as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temp, path)?;
    Ok(())
}

/// Hand each new owner-authored `!autoship` command in the owner DM to the
/// gateway's own `dispatch`, oldest first. Returns how many were dispatched.
async fn poll(api: &Api, transport: &DiscordTransport, handler: &RelayHandler, bot: u64, owner: u64, cursor: &Path) -> Result<usize> {
    let dm = api.request(reqwest::Method::POST, "/users/@me/channels", Some(json!({"recipient_id": owner.to_string()}))).await?;
    anyhow::ensure!(dm["type"] == 1, "owner DM is not a private channel");
    let dm = snowflake(&dm["id"]).context("owner DM id missing")?;
    let Some(after) = read_cursor(cursor)? else {
        // First run: start at the newest message; history is never replayed.
        let newest = api.request(reqwest::Method::GET, &format!("/channels/{dm}/messages?limit=1"), None).await?;
        let newest = newest.as_array().into_iter().flatten().filter_map(|m| snowflake(&m["id"])).max().unwrap_or(0);
        write_cursor(cursor, newest)?;
        return Ok(0);
    };
    let page = api.request(reqwest::Method::GET, &format!("/channels/{dm}/messages?after={after}&limit=50"), None).await?;
    let mut messages: Vec<(u64, &Value)> = page.as_array().context("owner DM history unreadable")?.iter()
        .filter_map(|m| snowflake(&m["id"]).map(|id| (id, m))).filter(|(id, _)| *id > after).collect();
    messages.sort_by_key(|(id, _)| *id);
    let mut commands = 0;
    for (id, message) in messages {
        let content = message["content"].as_str().unwrap_or("");
        if snowflake(&message["author"]["id"]) == Some(owner) && message["author"]["bot"] != true
            && snowflake(&message["channel_id"]) == Some(dm) && message["guild_id"].is_null()
            && autoship::recognizes(content)
        {
            commands += 1;
            let context = Context { bot, owner: Some(owner), author: owner, channel: dm, message: id, guild: None };
            // As on the gateway, a failed dispatch is not retried. The cursor
            // moves on either way; a replay is safe since ingress is keyed by id.
            if let Err(error) = autoship::dispatch(handler, transport, &context, content).await {
                tracing::warn!(message = id, error = %format!("{error:#}"), "autoship relay command dispatch failed");
            }
        }
        write_cursor(cursor, id)?;
    }
    Ok(commands)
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
        cursor: augmentagent_channel_core::state_dir::state_dir_or(".").join("autoship-discord-relay-cursor"),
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
        Pass { role: role(fixture.root.path(), role_content), token: Some("test-only-token".into()), owner: Some("22".into()), api: Some(api), handler: &fixture.handler,
            cursor: cursor(fixture) }
    }
    fn state(fixture: &Fixture) -> String {
        WorkflowStore::open(&fixture.handler.path).unwrap().progress_delivery(&fixture.workflow).unwrap().state
    }
    fn cursor(fixture: &Fixture) -> PathBuf { fixture.root.path().join("state/autoship-discord-relay-cursor") }
    async fn owner_dm(server: &mut mockito::ServerGuard) -> mockito::Mock {
        server.mock("POST", "/api/v10/users/@me/channels").match_body(Matcher::Json(json!({"recipient_id":"22"})))
            .with_status(200).with_header("content-type", "application/json")
            .with_body(r#"{"id":"33","type":1,"recipients":[{"id":"22","username":"owner","discriminator":"0","avatar":null}]}"#).create_async().await
    }
    /// Bot, owner DM, and an empty DM history.
    async fn identity(server: &mut mockito::ServerGuard) -> (mockito::Mock, mockito::Mock, mockito::Mock, mockito::Mock) {
        let (me, dm) = bot_and_channel(server).await;
        let open = owner_dm(server).await;
        let empty = server.mock("GET", "/api/v10/channels/33/messages").match_query(Matcher::Any).with_status(200)
            .with_header("content-type", "application/json").with_body("[]").create_async().await;
        (me, dm, open, empty)
    }
    async fn bot_and_channel(server: &mut mockito::ServerGuard) -> (mockito::Mock, mockito::Mock) {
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
        assert_eq!(first, json!({"schema_version":1,"delivered":1,"commands":0}));
        assert_eq!(state(&fixture), "delivery-confirmed");
        let second = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(second, json!({"schema_version":1,"delivered":0,"commands":0}));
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
        let first = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(first["delivered"], 0);
        assert_eq!(state(&fixture), "delivery-uncertain");
        let second = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(second["delivered"], 0);
        assert_eq!(state(&fixture), "delivery-uncertain", "no history evidence: stays parked");
        post.assert_async().await;
    }

    // #3041 — owner-DM command polling.
    fn message(id: u64, author: u64, bot: bool, content: &str) -> Value {
        json!({"id":id.to_string(),"channel_id":"33","author":{"id":author.to_string(),"username":"fixture","discriminator":"0","avatar":null,"bot":bot},
            "content":content,"timestamp":"2026-11-30T00:00:00+00:00","edited_timestamp":null,"tts":false,"mention_everyone":false,
            "mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0})
    }
    async fn history(server: &mut mockito::ServerGuard, after: &str, messages: Vec<Value>) -> mockito::Mock {
        server.mock("GET", "/api/v10/channels/33/messages")
            .match_query(Matcher::AllOf(vec![Matcher::UrlEncoded("after".into(), after.into()), Matcher::UrlEncoded("limit".into(), "50".into())]))
            .with_status(200).with_header("content-type", "application/json").with_body(Value::from(messages).to_string()).create_async().await
    }
    fn read_cursor_file(fixture: &Fixture) -> String { std::fs::read_to_string(cursor(fixture)).unwrap().trim().to_string() }

    #[tokio::test]
    async fn first_run_sets_cursor_without_replaying_history() {
        let fixture = fixture();
        let mut server = mockito::Server::new_async().await;
        let _bot = bot_and_channel(&mut server).await;
        let _dm = owner_dm(&mut server).await;
        let _progress = server.mock("POST", "/api/v10/channels/33/messages").with_status(200).with_header("content-type", "application/json")
            .with_body(r#"{"id":"55","channel_id":"33","author":{"id":"11","bot":true}}"#).create_async().await;
        let newest = server.mock("GET", "/api/v10/channels/33/messages").match_query(Matcher::UrlEncoded("limit".into(), "1".into()))
            .with_status(200).with_header("content-type", "application/json")
            .with_body(Value::from(vec![message(900, 22, false, "!autoship pause --workflow owner/repo/pr/42")]).to_string()).create_async().await;
        let replay = server.mock("GET", "/api/v10/channels/33/messages").match_query(Matcher::Regex("after=".into())).expect(0).create_async().await;
        let value = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(value["commands"], 0, "history is never replayed");
        newest.assert_async().await;
        replay.assert_async().await;
        assert_eq!(read_cursor_file(&fixture), "900");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(cursor(&fixture)).unwrap().permissions().mode() & 0o777, 0o600, "owner-private");
    }

    #[tokio::test]
    async fn cursor_advances_past_failed_dispatch_and_ignores_non_commands() {
        let root = tempfile::tempdir().unwrap();
        // No workflow DB: the drain has nothing to send.
        let fixture = Fixture { handler: RelayHandler { repo: root.path().to_path_buf(), path: root.path().join("absent.db") }, root, workflow: String::new() };
        std::fs::create_dir_all(cursor(&fixture).parent().unwrap()).unwrap();
        std::fs::write(cursor(&fixture), "100\n").unwrap();
        let mut server = mockito::Server::new_async().await;
        let _me = server.mock("GET", "/api/v10/users/@me").with_status(200).with_header("content-type", "application/json")
            .with_body(r#"{"id":"11","bot":true,"username":"fixture","discriminator":"0","avatar":null}"#).create_async().await;
        let _dm = owner_dm(&mut server).await;
        // The destination check fails, so the command's dispatch errors.
        let verify = server.mock("GET", "/api/v10/channels/33").expect(1).with_status(500).create_async().await;
        let sends = server.mock("POST", "/api/v10/channels/33/messages").expect(0).create_async().await;
        let _page = history(&mut server, "100", vec![message(160, 22, false, "hello there"), message(150, 22, false, "!autoship pause")]).await;
        let first = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(first, json!({"schema_version":1,"delivered":0,"commands":1}));
        assert_eq!(read_cursor_file(&fixture), "160", "the cursor moves past the failed command and the plain DM");
        let _next = history(&mut server, "160", Vec::new()).await;
        let second = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(second["commands"], 0);
        assert_eq!(read_cursor_file(&fixture), "160");
        verify.assert_async().await;
        sends.assert_async().await;
    }

    /// Runs in a child process with a fake `gh`, so authorization passes
    /// without touching this process's environment.
    #[tokio::test]
    async fn owner_autoship_command_is_admitted_and_acknowledged_once_across_replays() {
        const CHILD: &str = "AUTOSHIP_DISCORD_RELAY_REPLAY_FIXTURE";
        let Some(root) = std::env::var_os(CHILD) else {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            for args in [&["init", "-q"][..], &["remote", "add", "origin", "https://github.com/owner/repo.git"]] {
                assert!(std::process::Command::new("git").args(args).current_dir(root).output().unwrap().status.success());
            }
            let gh = root.join("gh.py");
            augmentagent_test_support::write_executable(&gh, r#"#!/usr/bin/env python3
import json,sys
a=sys.argv[1:]
if a[:2]==['repo','view']: print('WRITE' if 'viewerPermission' in a else 'owner/repo')
elif a[:2]==['api','graphql']: print(json.dumps({'data':{'viewer':{'login':'owner'}}}))
else: raise Exception('unexpected request '+repr(a))
"#).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "autoship_discord_relay::tests::owner_autoship_command_is_admitted_and_acknowledged_once_across_replays", "--nocapture"])
                .env("RUST_MIN_STACK", "16777216").env(CHILD, root).env("GH_BIN", &gh)
                .env("AUGMENTAGENT_SELFIMPROVE_TRUSTED_AUTHORS", "owner")
                .env("XDG_CONFIG_HOME", root.join("config")).env("XDG_STATE_HOME", root.join("state"))
                .output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
            return;
        };
        use crate::autoship_workflow::discord_ingress::DiscordOrigin;
        let root = PathBuf::from(root);
        let path = root.join("workflow.db");
        let mut store = WorkflowStore::open(&path).unwrap();
        let request = submission::Request { repository: "owner/repo".into(), target: submission::Target::Pr(42), provider: None, until: submission::Milestone::Merged };
        let admitted = DiscordOrigin { bot: 11, owner: 22, channel: 33, message: 44 };
        let workflow = store.submit_discord_authorized(&admitted, &request, &"a".repeat(64), 1).unwrap().admission.workflow;
        // The admission's own acknowledgement was delivered long ago.
        store.claim_discord_ack(&admitted, 2).unwrap().unwrap();
        store.confirm_discord_ack(&admitted, 45, 3).unwrap();
        drop(store);
        let fixture = Fixture { handler: RelayHandler { repo: root.clone(), path: path.clone() }, root: tempfile::tempdir_in(&root).unwrap(), workflow: workflow.clone() };
        std::fs::create_dir_all(cursor(&fixture).parent().unwrap()).unwrap();
        std::fs::write(cursor(&fixture), "100").unwrap();
        let mut server = mockito::Server::new_async().await;
        let _identity = bot_and_channel(&mut server).await;
        let _dm = owner_dm(&mut server).await;
        let command = format!("!autoship pause --workflow {workflow}");
        let page = vec![message(200, 22, false, &command), message(201, 11, true, &command), message(202, 99, false, &command)];
        let _page = history(&mut server, "100", page.clone()).await;
        let _later = history(&mut server, "202", Vec::new()).await;
        let _newest = server.mock("GET", "/api/v10/channels/33/messages").match_query(Matcher::UrlEncoded("limit".into(), "1".into()))
            .with_status(200).with_header("content-type", "application/json").with_body(Value::from(vec![page[2].clone()]).to_string()).create_async().await;
        // Progress notices may also be posted; only the command's ack is counted.
        let acks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = acks.clone();
        let _sends = server.mock("POST", "/api/v10/channels/33/messages").with_status(200).with_header("content-type", "application/json")
            .with_body_from_request(move |request| {
                let body = String::from_utf8_lossy(request.body().unwrap()).to_string();
                if body.contains("discord:11:200") { counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
                message(300, 11, true, "sent").to_string().into_bytes()
            }).create_async().await;
        let revision = || WorkflowStore::open(&path).unwrap().owner_control(&workflow).unwrap().map(|c| (c.revision, c.paused));
        let first = once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap();
        assert_eq!(first["commands"], 1, "only the owner's command is dispatched");
        assert_eq!(revision(), Some((1, true)));
        // A lost cursor restarts at the newest message: nothing is replayed.
        std::fs::remove_file(cursor(&fixture)).unwrap();
        assert_eq!(once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap()["commands"], 0);
        assert_eq!(read_cursor_file(&fixture), "202");
        // Even a rewound cursor admits nothing new and sends no second ack.
        std::fs::write(cursor(&fixture), "100").unwrap();
        assert_eq!(once(pass(&fixture, &server.url(), Some("worker-only"))).await.unwrap()["commands"], 1);
        assert_eq!(revision(), Some((1, true)));
        assert_eq!(acks.load(std::sync::atomic::Ordering::SeqCst), 1, "exactly one acknowledgement across replays");
    }
}
