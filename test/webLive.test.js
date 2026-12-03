// #3090 — the Live panel of a running turn's TabAgent browser. The SSE proxy
// against a stub bridge (streaming, closing the upstream, auth, the end of the
// turn, error notes), the panel in the log, and web-live.js under node:vm.
// The bridge token must never appear in anything the browser receives.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const ejs = require("ejs");
const express = require("express");

process.env.MODE = "local";
process.env.AUGMENTAGENT_API_KEY = "synthetic-dashboard-pass";
const { requireAuth } = require("../dist/security");
const live = require("../dist/web/live");

const root = path.join(__dirname, "..");
const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const TURN = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
// Built at runtime so it reads as no credential.
const TOKEN = ["bridge", "token", "for", "tests"].join("-");
const JPEG_B64 = Buffer.from([0xff, 0xd8, 0xff, 0xe0, 1, 2, 3, 0xff, 0xd9]).toString("base64");
const FRAME = { seq: 2, ts: 1796151606243, tabId: 7, origin: "https://example.com", path: "/book", title: "Book", w: 1280, h: 800, format: "jpeg", data: JPEG_B64 };

function sse(event, data) {
  return `event: ${event}\ndata: ${JSON.stringify(data)}\n\n`;
}

/** A stub TabAgent bridge. `script(res, req)` writes the stream; requests are recorded. */
async function stubBridge(t, { status = 200, script } = {}) {
  const requests = [];
  const server = http.createServer((req, res) => {
    const rec = { url: req.url, headers: req.headers, closed: false };
    requests.push(rec);
    res.on("close", () => { rec.closed = true; });
    if (req.headers.authorization !== `Bearer ${TOKEN}`) {
      res.writeHead(401, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: false, error: { code: "UNAUTHORIZED", message: "no" } }));
      return;
    }
    if (status !== 200) {
      res.writeHead(status, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: false, error: { code: "X", message: `upstream says ${TOKEN}`, hint: "tabagent config live.enabled on" } }));
      return;
    }
    res.writeHead(200, { "content-type": "text/event-stream" });
    res.flushHeaders();
    if (script) script(res, req);
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  t.after(() => { server.closeAllConnections(); server.close(); });
  return { port: server.address().port, requests };
}

/** A private token file and the env the proxy reads it from. */
function tokenEnv(t, port, { mode = 0o600 } = {}) {
  const dir = fs.mkdtempSync(path.join(tmpRoot, "wl-"));
  const file = path.join(dir, "tabagent.token");
  fs.writeFileSync(file, `${TOKEN}\n`);
  fs.chmodSync(file, mode);
  const saved = { u: process.env.AUGMENTAGENT_TABAGENT_URL, f: process.env.AUGMENTAGENT_TABAGENT_TOKEN_FILE };
  process.env.AUGMENTAGENT_TABAGENT_URL = `http://127.0.0.1:${port}`;
  process.env.AUGMENTAGENT_TABAGENT_TOKEN_FILE = file;
  t.after(() => {
    for (const [k, v] of [["AUGMENTAGENT_TABAGENT_URL", saved.u], ["AUGMENTAGENT_TABAGENT_TOKEN_FILE", saved.f]]) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
    fs.rmSync(dir, { recursive: true, force: true });
  });
}

/** An app with the live routes behind the dashboard's auth, and a turn whose status the test controls. */
async function app(t, { status = "running", turns = { [TURN]: true } } = {}) {
  const turn = { status };
  const readDb = () => ({ getTurn: (id) => (turns[id] ? { thread_id: "t-1", turn_id: id, ...turn } : null) });
  const a = express();
  a.use(requireAuth);
  a.use(live.createLiveRoutes({ readDb, pollMs: 50 }));
  const server = a.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => { server.closeAllConnections(); server.close(); });
  return { base: `http://127.0.0.1:${server.address().port}`, turn };
}

const AUTH = { Authorization: "Bearer synthetic-dashboard-pass" };

/** Read an SSE response until `until(text)` or the stream ends. */
async function readStream(res, until = () => false, ms = 3000) {
  const reader = res.body.getReader();
  const dec = new TextDecoder();
  let text = "";
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) {
    const r = await Promise.race([reader.read(), new Promise((ok) => setTimeout(() => ok({ timeout: true }), deadline - Date.now()))]);
    if (r.timeout || r.done) break;
    text += dec.decode(r.value, { stream: true });
    if (until(text)) break;
  }
  await reader.cancel().catch(() => {});
  return text;
}

