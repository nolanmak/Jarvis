//! #3091: the Discord live status, with a stub Discord poster and a stub
//! TabAgent bridge. No real Discord or TabAgent is used.
use super::*;
use std::sync::Mutex;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 1, 2, 3, 0xff, 0xd9];

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn frame(path: &str) -> LiveEvent {
    LiveEvent::Frame { data: b64(JPEG), origin: "https://example.com".into(), path: path.into() }
}

fn step(tool: &str, action: Option<&str>) -> LiveEvent {
    LiveEvent::Step { tool: tool.into(), action: action.map(str::to_string) }
}

#[derive(Debug, Clone)]
struct Call {
    at: Instant,
    kind: &'static str,
    message: u64,
    content: String,
    jpeg: bool,
}

/// Records every call; answers from `script` (by call index) or Ok.
#[derive(Default)]
struct StubPoster {
    calls: Mutex<Vec<Call>>,
    script: Mutex<Vec<Option<PostError>>>,
}

impl StubPoster {
    fn with_script(script: Vec<Option<PostError>>) -> Arc<Self> {
        Arc::new(Self { calls: Mutex::default(), script: Mutex::new(script) })
    }
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
    fn answer(&self, call: Call) -> Option<PostError> {
        let mut calls = self.calls.lock().unwrap();
        let index = calls.len();
        calls.push(call);
        self.script.lock().unwrap().get(index).cloned().flatten()
    }
}

