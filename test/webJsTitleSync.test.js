// #2860: after a header refresh changes the thread title, the rename box and
// document.title follow it.
const test = require("node:test");
const assert = require("node:assert/strict");
const { loadWebJs } = require("./helpers/webDom");

function page(title) {
  return loadWebJs({
    title: "New thread · Jarvis",
    setup: ({ add }) => {
      add("thread-header", { tagName: "HEADER" }).dataset.title = title;
      add("rename-dialog", { tagName: "DIALOG" });
      add("rename-title", { tagName: "INPUT", value: "New thread" });
    },
  });
}

for (const event of ["htmx:oobAfterSwap", "htmx:afterSwap"]) {
  test(`${event} of the header syncs the rename box and tab title`, () => {
    const p = page("Trip to Lisbon");
    p.fire(event, { target: p.byId["thread-header"], elt: p.byId["thread-header"] });
    assert.equal(p.byId["rename-title"].value, "Trip to Lisbon");
    assert.equal(p.document.title, "Trip to Lisbon · Jarvis");
  });
}

test("an open rename box is not overwritten while the owner types", () => {
  const p = page("Auto title");
  p.byId["rename-dialog"].open = true;
  p.byId["rename-title"].value = "My own ti";
  p.fire("htmx:oobAfterSwap", { target: p.byId["thread-header"], elt: p.byId["thread-header"] });
  assert.equal(p.byId["rename-title"].value, "My own ti");
  assert.equal(p.document.title, "Auto title · Jarvis");
});

test("no thread open leaves the tab title alone", () => {
  const p = loadWebJs({ title: "Jarvis", setup: ({ add }) => add("thread-header", { tagName: "HEADER" }) });
  p.fire("htmx:oobAfterSwap", { target: p.byId["thread-header"], elt: p.byId["thread-header"] });
  assert.equal(p.document.title, "Jarvis");
});
