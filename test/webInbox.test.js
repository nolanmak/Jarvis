// #2873 — Jarvis Dashboard notifications inbox: the read side over the
// daemon-owned web_notifications table, the JSON and fragment routes, the
// pane in the app shell with its unread badges, and the watcher's
// inbox_changed event. Synthetic data only.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const Database = require("better-sqlite3");
const { initDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { ChangeWatcher } = require("../dist/web/changeWatcher");
const { createFragmentRoutes } = require("../dist/web/fragments");
const { createWebRoutes } = require("../dist/web/routes");

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "wi-"));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

// The daemon's schema (crates/augmentagent-store/src/web_notifications.rs).
const SCHEMA = `
  CREATE TABLE web_notifications (id INTEGER PRIMARY KEY AUTOINCREMENT, dedupe_key TEXT UNIQUE,
    kind TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL, actions TEXT NOT NULL DEFAULT '[]',
    link TEXT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, changed_at INTEGER NOT NULL,
    read_at INTEGER NULL, acted_verb TEXT NULL, acted_summary TEXT NULL, acted_at INTEGER NULL);
  CREATE TABLE web_threads(id TEXT PRIMARY KEY, title TEXT NOT NULL,
    title_set INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL, changed_at INTEGER NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0);`;

const now = Date.now();
const ALERT_ACTIONS = JSON.stringify([
  { verb: "ack", label: "Mark as seen", control: "oa:ack:a1" },
  { verb: "snooze", label: "Snooze 10 min", control: "oa:snooze:a1" },
  { verb: "resolve", label: "Mark done / stop reminders", control: "oa:resolve:a1" },
]);
{
  const w = new Database(dbPath);
  w.exec(SCHEMA);
  const add = w.prepare(
    `INSERT INTO web_notifications(kind,title,body,actions,link,created_at,updated_at,changed_at,read_at,acted_verb,acted_summary)
     VALUES (?,?,?,?,?,?,?,?,?,?,?)`,
  );
  add.run("digest", "Drive digest", "3 files changed", "[]", null, now - 9e5, now - 9e5, now - 9e5, now - 8e5, null, null);
  add.run("owner_alert", "Owner alert: Call <b>Sam</b> back", "Before the 3pm meeting\nFrom Sam Rivera", ALERT_ACTIONS,
    "https://discord.com/channels/@me/12/34", now - 6e4, now - 6e4, now - 6e4, null, null, null);
  add.run("autoship", "Autoship", "Opened PR #13", "[]", null, now - 3e4, now - 1e3, now - 1e3, null, "ack", null);
  w.close();
}

async function fakeDaemon(t, reply) {
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "wd-"));
  const socketPath = path.join(sockDir, "web.sock");
  const requests = [];
  const server = net.createServer((conn) => {
    let buf = "";
    conn.on("data", (chunk) => {
      buf += chunk;
      const nl = buf.indexOf("\n");
      if (nl < 0) return;
      const req = JSON.parse(buf.slice(0, nl));
      requests.push(req);
      conn.end(JSON.stringify(reply(req)) + "\n");
    });
  });
  await new Promise((r) => server.listen(socketPath, r));
  fs.chmodSync(socketPath, 0o600);
  const prev = process.env.AUGMENTAGENT_WEB_SOCKET;
  process.env.AUGMENTAGENT_WEB_SOCKET = socketPath;
  t.after(() => {
    if (prev === undefined) delete process.env.AUGMENTAGENT_WEB_SOCKET;
    else process.env.AUGMENTAGENT_WEB_SOCKET = prev;
    server.close();
    fs.rmSync(sockDir, { recursive: true, force: true });
  });
  return requests;
}

async function startApp(t) {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.use(express.json());
  app.use(express.urlencoded({ extended: true }));
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createWebRoutes({ readDb: () => readDb, watcher: () => new ChangeWatcher(readDb) }));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.close();
    readDb.close();
  });
  const base = `http://127.0.0.1:${server.address().port}`;
  return async (method, url, body, type = "form") => {
    const res = await fetch(base + url, {
      method,
      headers: body ? { "content-type": type === "json" ? "application/json" : "application/x-www-form-urlencoded" } : {},
      body: body ? (type === "json" ? JSON.stringify(body) : new URLSearchParams(body).toString()) : undefined,
    });
    const text = await res.text();
    return { status: res.status, headers: res.headers, text, json: () => JSON.parse(text) };
  };
}