function events(text) {
  return text.split("\n\n").filter(Boolean).map((block) => {
    const ev = { event: null, data: null, comment: null };
    for (const line of block.split("\n")) {
      if (line.startsWith("event: ")) ev.event = line.slice(7);
      else if (line.startsWith("data: ")) ev.data = line.slice(6);
      else if (line.startsWith(":")) ev.comment = line.slice(1).trim();
    }
    return ev;
  });
}

async function until(fn, ms = 2000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    if (fn()) return true;
    await new Promise((r) => setTimeout(r, 10));
  }
  return fn();
}

// --- the proxy ---

test("streams frames as sent, steps, status and pings, then ends; the token stays server-side", async (t) => {
  const bridge = await stubBridge(t, {
    script: (res) => {
      res.write(sse("status", { seq: 1, state: "waiting" }));
      res.write(`event: frame\ndata: ${JSON.stringify(FRAME)}\n\n`);
      res.write(": unchanged\n\n");
      res.write(sse("step", { seq: 3, ts: 1, tool: "act.click", action: "click", outcome: "ok", params: { text: "secret typed" }, ref: "e12" }));
      res.write(": ping\n\n");
      res.write(sse("bogus", { seq: 4 }));
      res.write(sse("end", { seq: 5, reason: "session-ended" }));
    },
  });
  tokenEnv(t, bridge.port);
  const { base } = await app(t);
  const res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: AUTH });
  assert.equal(res.status, 200);
  assert.match(res.headers.get("content-type"), /^text\/event-stream/);
  assert.equal(res.headers.get("cache-control"), "no-store, no-transform");
  const text = await readStream(res, (s) => s.includes("event: end"));
  const evs = events(text).filter((e) => e.event || e.comment);
  assert.deepEqual(evs.map((e) => e.event || `:${e.comment}`), ["status", "frame", ":unchanged", "step", ":ping", "end"]);
  assert.equal(evs[1].data, JSON.stringify(FRAME), "the frame is relayed byte for byte");
  assert.deepEqual(JSON.parse(evs[3].data), { seq: 3, ts: 1, tool: "act.click", action: "click", outcome: "ok" }, "only documented step fields");
  assert.deepEqual(JSON.parse(evs[5].data), { seq: 5, reason: "session-ended" });
  assert.ok(!text.includes(TOKEN));
  assert.ok(!text.includes(String(bridge.port)), "the bridge address never reaches the browser");

  assert.equal(bridge.requests.length, 1);
  const up = bridge.requests[0];
  const url = new URL(up.url, "http://x");
  assert.equal(url.pathname, "/v1/live");
  assert.deepEqual(Object.fromEntries(url.searchParams), { run: `web:${TURN}`, fps: "2", format: "jpeg" });
  assert.equal(up.headers.host, `127.0.0.1:${bridge.port}`);
  assert.ok(!up.url.includes(TOKEN), "the token goes in the header, never the query");
});

test("closing the browser's stream closes the upstream", async (t) => {
  const bridge = await stubBridge(t, { script: (res) => res.write(sse("status", { seq: 1, state: "waiting" })) });
  tokenEnv(t, bridge.port);
  const { base } = await app(t);
  const ctrl = new AbortController();
  const res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: AUTH, signal: ctrl.signal });
  const reader = res.body.getReader();
  await reader.read();
  assert.ok(await until(() => bridge.requests.length === 1));
  assert.equal(bridge.requests[0].closed, false);
  ctrl.abort();
  assert.ok(await until(() => bridge.requests[0].closed), "upstream request closed");
});

test("the route sits behind the dashboard's auth and never reaches the bridge without it", async (t) => {
  const bridge = await stubBridge(t, { script: () => {} });
  tokenEnv(t, bridge.port);
  const { base } = await app(t);
  const res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: { Accept: "text/event-stream" } });
  assert.equal(res.status, 401);
  const wrong = await fetch(`${base}/web/turns/${TURN}/live`, { headers: { Authorization: "Bearer nope" } });
  assert.equal(wrong.status, 401);
  assert.equal(bridge.requests.length, 0);
});

test("unknown or malformed turns are 404 and never reach the bridge", async (t) => {
  const bridge = await stubBridge(t, { script: () => {} });
  tokenEnv(t, bridge.port);
  const { base } = await app(t);
  for (const id of ["0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c", "..%2F..%2Fx", "not-a-turn"]) {
    const res = await fetch(`${base}/web/turns/${id}/live`, { headers: AUTH });
    assert.equal(res.status, 404, id);
  }
  assert.equal(bridge.requests.length, 0);
});

