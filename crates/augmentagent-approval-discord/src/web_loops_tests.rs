//! #2817 — loops and reminders created from, and posted back to, a Jarvis
//! Dashboard thread.
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_store::Store;

use super::*;

fn tmp_store() -> (Arc<Store>, tempfile::NamedTempFile) {
    let file = tempfile::NamedTempFile::new().expect("tempfile");
    let store = Store::open(file.path()).expect("open store");
    (Arc::new(store), file)
}

/// Deterministic stand-in for the model parser.
struct RegexParser;
#[async_trait]
impl LoopCommandParser for RegexParser {
    async fn parse(&self, raw: &str, _model: Option<&str>) -> Result<ParsedLoop, String> {
        let mut parsed = parse_create_args(raw.trim_start_matches("remind me").trim())?;
        parsed.nag_until_ack = raw.contains("until I acknowledge");
        Ok(parsed)
    }
}

struct Runner;
#[async_trait]
impl LoopRunner for Runner {
    async fn run_prompt(&self, _id: &str, _owner: &str, prompt: &str, _m: Option<&str>) -> anyhow::Result<String> {
        Ok(format!("ran: {prompt}"))
    }
}

/// Records what reached the non-web surface.
#[derive(Default)]
struct OtherPoster(Mutex<Vec<String>>);
#[async_trait]
impl LoopPoster for OtherPoster {
    async fn post_to(&self, channel_ref: &str, body: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(format!("{channel_ref}|{body}"));
        Ok(())
    }
}

fn jarvis_texts(store: &Store, thread_id: &str) -> Vec<String> {
    store
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT text FROM web_chat_messages WHERE thread_id = ?1 AND role = 'jarvis' ORDER BY seq",
            )?;
            let rows = stmt.query_map([thread_id], |r| r.get(0))?.collect::<Result<Vec<String>, _>>()?;
            Ok(rows)
        })
        .unwrap()
}

fn loop_turns(store: &Store, thread_id: &str) -> Vec<String> {
    store
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT turn_id FROM web_chat_messages WHERE thread_id = ?1 AND role = 'jarvis' ORDER BY seq",
            )?;
            let rows = stmt.query_map([thread_id], |r| r.get(0))?.collect::<Result<Vec<String>, _>>()?;
            Ok(rows)
        })
        .unwrap()
}