test("ReadDb lists notifications newest update first with parsed actions and counts unread", () => {
  const db = new ReadDb(dbPath);
  try {
    const rows = db.listNotifications();
    assert.deepEqual(rows.map((r) => r.kind), ["autoship", "owner_alert", "digest"]);
    const alert = rows[1];
    assert.deepEqual(alert.actions.map((a) => [a.verb, a.label]), [
      ["ack", "Mark as seen"], ["snooze", "Snooze 10 min"], ["resolve", "Mark done / stop reminders"],
    ]);
    assert.ok(!("control" in alert.actions[0]), "controls stay in the daemon");
    assert.equal(alert.link, "https://discord.com/channels/@me/12/34");
    assert.equal(db.unreadNotifications(), 2);
    assert.equal(db.listNotifications({ limit: 1, offset: 2 })[0].kind, "digest");
    assert.ok(db.notificationsChangedSince(now - 2e3) >= now - 1e3);
    assert.equal(db.notificationsChangedSince(now + 1e6), null);
  } finally {
    db.close();
  }
});

test("a database without the inbox table reads as empty", () => {
  const p = path.join(dir, "empty.db");
  new Database(p).close();
  const db = new ReadDb(p);
  try {
    assert.deepEqual(db.listNotifications(), []);
    assert.equal(db.unreadNotifications(), 0);
    assert.equal(db.notificationsChangedSince(0), null);
  } finally {
    db.close();
  }
});

test("the watcher emits inbox_changed when a notification row changes", () => {
  const readDb = new ReadDb(dbPath);
  const watcher = new ChangeWatcher(readDb, { now: () => now - 2e3 });
  const seen = [];
  watcher.on("event", (e) => seen.push(e.type));
  watcher.tick();
  readDb.close();
  assert.ok(seen.includes("inbox_changed"), JSON.stringify(seen));
});

test("GET /api/web/notifications returns the page and the unread count", async (t) => {
  const call = await startApp(t);
  const res = await call("GET", "/api/web/notifications?limit=2");
  assert.equal(res.status, 200);
  const body = res.json();
  assert.equal(body.unread, 2);
  assert.deepEqual(body.notifications.map((n) => n.kind), ["autoship", "owner_alert"]);
  assert.equal((await call("GET", "/api/web/notifications?limit=x")).status, 400);
});

test("JSON mark read and act go to the daemon socket ops", async (t) => {
  const requests = await fakeDaemon(t, (req) =>
    req.op === "notifications.act"
      ? { ok: true, summary: "Marked as seen", notification: { id: req.id }, unread: 1 }
      : { ok: true, marked: 1, unread: 1 },
  );
  const call = await startApp(t);
  let res = await call("POST", "/api/web/notifications/read", { ids: [2] }, "json");
  assert.equal(res.status, 200);
  assert.equal(res.json().marked, 1);
  res = await call("POST", "/api/web/notifications/read", { all: true }, "json");
  assert.equal(res.status, 200);
  assert.equal((await call("POST", "/api/web/notifications/read", {}, "json")).status, 400);
  res = await call("POST", "/api/web/notifications/2/act", { verb: "ack" }, "json");
  assert.equal(res.status, 200);
  assert.equal(res.json().summary, "Marked as seen");
  assert.equal((await call("POST", "/api/web/notifications/abc/act", { verb: "ack" }, "json")).status, 400);
  assert.equal((await call("POST", "/api/web/notifications/2/act", {}, "json")).status, 400);
  assert.deepEqual(requests.map(({ v, ...r }) => r), [
    { op: "notifications.mark_read", ids: [2] },
    { op: "notifications.mark_read", all: true },
    { op: "notifications.act", id: 2, verb: "ack" },
  ]);
});

