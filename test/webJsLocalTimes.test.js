// #2857: web.js rewrites message times into the viewer's time zone on load
// and after every htmx swap.
process.env.TZ = "America/Los_Angeles";
const test = require("node:test");
const assert = require("node:assert/strict");
const { loadWebJs, makeElement } = require("./helpers/webDom");

// 00:50 UTC on Nov 28 is 4:50 PM Pacific on Nov 27 (the server said 7:50 PM Eastern).
const ISO = "2026-11-28T00:50:00.000Z";

function msgTime(iso, fallback) {
  const el = makeElement("", { tagName: "TIME" });
  el.className = "j-msg-time";
  el.setAttribute("datetime", iso);
  el.textContent = fallback;
  return el;
}

test("message times show the browser's local time on load", () => {
  const t = msgTime(ISO, "7:50 PM");
  loadWebJs({ queryAll: { "time.j-msg-time[datetime]": [t] } });
  assert.match(t.textContent, /^4:50\sPM$/);
  assert.ok(t.getAttribute("title"), "full local date and time on hover");
  assert.match(t.getAttribute("title"), /2026/);
});

test("message times are rewritten after an htmx swap", () => {
  const all = {};
  const page = loadWebJs({ queryAll: all });
  const t = msgTime(ISO, "7:50 PM");
  all["time.j-msg-time[datetime]"] = [t];
  const log = makeElement("log");
  page.fire("htmx:afterSwap", { target: log, elt: log });
  assert.match(t.textContent, /^4:50\sPM$/);
});

test("a bad datetime keeps the server fallback", () => {
  const t = msgTime("not-a-date", "7:50 PM");
  loadWebJs({ queryAll: { "time.j-msg-time[datetime]": [t] } });
  assert.equal(t.textContent, "7:50 PM");
});
