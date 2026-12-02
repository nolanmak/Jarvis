//! Touch reporting for page reads and searches (#3094).
use std::cell::RefCell;

use crate::reader::read_page;
use crate::search::search_touching;
use crate::touch::{TouchEvent, TouchKind};

#[test]
fn read_emits_touch() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("people")).unwrap();
    std::fs::write(root.path().join("people/sam.md"), "# Sam\n").unwrap();
    let seen = RefCell::new(Vec::new());
    let sink = |e: TouchEvent| seen.borrow_mut().push(e);

    let text = read_page(
        &root.path().join("people/sam.md"),
        "people/sam.md",
        "wiki_ask",
        &sink,
    )
    .unwrap();
    assert_eq!(text, "# Sam\n");
    assert_eq!(
        *seen.borrow(),
        [TouchEvent::new(
            "people/sam.md",
            TouchKind::Read,
            "wiki_ask"
        )]
    );

    // A missing page is an error and reports nothing.
    assert!(read_page(
        &root.path().join("people/x.md"),
        "people/x.md",
        "wiki_ask",
        &sink
    )
    .is_err());
    assert_eq!(seen.borrow().len(), 1);
}

#[test]
fn failing_sink_never_fails_a_read_or_search() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("people")).unwrap();
    std::fs::write(root.path().join("people/sam.md"), "# Sam cobalt\n").unwrap();
    let sink = |_: TouchEvent| panic!("store unavailable");
    let text = read_page(
        &root.path().join("people/sam.md"),
        "people/sam.md",
        "a",
        &sink,
    );
    assert_eq!(text.unwrap(), "# Sam cobalt\n");
    let hits = search_touching(root.path(), "cobalt", "a", &sink).unwrap();
    assert_eq!(hits.paths, ["people/sam.md"]);
}

#[test]
fn search_reports_at_most_ten_hits() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("projects")).unwrap();
    for i in 0..15 {
        std::fs::write(root.path().join(format!("projects/p{i:02}.md")), "cobalt").unwrap();
    }
    let seen = RefCell::new(Vec::new());
    let sink = |e: TouchEvent| seen.borrow_mut().push(e);
    let result = search_touching(root.path(), "cobalt", "loop:7", &sink).unwrap();
    assert_eq!(result.paths.len(), 15);
    let seen = seen.into_inner();
    assert_eq!(seen.len(), 10);
    assert!(seen
        .iter()
        .all(|e| e.kind == TouchKind::SearchHit && e.actor == "loop:7"));
    assert_eq!(seen[0].path, result.paths[0]);
}
