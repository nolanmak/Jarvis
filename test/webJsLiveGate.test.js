// #3210 — web.js marks a running turn's Live panel ready and attaches the
// stream only once the turn's activity shows it used the browser.
const test = require("node:test");
const assert = require("node:assert/strict");
const { loadWebJs, makeElement } = require("./helpers/webDom");

// web.js builds step rows with document.createElement; the fake DOM's elements
// don't nest, so hand it rows that answer the selectors patchStep uses.
function stepRow() {
  const result = makeElement("", { lastChild: makeElement() });
  const q = {};
  for (const sel of [".j-step-icon", ".j-step-title", ".j-step-time", ".j-step-detail"]) q[sel] = makeElement();
  q[".j-step-result"] = result;
  return makeElement("", { query: q });
}

function setup(responses) {
  const stream = makeElement("", { dataset: { liveStream: "/web/turns/t/live" }, hidden: true });
  const panel = makeElement("live", {
    dataset: { activity: "/activity" },
    isConnected: true,
    query: { ".j-steps": makeElement(), ".j-live-phase": makeElement(), ".j-live-stats": makeElement(), ".j-stream": stream },
  });
  const attached = [];
  const w = loadWebJs({
    queryAll: { "[data-live]": [panel] },
    fetch: async () => ({ ok: true, json: async () => responses.shift() }),
  });
  w.document.createElement = (tagName) => (tagName === "li" ? stepRow() : makeElement("", { tagName }));
  w.window.jarvisLive = { attach: (el) => attached.push(el) };
  return { ...w, stream, panel, attached };
}
const tick = () => new Promise((resolve) => setImmediate(resolve));
const step = (group) => ({ id: "s-" + group, kind: "tool", group, status: "done", title: group, at: 1, endAt: 2 });

test("a running turn without browser activity keeps the Live panel hidden and unattached", async () => {
  const w = setup([
    { status: "running", phase: "Working", steps: [step("memory")], browser: null },
  ]);
  await tick();
  assert.equal(w.stream.hidden, true);
  assert.equal(w.stream.dataset.liveReady, undefined);
  assert.deepEqual(w.attached, []);
});

test("a browser step makes the panel ready and attaches it once", async () => {
  const w = setup([
    { status: "running", phase: "Working", steps: [], browser: null },
    { status: "running", phase: "Working", steps: [step("browser")], browser: null },
    { status: "running", phase: "Working", steps: [step("browser")], browser: { label: "Live", frameUrl: null, recording: true, steps: 1 } },
  ]);
  await tick();
  assert.deepEqual(w.attached, []);
  w.timers.filter((t) => t.ms === 1500).at(-1).fn();
  await tick();
  assert.deepEqual(w.attached, [w.stream]);
  assert.equal(w.stream.dataset.liveReady, "1");
  assert.equal(w.stream.hidden, false);
  assert.equal(w.stream.dataset.liveRecorded, undefined, "no recording yet");
  w.timers.filter((t) => t.ms === 1500).at(-1).fn();
  await tick();
  assert.equal(w.attached.length, 1);
  assert.equal(w.stream.dataset.liveRecorded, "1");
});
