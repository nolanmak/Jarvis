//! #2873 — the Jarvis Dashboard notifications inbox table.
use augmentagent_store::web_notifications::{NewWebNotification, WebNotificationAction};
use augmentagent_store::Store;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).unwrap();
    (dir, store)
}

fn row_count(store: &Store) -> i64 {
    store
        .with_conn(|c| c.query_row("SELECT COUNT(*) FROM web_notifications", [], |r| r.get(0)))
        .unwrap()
}

fn plain<'a>(kind: &'a str, title: &'a str, body: &'a str) -> NewWebNotification<'a> {
    NewWebNotification {
        key: None,
        kind,
        title,
        body,
        actions: Vec::new(),
        link: None,
        reopen: false,
    }
}

#[test]
fn web_notify_writes_one_row_newest_first_and_counts_unread() {
    let (_dir, store) = store();
    let a = store
        .web_notify(&plain("flag", "Email flag", "first"), 1_000)
        .unwrap();
    let b = store
        .web_notify(&plain("digest", "Digest", "second"), 2_000)
        .unwrap();
    assert_eq!(row_count(&store), 2);
    let page = store.web_notifications(50, 0).unwrap();
    assert_eq!(page.iter().map(|n| n.id).collect::<Vec<_>>(), [b, a]);
    assert_eq!(page[1].kind, "flag");
    assert_eq!(page[1].title, "Email flag");
    assert_eq!(page[1].body, "first");
    assert_eq!(page[1].created_at, 1_000);
    assert!(page[1].read_at.is_none());
    assert_eq!(store.web_notifications_unread().unwrap(), 2);
    // Paging.
    let second = store.web_notifications(1, 1).unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].id, a);
}

#[test]
fn keyed_notify_updates_the_same_row_in_place() {
    let (_dir, store) = store();
    let mut n = plain("autoship", "Autoship progress", "Started #1");
    n.key = Some("autoship:wf-1");
    let first = store.web_notify(&n, 1_000).unwrap();
    store
        .web_notifications_mark_read(Some(&[first]), 1_100)
        .unwrap();
    n.body = "Opened PR #2";
    let second = store.web_notify(&n, 2_000).unwrap();
    assert_eq!(first, second);
    assert_eq!(row_count(&store), 1);
    let row = store.web_notification(first).unwrap().unwrap();
    assert_eq!(row.body, "Opened PR #2");
    assert_eq!(row.created_at, 1_000);
    assert_eq!(row.updated_at, 2_000);
    assert_eq!(row.changed_at, 2_000);
    assert_eq!(
        row.read_at,
        Some(1_100),
        "a progress edit does not re-notify"
    );

    // A reopening update (an owner alert escalating again) is unread again.
    n.reopen = true;
    n.body = "Still waiting";
    store.web_notify(&n, 3_000).unwrap();
    assert!(store
        .web_notification(first)
        .unwrap()
        .unwrap()
        .read_at
        .is_none());
}

#[test]
fn actions_round_trip_and_acting_records_the_verb() {
    let (_dir, store) = store();
    let mut n = plain("owner_alert", "Owner alert", "Call back");
    n.actions = vec![
        WebNotificationAction::new("ack", "Mark as seen", "oa:ack:a1"),
        WebNotificationAction::new("resolve", "Mark done", "oa:resolve:a1"),
    ];
    n.link = Some("https://discord.com/channels/1/2/3");
    let id = store.web_notify(&n, 1_000).unwrap();
    let row = store.web_notification(id).unwrap().unwrap();
    assert_eq!(row.actions, n.actions);
    assert_eq!(row.action("resolve").unwrap().control, "oa:resolve:a1");
    assert!(row.action("snooze").is_none());
    assert_eq!(
        row.link.as_deref(),
        Some("https://discord.com/channels/1/2/3")
    );

    assert!(store
        .web_notification_acted(id, "ack", "Marked as seen", 2_000)
        .unwrap());
    let acted = store.web_notification(id).unwrap().unwrap();
    assert_eq!(acted.acted_verb.as_deref(), Some("ack"));
    assert_eq!(acted.acted_summary.as_deref(), Some("Marked as seen"));
    assert_eq!(acted.acted_at, Some(2_000));
    assert_eq!(acted.read_at, Some(2_000), "acting marks it read");
    assert_eq!(acted.changed_at, 2_000);
    assert!(!store
        .web_notification_acted(999, "ack", "x", 2_000)
        .unwrap());
}

#[test]
fn mark_read_by_ids_or_all() {
    let (_dir, store) = store();
    let a = store.web_notify(&plain("flag", "A", "a"), 1_000).unwrap();
    let b = store.web_notify(&plain("flag", "B", "b"), 1_000).unwrap();
    let c = store.web_notify(&plain("flag", "C", "c"), 1_000).unwrap();
    assert_eq!(
        store
            .web_notifications_mark_read(Some(&[a]), 2_000)
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .web_notifications_mark_read(Some(&[a]), 2_500)
            .unwrap(),
        0,
        "already read"
    );
    assert_eq!(store.web_notifications_unread().unwrap(), 2);
    let row = store.web_notification(a).unwrap().unwrap();
    assert_eq!((row.read_at, row.changed_at), (Some(2_000), 2_000));
    assert_eq!(store.web_notifications_mark_read(None, 3_000).unwrap(), 2);
    assert_eq!(store.web_notifications_unread().unwrap(), 0);
    for id in [b, c] {
        assert_eq!(
            store.web_notification(id).unwrap().unwrap().read_at,
            Some(3_000)
        );
    }
}
