//! #2798 — `augmentagent crm mcp`: tool schemas, write rules and the
//! owner flag that alone unlocks `romantic`.

use augmentagent_wiki::crm_contacts::Audience;
use augmentagent_wiki::crm_mcp::{tool_schemas, CrmServer};
use chrono::NaiveDate;
use serde_json::{json, Value};

const PAGE: &str = "---
kind: person
tags: [coworker]
tags_user: [friend, romantic]
strength:
  score: 70
  computed: 2026-11-28
  days_since_last: 45
---

# Robin Fixture
";

fn server(audience: Audience) -> (tempfile::TempDir, CrmServer) {
    let d = tempfile::tempdir().unwrap();
    let people = d.path().join("people");
    std::fs::create_dir_all(&people).unwrap();
    std::fs::write(people.join("robin-fixture.md"), PAGE).unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 11, 28).unwrap();
    let s = CrmServer::new(d.path().to_path_buf(), audience).with_today(today);
    (d, s)
}

fn call(s: &CrmServer, name: &str, args: Value) -> Value {
    s.dispatch(&json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":name,"arguments":args}}))
}

fn text(resp: &Value) -> String {
    resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn is_error(resp: &Value) -> bool {
    resp["result"]["isError"] == true
}

#[test]
fn lists_exactly_the_six_tools_with_object_schemas() {
    let tools = tool_schemas(Audience::Shared);
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec![
            "search_people",
            "get_person",
            "list_drifting",
            "set_tags",
            "add_note",
            "log_interaction"
        ]
    );
    for t in &tools {
        assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
        assert!(t["description"].as_str().unwrap().len() > 10);
    }
    let req =
        |n: &str| tools.iter().find(|t| t["name"] == n).unwrap()["inputSchema"]["required"].clone();
    assert_eq!(req("search_people"), json!(["query"]));
    assert_eq!(req("get_person"), json!(["slug"]));
    assert_eq!(req("list_drifting"), json!([]));
    assert_eq!(req("set_tags"), json!(["slug", "tags_user"]));
    assert_eq!(req("add_note"), json!(["slug", "text"]));
    assert_eq!(req("log_interaction"), json!(["slug", "kind", "date"]));
}

#[test]
fn tag_enum_offers_romantic_only_with_owner_flag() {
    let enum_of = |a: Audience| {
        let tools = tool_schemas(a);
        let t = tools
            .iter()
            .find(|t| t["name"] == "set_tags")
            .unwrap()
            .clone();
        t["inputSchema"]["properties"]["tags_user"]["items"]["enum"].clone()
    };
    assert!(!enum_of(Audience::Shared)
        .as_array()
        .unwrap()
        .contains(&json!("romantic")));
    assert!(enum_of(Audience::Owner)
        .as_array()
        .unwrap()
        .contains(&json!("romantic")));
    for a in [Audience::Shared, Audience::Owner] {
        let e = enum_of(a);
        let e = e.as_array().unwrap();
        assert!(e.contains(&json!("family")), "{a:?}");
        assert!(e.contains(&json!("tech-friend")), "{a:?}");
    }
}

#[test]
fn initialize_and_list_follow_mcp() {
    let (_d, s) = server(Audience::Shared);
    let init = s.dispatch(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    assert_eq!(init["result"]["capabilities"]["tools"], json!({}));
    assert_eq!(init["id"], 1);
    let list = s.dispatch(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 6);
    let bad = s.dispatch(&json!({"jsonrpc":"2.0","id":3,"method":"nope"}));
    assert_eq!(bad["error"]["code"], -32601);
}

#[test]
fn default_server_strips_romantic_from_every_read() {
    let (_d, s) = server(Audience::Shared);
    for (name, args) in [
        ("get_person", json!({"slug":"robin-fixture"})),
        ("search_people", json!({"query":""})),
        ("list_drifting", json!({})),
    ] {
        let r = call(&s, name, args);
        assert!(!is_error(&r), "{name}: {r}");
        assert!(text(&r).contains("robin-fixture"), "{name}: {r}");
        assert!(!r.to_string().contains("romantic"), "{name} leaked: {r}");
    }
    let r = call(&s, "search_people", json!({"query":"","tags":["romantic"]}));
    assert!(is_error(&r));
}

#[test]
fn owner_server_returns_romantic() {
    let (_d, s) = server(Audience::Owner);
    let r = call(&s, "get_person", json!({"slug":"robin-fixture"}));
    assert!(text(&r).contains("romantic"));
}

#[test]
fn set_tags_writes_only_tags_user() {
    let (d, s) = server(Audience::Shared);
    let r = call(
        &s,
        "set_tags",
        json!({"slug":"robin-fixture","tags_user":["investor"]}),
    );
    assert!(!is_error(&r), "{r}");
    let page = std::fs::read_to_string(d.path().join("people/robin-fixture.md")).unwrap();
    assert!(
        page.contains("tags_user: [investor, romantic]\n"),
        "hidden romantic kept: {page}"
    );
    assert!(page.contains("tags: [coworker]\n"));
    assert!(page.contains("score: 70\n"));
    assert!(
        !r.to_string().contains("romantic"),
        "response stays stripped: {r}"
    );

    let r = call(
        &s,
        "set_tags",
        json!({"slug":"robin-fixture","tags_user":["romantic"]}),
    );
    assert!(is_error(&r));
    let r = call(
        &s,
        "set_tags",
        json!({"slug":"robin-fixture","tags_user":["vip"]}),
    );
    assert!(is_error(&r));
}

#[test]
fn note_and_interaction_append_sections() {
    let (d, s) = server(Audience::Shared);
    assert!(!is_error(&call(
        &s,
        "add_note",
        json!({"slug":"robin-fixture","text":"Likes trail running"})
    )));
    assert!(!is_error(&call(
        &s,
        "log_interaction",
        json!({"slug":"robin-fixture","kind":"call","date":"2026-11-27"})
    )));
    let page = std::fs::read_to_string(d.path().join("people/robin-fixture.md")).unwrap();
    assert!(
        page.contains("## Notes\n\n- 2026-11-28: Likes trail running\n"),
        "{page}"
    );
    assert!(
        page.contains("## Interactions\n\n- 2026-11-27: call\n"),
        "{page}"
    );
}

#[test]
fn writes_refuse_unknown_or_escaping_slugs_and_never_create_pages() {
    let (d, s) = server(Audience::Owner);
    for slug in ["../../etc/passwd", "nobody", ""] {
        let r = call(&s, "add_note", json!({"slug":slug,"text":"x"}));
        assert!(is_error(&r), "{slug}: {r}");
    }
    assert!(!d.path().join("people/nobody.md").exists());
    let r = call(
        &s,
        "log_interaction",
        json!({"slug":"robin-fixture","kind":"call"}),
    );
    assert!(is_error(&r), "missing date is refused");
}

#[test]
fn serve_io_answers_requests_and_skips_notifications() {
    let (_d, s) = server(Audience::Shared);
    let input = concat!(
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        "\n",
    );
    let mut out = Vec::new();
    s.serve_io(&mut input.as_bytes(), &mut out).unwrap();
    let lines: Vec<_> = std::str::from_utf8(&out).unwrap().lines().collect();
    assert_eq!(lines.len(), 1);
    let v: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(v["id"], 1);
}

#[test]
fn roles_show_in_results_and_filter_search_people() {
    let (d, s) = server(Audience::Shared);
    std::fs::write(
        d.path().join("people/sky-fixture.md"),
        "---\nkind: person\ntags: [friend, tech-friend]\nroles: [engineer, founder, ninja]\n---\n# Sky Fixture\n",
    )
    .unwrap();
    let schema = tool_schemas(Audience::Shared);
    let search_tool = schema
        .iter()
        .find(|t| t["name"] == "search_people")
        .unwrap();
    let roles = search_tool["inputSchema"]["properties"]["role"]["enum"]
        .as_array()
        .unwrap();
    assert_eq!(roles.len(), 13);
    assert!(roles.contains(&json!("sales-gtm")));

    let body = |r: &Value| -> Value { serde_json::from_str(&text(r)).unwrap() };
    let r = call(&s, "get_person", json!({"slug":"sky-fixture"}));
    assert_eq!(body(&r)["roles"], json!(["engineer", "founder"]));

    let r = call(&s, "search_people", json!({"query":"","role":"founder"}));
    let v = body(&r);
    assert_eq!(v["total"], 1);
    assert_eq!(v["results"][0]["slug"], "sky-fixture");
    assert_eq!(v["results"][0]["roles"], json!(["engineer", "founder"]));

    let r = call(&s, "search_people", json!({"query":"","role":"designer"}));
    assert_eq!(body(&r)["total"], 0);
    let r = call(&s, "search_people", json!({"query":"","role":"ninja"}));
    assert!(is_error(&r));
    assert!(text(&r).contains("unknown role"), "{r}");
}

// #3094 — reads, writes and search hits are reported as wiki touches.
#[test]
fn reports_page_touches() {
    use augmentagent_wiki::touch::{TouchEvent, TouchKind};
    use std::sync::{Arc, Mutex};
    let (_d, s) = server(Audience::Owner);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let s = s.with_touch_sink(move |e| sink.lock().unwrap().push(e));
    call(&s, "search_people", json!({"query": "robin"}));
    call(&s, "get_person", json!({"slug": "robin-fixture"}));
    call(&s, "add_note", json!({"slug": "robin-fixture", "text": "met for coffee"}));
    let touch = |kind| TouchEvent::new("people/robin-fixture.md", kind, "crm_mcp");
    assert_eq!(
        *seen.lock().unwrap(),
        [touch(TouchKind::SearchHit), touch(TouchKind::Read), touch(TouchKind::Write)]
    );
}