test("when the turn finishes the stream ends with turn-finished and the upstream closes", async (t) => {
  const bridge = await stubBridge(t, { script: (res) => res.write(`event: frame\ndata: ${JSON.stringify(FRAME)}\n\n`) });
  tokenEnv(t, bridge.port);
  const { base, turn } = await app(t);
  const res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: AUTH });
  setTimeout(() => { turn.status = "done"; }, 150);
  const text = await readStream(res, (s) => s.includes("event: end"));
  const end = events(text).find((e) => e.event === "end");
  assert.deepEqual(JSON.parse(end.data), { reason: "turn-finished" });
  assert.ok(await until(() => bridge.requests[0] && bridge.requests[0].closed));
});

test("a turn that already finished ends at once without asking the bridge", async (t) => {
  const bridge = await stubBridge(t, { script: () => {} });
  tokenEnv(t, bridge.port);
  const { base } = await app(t, { status: "done" });
  const res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: AUTH });
  const text = await readStream(res);
  assert.deepEqual(events(text).filter((e) => e.event).map((e) => e.event), ["end"]);
  assert.equal(bridge.requests.length, 0);
});

test("bridge refusals become short notes, never an error page or TabAgent's own text", async (t) => {
  const cases = [
    [403, "disabled", false, /Live view is off/],
    [501, "unsupported", false, /too old/],
    [429, "busy", true, /Too many/],
  ];
  const { base } = await app(t);
  tokenEnv(t, 1);
  for (const [status, code, retry, re] of cases) {
    const bridge = await stubBridge(t, { status });
    process.env.AUGMENTAGENT_TABAGENT_URL = `http://127.0.0.1:${bridge.port}`;
    const res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: AUTH });
    assert.equal(res.status, 200, `HTTP ${status} still streams`);
    const text = await readStream(res);
    const note = events(text).find((e) => e.event === "note");
    assert.ok(note, `a note for ${status}`);
    const n = JSON.parse(note.data);
    assert.equal(n.code, code);
    assert.equal(n.retry, retry);
    assert.match(n.text, re);
    assert.ok(!text.includes(TOKEN) && !text.includes("upstream says"), "TabAgent's message is not relayed");
  }
});

test("an offline bridge is a retryable note", async (t) => {
  const bridge = await stubBridge(t, {});
  const port = bridge.port;
  tokenEnv(t, port);
  const { base } = await app(t);
  // Nothing listens on this port any more.
  const dead = http.createServer();
  await new Promise((r) => dead.listen(0, "127.0.0.1", r));
  const deadPort = dead.address().port;
  await new Promise((r) => dead.close(r));
  process.env.AUGMENTAGENT_TABAGENT_URL = `http://127.0.0.1:${deadPort}`;
  const res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: AUTH });
  const note = events(await readStream(res)).find((e) => e.event === "note");
  assert.deepEqual(JSON.parse(note.data), { code: "offline", text: "The browser is offline.", retry: true });
});

test("a bridge that drops the stream without end is offline too", async (t) => {
  const bridge = await stubBridge(t, { script: (res) => { res.write(sse("status", { seq: 1, state: "live" })); setTimeout(() => res.destroy(), 50); } });
  tokenEnv(t, bridge.port);
  const { base } = await app(t);
  const res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: AUTH });
  const evs = events(await readStream(res));
  assert.deepEqual(evs.filter((e) => e.event).map((e) => e.event), ["status", "note"]);
});

test("a token file that is not private, or a non-loopback URL, is not used", async (t) => {
  const bridge = await stubBridge(t, { script: () => {} });
  tokenEnv(t, bridge.port, { mode: 0o644 });
  const { base } = await app(t);
  let res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: AUTH });
  let note = JSON.parse(events(await readStream(res)).find((e) => e.event === "note").data);
  assert.equal(note.code, "unconfigured");
  assert.equal(note.retry, false);
  fs.chmodSync(process.env.AUGMENTAGENT_TABAGENT_TOKEN_FILE, 0o600);
  process.env.AUGMENTAGENT_TABAGENT_URL = "http://192.0.2.1:47615";
  res = await fetch(`${base}/web/turns/${TURN}/live`, { headers: AUTH });
  note = JSON.parse(events(await readStream(res)).find((e) => e.event === "note").data);
  assert.equal(note.code, "unconfigured");
  assert.equal(bridge.requests.length, 0);
});