#[async_trait]
impl LivePoster for StubPoster {
    async fn post(&self, content: &str, jpeg: Option<Vec<u8>>) -> Result<u64, PostError> {
        let call = Call { at: Instant::now(), kind: "post", message: 0, content: content.into(), jpeg: jpeg.is_some() };
        match self.answer(call) {
            Some(error) => Err(error),
            None => Ok(777),
        }
    }
    async fn edit(&self, message: u64, content: &str, jpeg: Option<Vec<u8>>) -> Result<(), PostError> {
        let call = Call { at: Instant::now(), kind: "edit", message, content: content.into(), jpeg: jpeg.is_some() };
        match self.answer(call) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

fn links() -> Links {
    Links::for_message("https://dash.example", "1234567890")
}

/// Feed `events` (each after its delay), then end the turn after `turn_ms`.
async fn run(poster: Arc<StubPoster>, events: Vec<(u64, LiveEvent)>, turn_ms: u64) -> Option<u64> {
    let (tx, rx) = mpsc::channel(64);
    let done = CancellationToken::new();
    let driver = tokio::spawn(drive(rx, done.clone(), poster, links()));
    let start = Instant::now();
    for (at_ms, event) in events {
        sleep_until(start + Duration::from_millis(at_ms)).await;
        // The driver may have stopped already (a refused first post).
        let _ = tx.send(event).await;
    }
    sleep_until(start + Duration::from_millis(turn_ms)).await;
    done.cancel();
    driver.await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn one_message_per_turn_edited_at_most_every_four_seconds() {
    let poster = StubPoster::with_script(vec![]);
    // A frame every second and a step every 3 s for 20 s.
    let mut events = Vec::new();
    for second in 0..20u64 {
        events.push((second * 1000, frame("/book")));
        if second % 3 == 0 {
            events.push((second * 1000 + 10, step("act.click", Some("click"))));
        }
    }
    let id = run(poster.clone(), events, 21_000).await;
    assert_eq!(id, Some(777));
    let calls = poster.calls();
    assert_eq!(calls.iter().filter(|c| c.kind == "post").count(), 1, "one message per turn");
    assert_eq!(calls[0].kind, "post");
    assert!(calls[0].jpeg, "the first post carries the frame");
    assert!(calls[0].content.starts_with("🔴 Live · "), "{}", calls[0].content);
    assert!(calls[0].content.contains("`example.com/book`"));
    assert!(calls[0].content.contains("<https://dash.example/web/discord-turns/1234567890?live=1>"));
    for pair in calls.windows(2) {
        assert!(pair[1].at - pair[0].at >= EDIT_EVERY, "calls {:?} apart", pair[1].at - pair[0].at);
    }
    assert!(calls[1..].iter().all(|c| c.kind == "edit" && c.message == 777));
    // About one edit per 4 s, not one per frame.
    assert!(calls.len() <= 7, "{} calls", calls.len());
    let last = calls.last().unwrap();
    assert!(last.content.starts_with("Done · 7 steps · `example.com/book`"), "{}", last.content);
    assert!(last.content.contains("Replay: <https://dash.example/web/discord-turns/1234567890>"));
    assert!(last.jpeg, "the final edit keeps the last frame");
}

#[tokio::test(start_paused = true)]
async fn a_429_waits_for_retry_after() {
    // The first edit is rate limited for 10 s.
    let poster = StubPoster::with_script(vec![None, Some(PostError::RateLimited(Duration::from_secs(10)))]);
    let mut events = vec![(0, step("nav.goto", None))];
    for second in 1..30u64 {
        events.push((second * 1000, frame("/")));
    }
    run(poster.clone(), events, 30_000).await;
    let calls = poster.calls();
    assert_eq!(calls[0].kind, "post");
    assert_eq!(calls[1].kind, "edit");
    let wait = calls[2].at - calls[1].at;
    assert!(wait >= Duration::from_secs(10), "retried after {wait:?}");
    assert!(calls[1..].iter().all(|c| c.kind == "edit"), "a 429 never makes a second message");
}

#[tokio::test(start_paused = true)]
async fn the_final_edit_waits_for_the_cadence_and_a_429() {
    let poster = StubPoster::with_script(vec![None, Some(PostError::RateLimited(Duration::from_secs(7)))]);
    run(poster.clone(), vec![(0, frame("/a")), (100, step("act.type", Some("type")))], 1_000).await;
    let calls = poster.calls();
    assert_eq!(calls.len(), 3);
    assert!(calls[1].at - calls[0].at >= EDIT_EVERY);
    assert!(calls[2].at - calls[1].at >= Duration::from_secs(7));
    assert!(calls[2].content.starts_with("Done · 1 step · "), "{}", calls[2].content);
}

#[tokio::test(start_paused = true)]
async fn nothing_is_sent_for_a_turn_without_browser_activity() {
    let poster = StubPoster::with_script(vec![]);
    let id = run(poster.clone(), vec![(0, LiveEvent::Status { state: "waiting".into() })], 30_000).await;
    assert_eq!(id, None);
    assert!(poster.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_refused_first_post_stops_the_status() {
    let poster = StubPoster::with_script(vec![Some(PostError::Failed("Missing Permissions".into()))]);
    let events = (0..20u64).map(|s| (s * 1000, frame("/x"))).collect();
    let id = run(poster.clone(), events, 21_000).await;
    assert_eq!(id, None);
    assert_eq!(poster.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn placeholders_show_the_origin_only() {
    let poster = StubPoster::with_script(vec![]);
    run(poster.clone(), vec![(0, frame("")), (10, step("page.text", None))], 100).await;
    let calls = poster.calls();
    assert!(calls[0].content.contains("· `example.com`\n"), "{}", calls[0].content);
    let mut status = Status::default();
    status.apply(frame("/account/settings"));
    status.apply(LiveEvent::Status { state: "placeholder".into() });
    assert!(status.live_text(&links()).contains("`example.com`"));
}

#[test]
fn captions_follow_the_live_view_rules() {
    assert_eq!(caption("https://example.com", "/book/table", false), "example.com/book/table");
    assert_eq!(caption("https://example.com", "/a?q=secret#frag", false), "example.com/a");
    assert_eq!(caption("https://example.com", "/orders/123456789/edit", false), "example.com/orders/…/edit");
    assert_eq!(caption("https://example.com", "/x/0190a1b2-c3d4-7e5f", false), "example.com/x/…");
    assert_eq!(caption("https://example.com", &format!("/{}", "a".repeat(30)), false), "example.com/…");
    assert_eq!(caption("https://example.com", "/a`b", false), "example.com/ab");
    assert_eq!(caption("https://example.com", "/any/path", true), "example.com");
    assert_eq!(caption("javascript:alert(1)", "/x", false), "a page/x");
    let long = caption("https://example.com", &"/seg".repeat(40), false);
    assert_eq!(long.chars().count(), CAPTION_MAX);
    assert!(long.ends_with('…'));
}

#[test]
fn steps_show_tool_and_action_without_anything_else() {
    let mut status = Status::default();
    status.apply(step("act.click", Some("click")));
    assert!(status.live_text(&links()).starts_with("🔴 Live · act.click click · "));
    status.apply(step("form.fill", Some("form.fill")));
    assert!(status.live_text(&links()).starts_with("🔴 Live · form.fill · "));
    status.apply(step("act.type`@everyone", Some("<@1>")));
    let text = status.live_text(&links());
    assert!(text.starts_with("🔴 Live · act.typeeveryone 1 · "), "{text}");
    assert!(!text.contains('@'), "{text}");
    assert_eq!(status.steps(), 3);
}

#[test]
fn the_flag_is_off_unless_exactly_one() {
    assert!(enabled(&|_| Some("1".into())));
    assert!(!enabled(&|_| None));
    assert!(!enabled(&|_| Some("true".into())));
    assert!(!enabled(&|_| Some("0".into())));
}

#[test]
fn links_come_from_the_dashboard_base() {
    let l = Links::for_message("https://dash.example/", "42");
    assert_eq!(l.live, "https://dash.example/web/discord-turns/42?live=1");
    assert_eq!(l.replay, "https://dash.example/web/discord-turns/42");
}

#[test]
fn sse_parsing_and_events() {
    let mut parser = SseParser::default();
    assert_eq!(parser.feed(b"event: st").unwrap(), vec![]);
    let got = parser.feed(b"ep\r\ndata: {\"tool\":\"act.click\"}\r\n\r\n: ping\n\n").unwrap();
    assert_eq!(got, vec![("step".to_string(), "{\"tool\":\"act.click\"}".to_string())]);
    assert_eq!(parse_event("step", &got[0].1), Some(step("act.click", None)));
    assert_eq!(parse_event("end", r#"{"seq":1,"reason":"session-ended"}"#), Some(LiveEvent::Ended));
    assert_eq!(parse_event("end", r#"{"seq":1,"reason":"timeout"}"#), None);
    assert_eq!(parse_event("frame", r#"{"format":"png","data":"x"}"#), None);
    assert_eq!(parse_event("bogus", "{}"), None);
    let big = vec![b'x'; MAX_EVENT_BYTES + 1];
    assert!(SseParser::default().feed(&big).is_none());
}

// --- start: the flag, the turn and the stream ---

fn discord_ctx() -> AuditCtx {
    let mut ctx = AuditCtx::empty();
    ctx.channel_id = Some(serenity::model::id::ChannelId::new(42));
    ctx.session_id = "42:1234567890".into();
    ctx.owner_authorized = true;
    ctx
}

fn private_token(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let file = dir.join("tabagent.token");
    std::fs::write(&file, ["bridge", "token", "for", "tests"].join("-")).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    file
}

fn env(url: &str, token: &std::path::Path, flag: Option<&str>) -> impl Fn(&str) -> Option<String> {
    let url = url.to_string();
    let token = token.display().to_string();
    let flag = flag.map(str::to_string);
    move |name: &str| match name {
        FLAG_ENV => flag.clone(),
        crate::tabagent_tool::URL_ENV => Some(url.clone()),
        crate::tabagent_tool::TOKEN_FILE_ENV => Some(token.clone()),
        _ => None,
    }
}

#[tokio::test]
async fn nothing_starts_when_the_flag_is_off_or_the_turn_is_not_from_discord() {
    let dir = tempfile::tempdir().unwrap();
    let token = private_token(dir.path());
    let poster = StubPoster::with_script(vec![]);
    let on = env("http://127.0.0.1:9", &token, Some("1"));
    let off = env("http://127.0.0.1:9", &token, None);
    assert!(start_with(&discord_ctx(), true, &off, "https://dash.example", poster.clone()).is_none(), "flag off");
    assert!(start_with(&discord_ctx(), false, &on, "https://dash.example", poster.clone()).is_none(), "no TabAgent tools");
    let web = crate::web_turn_runner::web_audit_ctx("thread-1", "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b");
    assert!(start_with(&web, true, &on, "https://dash.example", poster.clone()).is_none(), "a web turn");
    let mut stranger = discord_ctx();
    stranger.owner_authorized = false;
    assert!(start_with(&stranger, true, &on, "https://dash.example", poster.clone()).is_none(), "not the owner");
    let mut voice = discord_ctx();
    voice.session_id = "42:voice-start-9".into();
    assert!(start_with(&voice, true, &on, "https://dash.example", poster.clone()).is_none(), "not a message turn");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(poster.calls().is_empty());
}

#[tokio::test]
async fn a_discord_turn_reads_its_run_and_posts_then_finishes() {
    let bridge = MockServer::start().await;
    let body = [
        "event: status\ndata: {\"seq\":1,\"state\":\"live\"}\n\n".to_string(),
        format!(
            "event: frame\ndata: {{\"seq\":2,\"ts\":1,\"tabId\":7,\"origin\":\"https://example.com\",\"path\":\"/book\",\"title\":\"Book\",\"w\":1,\"h\":1,\"format\":\"jpeg\",\"data\":\"{}\"}}\n\n",
            b64(JPEG)
        ),
        ": unchanged\n\n".to_string(),
        "event: step\ndata: {\"seq\":3,\"ts\":2,\"tool\":\"act.click\",\"action\":\"click\",\"outcome\":\"ok\"}\n\n".to_string(),
        "event: end\ndata: {\"seq\":4,\"reason\":\"session-ended\"}\n\n".to_string(),
    ]
    .concat();
    Mock::given(method("GET"))
        .and(path("/v1/live"))
        .and(query_param("run", "discord:1234567890"))
        .and(query_param("fps", "1"))
        .and(query_param("format", "jpeg"))
        .and(header("authorization", format!("Bearer {}", ["bridge", "token", "for", "tests"].join("-")).as_str()))
        .respond_with(ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(body))
        .expect(1)
        .mount(&bridge)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let token = private_token(dir.path());
    let poster = StubPoster::with_script(vec![]);
    let lookup = env(&bridge.uri(), &token, Some("1"));
    let guard = start_with(&discord_ctx(), true, &lookup, "https://dash.example", poster.clone()).expect("started");
    for _ in 0..100 {
        if !poster.calls().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let calls = poster.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].kind, "post");
    assert!(calls[0].jpeg);
    // The turn ends: the status becomes "Done" (after the 4 s cadence).
    drop(guard);
    for _ in 0..300 {
        if poster.calls().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let calls = poster.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[1].content.starts_with("Done · 1 step · `example.com/book`"), "{}", calls[1].content);
    assert!(calls[1].at - calls[0].at >= EDIT_EVERY);
}

#[tokio::test]
async fn a_refused_stream_stops_without_posting() {
    let bridge = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/live"))
        .respond_with(ResponseTemplate::new(403).set_body_string(r#"{"ok":false,"error":{"code":"PERMISSION_DENIED"}}"#))
        .expect(1)
        .mount(&bridge)
        .await;
    let (tx, mut rx) = mpsc::channel(4);
    let done = CancellationToken::new();
    let base = reqwest::Url::parse(&bridge.uri()).unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        read_stream(base, "t".into(), "discord:1".into(), tx, done),
    )
    .await
    .expect("a 403 stops the reader");
    assert!(rx.recv().await.is_none());
}
