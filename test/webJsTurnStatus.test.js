const test = require("node:test");
const assert = require("node:assert/strict");
const { loadWebJs, makeElement } = require("./helpers/webDom");

test("a turn reconciles from queued to working to done without SSE, and retries a missed log refresh", async () => {
  const label = makeElement();
  const pill = makeElement("", { query: { "[data-turn-label]": label } });
  pill.classList.add("j-pill-queued");
  const controls = [makeElement(), makeElement()];
  const removed = [];
  for (const el of controls) el.remove = () => removed.push(el);
  const row = makeElement("", {
    dataset: { status: "queued" },
    query: { ".j-pill": pill },
    queryAll: { "[data-turn-cancel], .j-turn-clock": controls },
  });
  const panel = makeElement("live", {
    dataset: { activity: "/activity" },
    isConnected: true,
    closest: (selector) => selector === ".j-turn" ? row : null,
    query: { ".j-steps": makeElement(), ".j-live-phase": makeElement(), ".j-live-stats": makeElement() },
  });
  const responses = [
    { status: "running", phase: "Waiting for you to finish in the browser", steps: [] },
    { status: "done", phase: "Done", steps: [] },
  ];
  const refreshes = [];
  const { timers } = loadWebJs({
    setup: ({ add }) => add("log"),
    queryAll: { "[data-live]": [panel], "#log": [makeElement("log")] },
    fetch: async () => ({ ok: true, json: async () => responses.shift() }),
    trigger: (el, event) => refreshes.push([el.id, event]),
  });
  const tick = () => new Promise((resolve) => setImmediate(resolve));
  await tick();
  assert.equal(label.textContent, "Working");
  assert.equal(panel.query[".j-live-phase"].textContent, "Waiting for you to finish in the browser");
  assert.ok(pill.classList.contains("j-pill-running"));
  timers.find((timer) => timer.ms === 1500).fn();
  await tick();
  assert.equal(label.textContent, "Done");
  assert.deepEqual(removed, controls);
  assert.deepEqual(refreshes, [["log", "jarvis:refresh"]]);

  timers.find((timer) => timer.ms === 5000).fn();
  assert.deepEqual(refreshes, [["log", "jarvis:refresh"], ["log", "jarvis:refresh"]]);
  panel.isConnected = false;
  timers.filter((timer) => timer.ms === 5000).at(-1).fn();
  assert.equal(refreshes.length, 2);
});