test("bridge URL and token path rules", () => {
  assert.deepEqual(live.parseBridgeUrl("http://127.0.0.1:47615"), { host: "127.0.0.1", port: 47615 });
  assert.deepEqual(live.parseBridgeUrl("http://localhost:1/"), { host: "localhost", port: 1 });
  for (const bad of ["https://127.0.0.1:1", "http://127.0.0.1", "http://example.com:1", "http://u:p@127.0.0.1:1", "http://127.0.0.1:1/v1", "http://127.0.0.1:1?q", "nope"]) {
    assert.equal(live.parseBridgeUrl(bad), null, bad);
  }
  assert.equal(live.tokenFilePath({ AUGMENTAGENT_TABAGENT_TOKEN_FILE: "/x/t" }), "/x/t");
  assert.equal(live.tokenFilePath({ XDG_CONFIG_HOME: "/cfg", HOME: "/h" }), "/cfg/augmentagent/tabagent.token");
  assert.equal(live.tokenFilePath({ XDG_CONFIG_HOME: "rel", HOME: "/h" }), "/h/.config/augmentagent/tabagent.token");
});

test("the SSE parser handles split chunks, CRLF and multi-line data", () => {
  const got = [];
  const comments = [];
  const feed = live.sseParser((e) => got.push(e), (c) => comments.push(c));
  feed("event: st");
  feed("ep\r\ndata: {\"a\":");
  feed("1}\r\n\r\n: ping\n\ndata: x\ndata: y\n\n");
  assert.deepEqual(got, [{ event: "step", data: '{"a":1}' }, { event: "message", data: "x\ny" }]);
  assert.deepEqual(comments, ["ping"]);
  assert.equal(live.relayEvent({ event: "frame", data: "not json" }), null);
  assert.equal(live.relayEvent({ event: "status", data: "[1]" }), null);
});

// --- the panel ---

test("a running turn gets the live panel with same-origin URLs; finished turns get none", async () => {
  const thread = { id: "t-1", title: "T" };
  const rows = [
    { turnId: TURN, owner: { text: "go", created_at: Date.now() }, answerHtml: null, answerAt: null,
      turn: { turn_id: TURN, status: "running", error_code: null, error: null, created_at: Date.now(), finished_at: null }, cancellable: true, resettable: false },
    { turnId: "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c", owner: { text: "hi", created_at: Date.now() }, answerHtml: "<p>ok</p>", answerAt: Date.now(), turn: null, cancellable: false, resettable: false },
  ];
  const html = await ejs.renderFile(path.join(root, "views", "web", "log.ejs"), { thread, rows, clockTime: () => "9:41 AM", inPage: true });
  const panels = [...html.matchAll(/<div class="j-stream" data-live-stream="([^"]+)" data-replay="([^"]+)" data-fps="2" hidden>/g)];
  assert.deepEqual(panels.map((m) => [m[1], m[2]]), [[`/web/turns/${TURN}/live`, `/web/turns/${TURN}/replay`]]);
  // Inside the preserved live section, so log refreshes keep the stream.
  const section = html.indexOf(`id="live-${TURN}"`);
  assert.ok(section >= 0 && section < html.indexOf("j-stream"));
  assert.ok(!/127\.0\.0\.1|47615|Bearer/.test(html));
  // #3210: hidden and not ready until the turn's activity shows the browser.
  assert.ok(!html.includes("data-live-ready"));
});

test("the CSP allows the panel's blob: images and nothing new for scripts", () => {
  const { contentSecurityPolicy } = require("../dist/security");
  const headers = {};
  contentSecurityPolicy({}, { setHeader: (k, v) => { headers[k] = v; } }, () => {});
  const csp = headers["Content-Security-Policy"];
  assert.match(csp, /img-src 'self' data: blob:/);
  assert.match(csp, /script-src 'self';/);
  assert.match(csp, /connect-src 'self';/);
});

test("the app shell loads web-live.js from this origin", () => {
  const appEjs = fs.readFileSync(path.join(root, "views", "web", "app.ejs"), "utf8");
  assert.match(appEjs, /<script src="\/web-live\.js" defer><\/script>/);
});

// --- web-live.js in a fake DOM ---

