//! #2817 — loop results and reminders posted into a Jarvis Dashboard thread.
use augmentagent_store::web_chat::{WebChatError, WebLoopResolution, WebTurnStatus};
use augmentagent_store::Store;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).unwrap();
    (dir, store)
}

fn jarvis_texts(store: &Store, thread_id: &str) -> Vec<(String, String)> {
    store
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT turn_id, text FROM web_chat_messages
                 WHERE thread_id = ?1 AND role = 'jarvis' ORDER BY seq",
            )?;
            let rows = stmt
                .query_map([thread_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap()
}

#[test]
fn web_loop_post_lands_in_its_thread_as_a_done_jarvis_turn() {
    let (_dir, store) = store();
    let target = store.web_create_thread(Some("Reminders")).unwrap();
    let other = store.web_create_thread(Some("Other")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));

    let turn_id = store
        .web_post_loop_message(&target.id, "🔁 loop `abc` · check", None)
        .unwrap();

    assert_eq!(
        jarvis_texts(&store, &target.id),
        vec![(turn_id.clone(), "🔁 loop `abc` · check".to_string())]
    );
    assert!(jarvis_texts(&store, &other.id).is_empty(), "only the target thread");
    // The page's change watcher keys on web_turns.updated_at, so the post
    // must leave a finished turn row behind.
    let turn = store.web_turn(&turn_id).unwrap();
    assert_eq!(turn.status, WebTurnStatus::Done);
    assert_eq!(turn.thread_id, target.id);
    assert!(turn.updated_at > target.updated_at);
    let after = store.web_thread(&target.id).unwrap();
    assert!(after.updated_at > target.updated_at && after.changed_at > target.changed_at);
    // A plain loop result carries no reminder controls.
    assert!(matches!(
        store.web_loop_control(&turn_id),
        Err(WebChatError::TurnNotFound)
    ));
    // It does not count as an open turn and shows up in fallback history.
    assert!(store
        .web_fallback_history(&target.id, "next")
        .unwrap()
        .contains("Jarvis: 🔁 loop `abc` · check"));
}

#[test]
fn web_loop_post_to_a_missing_thread_is_refused() {
    let (_dir, store) = store();
    assert!(matches!(
        store.web_post_loop_message("nope", "hi", None),
        Err(WebChatError::ThreadNotFound)
    ));
}

#[test]
fn web_reminder_controls_close_once_and_refresh_the_thread() {
    let (_dir, store) = store();
    let thread = store.web_create_thread(None).unwrap();
    let turn_id = store
        .web_post_loop_message(&thread.id, "take meds", Some(("loop-1", 1_700_000_000_000)))
        .unwrap();
    let control = store.web_loop_control(&turn_id).unwrap();
    assert_eq!(control.thread_id, thread.id);
    assert_eq!(control.loop_id, "loop-1");
    assert_eq!(control.cycle_ms, 1_700_000_000_000);
    assert_eq!(control.resolution, None);
    let before = store.web_turn(&turn_id).unwrap().updated_at;
    std::thread::sleep(std::time::Duration::from_millis(5));

    assert!(store
        .web_close_loop_control(&turn_id, WebLoopResolution::Acknowledged)
        .unwrap());
    assert!(
        !store
            .web_close_loop_control(&turn_id, WebLoopResolution::Dismissed)
            .unwrap(),
        "a second tap changes nothing"
    );
    assert_eq!(
        store.web_loop_control(&turn_id).unwrap().resolution,
        Some(WebLoopResolution::Acknowledged)
    );
    assert!(store.web_turn(&turn_id).unwrap().updated_at > before, "SSE refresh");

    // Only the caller that won the claim writes it again: it corrects what it
    // recorded, or gives the buttons back when its own decision failed.
    store.web_amend_loop_control(&turn_id, Some(WebLoopResolution::Expired)).unwrap();
    assert_eq!(
        store.web_loop_control(&turn_id).unwrap().resolution,
        Some(WebLoopResolution::Expired)
    );
    store.web_amend_loop_control(&turn_id, None).unwrap();
    assert_eq!(store.web_loop_control(&turn_id).unwrap().resolution, None);
    assert!(
        store
            .web_close_loop_control(&turn_id, WebLoopResolution::Dismissed)
            .unwrap(),
        "reopened controls can be claimed again"
    );
    assert_eq!(WebLoopResolution::Dismissed.as_str(), "dismissed");
    assert_eq!(WebLoopResolution::Expired.as_str(), "expired");
}

#[test]
fn delaying_a_new_loop_moves_its_first_run_once() {
    let (_dir, store) = store();
    let id = store
        .create_user_loop("owner", "web", "web:t", 120, "check", None, None, None)
        .unwrap();
    let created = store.list_user_loops("owner").unwrap()[0].created_at_ms;
    assert!(store.delay_first_user_loop_run(&id, created).unwrap());
    assert_eq!(store.list_user_loops("owner").unwrap()[0].last_run_ms, Some(created));
    assert!(
        !store.delay_first_user_loop_run(&id, created + 1).unwrap(),
        "a loop that already has a run anchor keeps it"
    );
    assert_eq!(store.list_user_loops("owner").unwrap()[0].last_run_ms, Some(created));
}
