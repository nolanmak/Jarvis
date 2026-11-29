// #2855 — a gateway error page (not rendered by Jarvis) must never be swapped
// into a region; it goes to the toast and the region stays usable.
const test = require("node:test");
const assert = require("node:assert/strict");
const { loadWebJs, fakeXhr } = require("./helpers/webDom");

const CF_504 = "<!DOCTYPE html><html><head><title>Gateway time-out</title></head><body>Error code 504 <script>x()</script></body></html>";

// shouldSwap starts the way htmx.config.responseHandling in web.js sets it.
function beforeSwap(page, xhr, target) {
  const detail = { xhr, target, elt: page.byId["new-thread"], shouldSwap: xhr.status !== 204 && xhr.status !== 401, isError: xhr.status >= 400, serverResponse: xhr.responseText };
  page.fire("htmx:beforeSwap", detail);
  return detail;
}

const withNewThread = { setup: ({ add }) => add("new-thread", { tagName: "BUTTON" }) };

test("a foreign 504 HTML page is not swapped and shows a toast", () => {
  const page = loadWebJs(withNewThread);
  const threads = page.byId.threads;
  threads.innerHTML = "<a class=j-thread>Kept</a>";
  const d = beforeSwap(page, fakeXhr(504, { "Content-Type": "text/html" }, CF_504), threads);
  assert.equal(d.shouldSwap, false);
  assert.equal(threads.innerHTML, "<a class=j-thread>Kept</a>");
  assert.equal(page.document.getElementById("threads"), threads);
  const toast = page.byId["j-toast"].innerHTML;
  assert.match(toast, /didn.t answer/i);
  assert.doesNotMatch(toast, /Gateway|script/i);
  // The toast clears itself later.
  assert.ok(page.timers.some((t) => t.ms >= 3000));
});

test("a second New thread click still has its target after a foreign error", () => {
  const page = loadWebJs(withNewThread);
  beforeSwap(page, fakeXhr(502, {}, "<html>Bad gateway</html>"), page.byId.threads);
  const d = beforeSwap(page, fakeXhr(200, {}, "<div id=threads></div>"), page.byId.threads);
  assert.equal(d.shouldSwap, true);
});

test("errors Jarvis rendered itself (X-Jarvis-Error) still swap", () => {
  const page = loadWebJs(withNewThread);
  const d = beforeSwap(page, fakeXhr(503, { "X-Jarvis-Error": "jarvis_offline" }, "<div class=j-toast-msg>offline</div>"), page.byId["j-toast"]);
  assert.equal(d.shouldSwap, true);
});

test("a network failure or timeout shows the toast", () => {
  for (const type of ["htmx:sendError", "htmx:timeout"]) {
    const page = loadWebJs(withNewThread);
    page.fire(type, { xhr: fakeXhr(0), elt: page.byId["new-thread"] });
    assert.match(page.byId["j-toast"].innerHTML, /didn.t answer/i, type);
  }
});