function fakePanel({ ready = true, recorded = true } = {}) {
  const mk = (extra = {}) => {
    const attrs = {};
    return { hidden: false, textContent: "", dataset: {}, classList: { set: new Set(), add(c) { this.set.add(c); }, remove(c) { this.set.delete(c); }, contains(c) { return this.set.has(c); } },
      getAttribute: (n) => attrs[n] ?? null, setAttribute: (n, v) => { attrs[n] = v; }, ...extra };
  };
  const img = mk();
  Object.defineProperty(img, "src", { get() { return this._src; }, set(v) { this._src = v; this.setAttribute("src", v); } });
  const cap = mk();
  const badge = mk();
  const fig = mk({ hidden: true, querySelector: (s) => ({ img, ".j-live-caption": cap, ".j-live-badge": badge })[s] || null, closest: (s) => (s === ".j-stream" ? panel : null) });
  const recImg = mk();
  recImg.setAttribute("src", "/web/turns/x/replay/r-1/frames/000001.jpg");
  const recFig = mk({ querySelector: () => recImg, closest: () => null });
  const note = mk({ hidden: true });
  const section = { querySelectorAll: () => [recFig, fig] };
  const panel = mk({
    isConnected: true,
    querySelector: (s) => ({ ".j-live-screen": fig, ".j-stream-note": note })[s] || null,
    closest: (s) => (s === ".j-live" ? section : null),
  });
  panel.dataset = { liveStream: `/web/turns/${TURN}/live`, replay: `/web/turns/${TURN}/replay`, fps: "2" };
  if (ready) panel.dataset.liveReady = "1";
  if (recorded) panel.dataset.liveRecorded = "1";
  return { panel, fig, img, cap, badge, note, recFig };
}

function loadWebLive(panel) {
  const sources = [];
  const created = [];
  const revoked = [];
  const ajax = [];
  const timers = [];
  class FakeEventSource {
    constructor(url) { this.url = url; this.l = {}; this.closed = false; sources.push(this); }
    addEventListener(type, fn) { (this.l[type] = this.l[type] || []).push(fn); }
    emit(type, data) { (this.l[type] || []).forEach((fn) => fn({ data: typeof data === "string" ? data : JSON.stringify(data) })); }
    close() { this.closed = true; }
  }
  let n = 0;
  const context = {
    window: {},
    document: {
      querySelectorAll: (s) => (s === "[data-live-stream]" || (s === "[data-live-stream][data-live-ready]" && panel.dataset.liveReady) ? [panel] : []),
      body: { addEventListener() {} },
    },
    EventSource: FakeEventSource,
    URL: { createObjectURL: (b) => { created.push(b); return `blob:fake/${++n}`; }, revokeObjectURL: (u) => revoked.push(u) },
    Blob, atob: (s) => Buffer.from(s, "base64").toString("latin1"), Uint8Array, JSON,
    setTimeout: (fn, ms) => { timers.push({ fn, ms }); return timers.length; }, clearTimeout() {},
    setInterval: (fn, ms) => { timers.push({ fn, ms, every: true }); return timers.length; },
  };
  context.window.htmx = { ajax: (method, url, opts) => ajax.push({ method, url, opts }) };
  const src = fs.readFileSync(path.join(root, "public", "web-live.js"), "utf8");
  vm.runInNewContext(src, context);
  return { sources, created, revoked, ajax, timers, window: context.window };
}

test("web-live.js shows frames through object URLs, revoking the previous one, with a caption", () => {
  const p = fakePanel();
  const w = loadWebLive(p.panel);
  assert.equal(w.sources.length, 1);
  assert.equal(w.sources[0].url, `/web/turns/${TURN}/live`);
  assert.equal(p.badge.textContent, "Live · 2 fps");
  assert.equal(p.fig.hidden, true, "nothing shows before the first frame");
  const es = w.sources[0];
  es.emit("status", { seq: 1, state: "waiting" });
  es.emit("frame", FRAME);
  assert.equal(p.img.src, "blob:fake/1");
  assert.equal(w.created[0].type, "image/jpeg");
  assert.equal(w.created[0].size, 9);
  assert.equal(p.fig.hidden, false);
  assert.equal(p.recFig.hidden, true, "the polled recording frame steps aside");
  assert.ok(p.panel.classList.contains("is-streaming"));
  es.emit("step", { seq: 3, tool: "act.click", action: "click", outcome: "ok" });
  assert.equal(p.cap.textContent, "https://example.com/book · act.click click");
  es.emit("frame", { ...FRAME, seq: 4, path: "/done" });
  assert.equal(p.img.src, "blob:fake/2");
  assert.deepEqual(w.revoked, ["blob:fake/1"]);
  es.emit("status", { seq: 5, state: "placeholder", reason: "vault" });
  assert.equal(p.cap.textContent, "https://example.com · act.click click · Page hidden from live view");
});

