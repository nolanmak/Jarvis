// #3107 — the conversation drawer's browser glue: the deep link opens it,
// a resolve from its pending reply closes it, and focus goes back to the
// card's button.
const test = require("node:test");
const assert = require("node:assert/strict");
const { loadWebJs, makeElement } = require("./helpers/webDom");

function page({ conversation = "", button } = {}) {
  const ajax = [];
  const p = loadWebJs({
    htmx: { ajax: (method, url, opts) => ajax.push({ method, url, ...opts }) },
    queryAll: button ? { '[data-action="view-conversation"]': [button] } : {},
    setup: ({ add, body }) => {
      body.dataset.conversation = conversation;
      const drawer = add("conversation-drawer", { tagName: "DIALOG" });
      drawer.contains = (n) => n && n.inDrawer === true;
      add("conversation-panel");
    },
  });
  return { ...p, ajax, drawer: p.byId["conversation-drawer"], panel: p.byId["conversation-panel"] };
}

test("the deep link opens the drawer and loads that action's conversation", () => {
  const p = page({ conversation: "a 1/x" });
  assert.equal(p.drawer.open, true);
  assert.deepEqual(p.ajax, [{ method: "GET", url: "/web/approvals/a%201%2Fx/conversation", target: "#conversation-panel", swap: "innerHTML" }]);
  assert.match(p.panel.innerHTML, /Loading the conversation/);
  assert.match(p.panel.innerHTML, /data-action="close-conversation" aria-label="Close conversation"/);
});

test("no deep link, no drawer", () => {
  const p = page();
  assert.equal(p.drawer.open, false);
  assert.equal(p.ajax.length, 0);
});

test("a resolve from the pending reply closes the drawer and focus returns to the card's button", () => {
  let focused = 0;
  const button = { dataset: { conversationId: "a-old" }, focus() { focused++; } };
  const p = page({ conversation: "a-old", button });
  const form = makeElement("", { tagName: "FORM", inDrawer: true });
  const chip = makeElement("", { tagName: "BUTTON", inDrawer: true, closest: (sel) => (sel === ".j-convo-reply" ? form : null) });

  p.fire("htmx:afterRequest", { elt: chip, successful: false, xhr: { status: 409, getResponseHeader: () => null } });
  assert.equal(p.drawer.open, true, "a failed resolve keeps the drawer open");

  p.fire("htmx:afterRequest", { elt: chip, successful: true, xhr: { status: 200, getResponseHeader: () => null } });
  assert.equal(p.drawer.open, false);
  p.drawer.dispatch("close");
  assert.equal(focused, 1);
  assert.equal(p.panel.innerHTML, "", "the closed drawer is emptied");
});

test("Load earlier and other requests inside the drawer do not close it", () => {
  const p = page({ conversation: "a-old" });
  const more = makeElement("", { tagName: "BUTTON", inDrawer: true });
  p.fire("htmx:afterRequest", { elt: more, successful: true, xhr: { status: 200, getResponseHeader: () => null } });
  assert.equal(p.drawer.open, true);
});