/// Moves every loop's clock anchors back by `secs`: the scheduler reads the
/// wall clock, so shifting the stored times is the same as time passing.
fn advance_clock(store: &Store, secs: i64) {
    store
        .with_conn(|c| {
            c.execute(
                "UPDATE user_loops SET created_at_ms = created_at_ms - ?1,
                 last_run_ms = last_run_ms - ?1, expires_at_ms = expires_at_ms - ?1,
                 nag_cycle_ms = nag_cycle_ms - ?1",
                [secs * 1000],
            )?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn web_loop_refs_round_trip() {
    assert_eq!(web_loop_ref("t-1"), "web:t-1");
    assert_eq!(parse_web_loop_ref("web:t-1"), Some("t-1"));
    assert_eq!(parse_web_loop_ref("web:"), None);
    assert_eq!(parse_web_loop_ref("123456"), None);
}

#[test]
fn one_shot_reminder_phrasings_parse() {
    assert_eq!(
        parse_one_shot_reminder("remind me in 2 minutes to [Jarvis QA] check"),
        Some((120, "[Jarvis QA] check".to_string()))
    );
    assert_eq!(
        parse_one_shot_reminder("Remind me in 5m about the oven"),
        Some((300, "the oven".to_string()))
    );
    assert_eq!(
        parse_one_shot_reminder("remind me to stretch in 1 hour"),
        Some((3600, "stretch".to_string()))
    );
    assert_eq!(parse_one_shot_reminder("remind me every day at 9 to x"), None);
    assert_eq!(parse_one_shot_reminder("remind me in 2 minutes"), None, "nothing to remind");
    assert_eq!(parse_one_shot_reminder("what is in 2 minutes"), None);
}

#[tokio::test]
async fn web_text_routes_loop_commands_and_reminders_before_the_model() {
    let (store, _f) = tmp_store();
    let thread = store.web_create_thread(None).unwrap();
    let run = |text: &'static str| {
        let store = Arc::clone(&store);
        let id = thread.id.clone();
        async move { handle_web_text(Some(&store), Some(&RegexParser), "owner-1", &id, text, None).await }
    };

    assert_eq!(run("what's the weather").await, None, "plain chat goes to the model");
    assert_eq!(run("loops are nice").await, None);
    assert!(run("loop list").await.unwrap().contains("no loops"));

    let created = run("loop 5m say hi").await.unwrap();
    assert!(created.contains("created"), "{created}");
    let loops = store.list_user_loops("owner-1").unwrap();
    assert_eq!(loops.len(), 1);
    assert_eq!(loops[0].channel, "web");
    assert_eq!(loops[0].channel_ref, format!("web:{}", thread.id));
    assert_eq!(loops[0].interval_secs, 300);
    assert!(run("loop list").await.unwrap().contains(&loops[0].id));

    let reminder = run("remind me in 2 minutes to [Jarvis QA] check").await.unwrap();
    assert!(reminder.contains("[Jarvis QA] check") && reminder.contains("2m"), "{reminder}");
    let one_shot = store
        .list_user_loops("owner-1")
        .unwrap()
        .into_iter()
        .find(|l| l.prompt.contains("[Jarvis QA] check"))
        .unwrap();
    assert_eq!(one_shot.channel_ref, format!("web:{}", thread.id));
    assert!(!one_shot.nag_until_ack);

    let nag = run("remind me 1d take meds until I acknowledge").await.unwrap();
    assert!(nag.contains("created"), "{nag}");
    assert!(store.list_user_loops("owner-1").unwrap().iter().any(|l| l.nag_until_ack));

    let id = loops[0].id.clone();
    let stopped = handle_web_text(Some(&store), Some(&RegexParser), "owner-1", &thread.id, &format!("loop stop {id}"), None)
        .await
        .unwrap();
    assert!(stopped.contains("stopped"), "{stopped}");
}

#[tokio::test]
async fn web_poster_writes_into_the_loop_thread_and_routes_other_refs_on() {
    let (store, _f) = tmp_store();
    let thread = store.web_create_thread(None).unwrap();
    let other = Arc::new(OtherPoster::default());
    let poster = WebAwareLoopPoster::new(Arc::clone(&store), Some(other.clone() as Arc<dyn LoopPoster>));

    poster.post_to(&web_loop_ref(&thread.id), "result one").await.unwrap();
    poster.post_reminder(&web_loop_ref(&thread.id), "nag", "loop-9", 42).await.unwrap();
    poster.post_to("123456", "to discord").await.unwrap();

    assert_eq!(jarvis_texts(&store, &thread.id), vec!["result one", "nag"]);
    let turns = loop_turns(&store, &thread.id);
    let control = store.web_loop_control(&turns[1]).unwrap();
    assert_eq!((control.loop_id.as_str(), control.cycle_ms), ("loop-9", 42));
    assert!(store.web_loop_control(&turns[0]).is_err(), "plain results have no buttons");
    assert_eq!(*other.0.lock().unwrap(), vec!["123456|to discord".to_string()]);

    assert!(poster.post_to(&web_loop_ref("missing"), "x").await.is_err());
    let web_only = WebAwareLoopPoster::new(Arc::clone(&store), None);
    assert!(web_only.post_to("123456", "x").await.is_err(), "no other surface configured");
}

#[tokio::test]
async fn fake_clock_scheduler_fires_a_web_reminder_once_into_its_thread() {
    let (store, _f) = tmp_store();
    let thread = store.web_create_thread(None).unwrap();
    handle_web_text(Some(&store), Some(&RegexParser), "owner-1", &thread.id,
        "remind me in 2 minutes to [Jarvis QA] check", None)
        .await
        .unwrap();
    let poster = Arc::new(WebAwareLoopPoster::new(Arc::clone(&store), None));
    let scheduler = LoopScheduler::new(Arc::clone(&store), Arc::new(Runner), poster);

    scheduler.tick().await.unwrap();
    assert!(jarvis_texts(&store, &thread.id).is_empty(), "not due before two minutes");

    advance_clock(&store, 60);
    scheduler.tick().await.unwrap();
    assert!(jarvis_texts(&store, &thread.id).is_empty(), "still not due after one minute");

    advance_clock(&store, 61);
    scheduler.tick().await.unwrap();
    let posted = jarvis_texts(&store, &thread.id);
    assert_eq!(posted.len(), 1, "exactly the reminder, no expiry notice: {posted:?}");
    assert!(posted[0].contains("[Jarvis QA] check"), "{posted:?}");
    assert!(store.list_user_loops("owner-1").unwrap().is_empty(), "a one-shot stops after it fires");

    advance_clock(&store, 3600);
    scheduler.tick().await.unwrap();
    assert_eq!(jarvis_texts(&store, &thread.id).len(), 1, "never fires twice");
}

#[tokio::test]
async fn web_reminder_ack_and_dismiss_close_the_nag_cycle() {
    let (store, _f) = tmp_store();
    let thread = store.web_create_thread(None).unwrap();
    let id = store
        .create_user_loop_with_model("owner-1", "web", &web_loop_ref(&thread.id), 3600, "take meds",
            None, None, None, None, true)
        .unwrap();
    let poster = Arc::new(WebAwareLoopPoster::new(Arc::clone(&store), None));
    let scheduler = LoopScheduler::new(Arc::clone(&store), Arc::new(Runner), poster);
    scheduler.tick().await.unwrap();
    let first = loop_turns(&store, &thread.id)[0].clone();
    assert!(store.list_user_loops("owner-1").unwrap()[0].nag_cycle_ms.is_some());

    assert_eq!(resolve_web_reminder(&store, &first, false).unwrap(), WebReminderOutcome::Acknowledged);
    assert!(store.list_user_loops("owner-1").unwrap()[0].nag_cycle_ms.is_none());
    assert_eq!(
        store.web_loop_control(&first).unwrap().resolution,
        Some(augmentagent_store::web_chat::WebLoopResolution::Acknowledged)
    );
    assert_eq!(resolve_web_reminder(&store, &first, true).unwrap(), WebReminderOutcome::AlreadyHandled);

    // The next scheduled cycle nags again; Dismiss closes that one.
    advance_clock(&store, 3601);
    scheduler.tick().await.unwrap();
    let second = loop_turns(&store, &thread.id)[1].clone();
    assert_eq!(resolve_web_reminder(&store, &second, true).unwrap(), WebReminderOutcome::Dismissed);
    assert!(store.list_user_loops("owner-1").unwrap()[0].nag_cycle_ms.is_none());

    // A stale button (the loop was stopped) is closed without touching the loop.
    advance_clock(&store, 3601);
    scheduler.tick().await.unwrap();
    let third = loop_turns(&store, &thread.id)[2].clone();
    assert!(store.stop_user_loop("owner-1", &id).unwrap());
    assert_eq!(resolve_web_reminder(&store, &third, false).unwrap(), WebReminderOutcome::AlreadyHandled);
    assert_eq!(
        store.web_loop_control(&third).unwrap().resolution,
        Some(augmentagent_store::web_chat::WebLoopResolution::Expired)
    );
    assert!(resolve_web_reminder(&store, "no-such-turn", false).is_err());
}

/// Acknowledge and Dismiss racing for the same post: one of them decides it,
/// and that decision is what the loop, the log and the thread all show — the
/// loser must not record a second, conflicting decision, nor overwrite a
/// successful acknowledgement with `expired`.
#[tokio::test]
async fn concurrent_web_reminder_controls_leave_exactly_one_decision() {
    use augmentagent_store::web_chat::WebLoopResolution;
    let (store, _f) = tmp_store();
    let thread = store.web_create_thread(None).unwrap();
    store
        .create_user_loop_with_model("owner-1", "web", &web_loop_ref(&thread.id), 3600, "take meds",
            None, None, None, None, true)
        .unwrap();
    let poster = Arc::new(WebAwareLoopPoster::new(Arc::clone(&store), None));
    let scheduler = LoopScheduler::new(Arc::clone(&store), Arc::new(Runner), poster);
    scheduler.tick().await.unwrap();
    let turn = loop_turns(&store, &thread.id)[0].clone();

    let outcomes: Vec<WebReminderOutcome> = [false, true]
        .map(|dismissed| {
            let store = Arc::clone(&store);
            let turn = turn.clone();
            std::thread::spawn(move || resolve_web_reminder(&store, &turn, dismissed).unwrap())
        })
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();

    let decided: Vec<WebReminderOutcome> =
        outcomes.iter().copied().filter(|o| *o != WebReminderOutcome::AlreadyHandled).collect();
    assert_eq!(decided.len(), 1, "exactly one request decides: {outcomes:?}");
    let expected = match decided[0] {
        WebReminderOutcome::Acknowledged => WebLoopResolution::Acknowledged,
        _ => WebLoopResolution::Dismissed,
    };
    assert_eq!(
        store.web_loop_control(&turn).unwrap().resolution,
        Some(expected),
        "the post shows what the winner did, not `expired`"
    );
    assert!(store.list_user_loops("owner-1").unwrap()[0].nag_cycle_ms.is_none());
    let logged: i64 = store
        .with_conn(|c| {
            c.query_row("SELECT COUNT(*) FROM approval_history WHERE kind = 'loop_reminder'", [], |r| r.get(0))
        })
        .unwrap();
    assert_eq!(logged, 1, "the loser records no conflicting decision");
}