test("the inbox fragment renders escaped rows, action buttons, mark read and out-of-band badges", async (t) => {
  const call = await startApp(t);
  const res = await call("GET", "/web/inbox");
  assert.equal(res.status, 200);
  const html = res.text;
  assert.match(html, /^<div id="inbox"[^>]*hx-get="\/web\/inbox"[^>]*hx-trigger="sse:inbox_changed, every 60s, jarvis:refresh"/);
  assert.ok(html.indexOf("Opened PR #13") < html.indexOf("Call &lt;b&gt;Sam&lt;/b&gt; back"), "newest first");
  assert.ok(!html.includes("<b>Sam</b>"), "titles are escaped");
  assert.ok(html.includes("Before the 3pm meeting<br>From Sam Rivera"));
  const card = (id) => html.lastIndexOf("<article", html.indexOf(`data-notification-id="${id}"`));
  const alert = html.slice(card(2), card(1));
  assert.match(alert, /is-unread/);
  assert.match(alert, /hx-post="\/web\/inbox\/2\/act"/);
  for (const verb of ["ack", "snooze", "resolve"]) assert.match(alert, new RegExp(`name="verb" value="${verb}"`));
  assert.match(alert, />Mark as seen</);
  assert.match(alert, /hx-post="\/web\/inbox\/read"[^>]*hx-vals='\{"ids":"2"\}'/);
  assert.match(alert, /href="https:\/\/discord\.com\/channels\/@me\/12\/34"[^>]*target="_blank"/);
  const digest = html.slice(card(1));
  assert.ok(!digest.includes("is-unread"), "read rows are not unread");
  assert.ok(!digest.includes('name="verb"'), "rows without controls have no buttons");
  for (const id of ["inbox-count", "inbox-count-head", "inbox-count-side"]) {
    assert.match(html, new RegExp(`id="${id}"[^>]*hx-swap-oob="true"[^>]*>2<`));
  }
});

test("fragment act and mark read re-render the list; errors go to the toast", async (t) => {
  const requests = await fakeDaemon(t, (req) => {
    if (req.op === "notifications.act" && req.verb === "nope") return { ok: false, code: "bad_request", error: "this notification has no such action" };
    if (req.op === "notifications.act" && req.id === 99) return { ok: false, code: "notification_not_found", error: "no such notification" };
    return req.op === "notifications.act" ? { ok: true, summary: "Snoozed", notification: {}, unread: 2 } : { ok: true, marked: 1, unread: 1 };
  });
  const call = await startApp(t);
  let res = await call("POST", "/web/inbox/2/act", { verb: "snooze" });
  assert.equal(res.status, 200);
  assert.match(res.text, /^<div id="inbox"/);
  res = await call("POST", "/web/inbox/read", { ids: "2" });
  assert.equal(res.status, 200);
  res = await call("POST", "/web/inbox/read", { all: "true" });
  assert.equal(res.status, 200);
  res = await call("POST", "/web/inbox/2/act", { verb: "nope" });
  assert.equal(res.status, 400);
  assert.equal(res.headers.get("hx-retarget"), "#j-toast");
  assert.match(res.text, /no such action/);
  res = await call("POST", "/web/inbox/99/act", { verb: "ack" });
  assert.equal(res.status, 404);
  assert.match(res.text, /That notification no longer exists/);
  assert.deepEqual(requests.map(({ v, ...r }) => r), [
    { op: "notifications.act", id: 2, verb: "snooze" },
    { op: "notifications.mark_read", ids: [2] },
    { op: "notifications.mark_read", all: true },
    { op: "notifications.act", id: 2, verb: "nope" },
    { op: "notifications.act", id: 99, verb: "ack" },
  ]);
});

test("the app shell has the inbox pane, the sidebar entry and the bottom-bar tab with unread badges", async (t) => {
  const call = await startApp(t);
  const html = (await call("GET", "/")).text;
  assert.match(html, /<section class="j-pane j-inbox" data-pane-name="inbox"/);
  assert.match(html, /<div id="inbox"/);
  assert.match(html, /class="j-link-btn j-inbox-link" data-pane-target="inbox"[\s\S]*?id="inbox-count-side"[^>]*>2</);
  assert.match(html, /<nav class="j-tabbar"[\s\S]*data-pane-target="inbox"[\s\S]*id="inbox-count"[^>]*>2</);
  assert.match(html, /hx-post="\/web\/inbox\/read"[^>]*hx-vals='\{"all":"true"\}'/);
  assert.match((await call("GET", "/?pane=inbox")).text, /data-pane="inbox"/);
});