test("web-live.js swaps to the replay with htmx on end and frees the frame", () => {
  const p = fakePanel();
  const w = loadWebLive(p.panel);
  const es = w.sources[0];
  es.emit("frame", FRAME);
  es.emit("end", { seq: 9, reason: "session-ended" });
  assert.equal(es.closed, true);
  assert.deepEqual(w.ajax.map((a) => [a.method, a.url, a.opts.swap]), [["GET", `/web/turns/${TURN}/replay`, "outerHTML"]]);
  assert.equal(w.ajax[0].opts.target, p.panel);
  assert.deepEqual(w.revoked, ["blob:fake/1"]);
});

test("web-live.js keeps waiting when TabAgent's wait times out before any frame", () => {
  const p = fakePanel();
  const w = loadWebLive(p.panel);
  w.sources[0].emit("end", { seq: 1, reason: "timeout" });
  assert.equal(w.ajax.length, 0);
  w.timers.filter((t) => !t.every).forEach((t) => t.fn());
  assert.equal(w.sources.length, 2, "reconnected");
});

test("web-live.js shows notes muted and retries only retryable ones", () => {
  const p = fakePanel();
  const w = loadWebLive(p.panel);
  w.sources[0].emit("note", { code: "disabled", text: "Live view is off in TabAgent (tabagent config live.enabled on).", retry: false });
  assert.equal(p.note.hidden, false);
  assert.match(p.note.textContent, /Live view is off/);
  assert.equal(w.sources[0].closed, true);
  assert.equal(w.timers.filter((t) => !t.every).length, 0);

  const q = fakePanel();
  const v = loadWebLive(q.panel);
  v.sources[0].emit("note", { code: "offline", text: "The browser is offline.", retry: true });
  const retry = v.timers.find((t) => !t.every);
  assert.ok(retry && retry.ms >= 10000);
  retry.fn();
  assert.equal(v.sources.length, 2);
});

test("web-live.js stops a panel that left the page", () => {
  const p = fakePanel();
  const w = loadWebLive(p.panel);
  w.sources[0].emit("frame", FRAME);
  p.panel.isConnected = false;
  w.timers.filter((t) => t.every).forEach((t) => t.fn());
  assert.equal(w.sources[0].closed, true);
  assert.deepEqual(w.revoked, ["blob:fake/1"]);
});

// --- #3210: only turns that use the browser get the Live panel ---

test("web-live.js opens no stream and shows nothing for a turn that has not used the browser", () => {
  const p = fakePanel({ ready: false, recorded: false });
  const w = loadWebLive(p.panel);
  w.window.jarvisLive.scan();
  assert.equal(w.sources.length, 0, "no /live request");
  assert.equal(p.note.hidden, true, "no note");
  assert.equal(p.fig.hidden, true);
  assert.equal(w.timers.filter((t) => !t.every).length, 0);
});

test("web-live.js attaches once the panel is marked ready, and only once", () => {
  const p = fakePanel({ ready: false });
  const w = loadWebLive(p.panel);
  assert.equal(w.sources.length, 0);
  p.panel.dataset.liveReady = "1";
  w.window.jarvisLive.attach(p.panel);
  w.window.jarvisLive.scan();
  assert.equal(w.sources.length, 1);
  assert.equal(w.sources[0].url, `/web/turns/${TURN}/live`);
});

test("web-live.js shows a disabled note on a browser turn once and never reconnects", () => {
  const p = fakePanel();
  const w = loadWebLive(p.panel);
  w.sources[0].emit("note", { code: "disabled", text: "Live view is off in TabAgent (tabagent config live.enabled on).", retry: false });
  assert.match(p.note.textContent, /Live view is off/);
  w.window.jarvisLive.scan();
  w.window.jarvisLive.attach(p.panel);
  w.timers.filter((t) => !t.every).forEach((t) => t.fn());
  assert.equal(w.sources.length, 1, "no retry loop");
  assert.equal(w.sources[0].closed, true);
});

test("web-live.js drops the panel on end when the turn has no recording, instead of an empty replay", () => {
  const p = fakePanel({ recorded: false });
  const w = loadWebLive(p.panel);
  w.sources[0].emit("end", { seq: 1, reason: "session-ended" });
  assert.equal(w.ajax.length, 0);
  assert.equal(p.panel.hidden, true);
  assert.equal(w.sources[0].closed, true);
});
