// #2817 — loop results and reminders posted into a Jarvis Dashboard thread:
// a jarvis-only turn renders as a Jarvis message, and a nag reminder renders
// Acknowledge / Dismiss until it is resolved through loop.resolve.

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
const { createFragmentRoutes } = require("../dist/web/fragments");

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "wl-"));
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

const DDL = `
  CREATE TABLE web_threads(id TEXT PRIMARY KEY, title TEXT NOT NULL,
    title_set INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL, changed_at INTEGER NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0);
  CREATE TABLE web_chat_messages(seq INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL, turn_id TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
    created_at INTEGER NOT NULL, UNIQUE(turn_id, role));
  CREATE TABLE web_turns(turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, text_sha256 TEXT NOT NULL,
    status TEXT NOT NULL, error_code TEXT NULL, error TEXT NULL, created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL, finished_at INTEGER NULL);`;
const CONTROLS_DDL = `
  CREATE TABLE web_loop_controls(turn_id TEXT PRIMARY KEY, loop_id TEXT NOT NULL,
    cycle_ms INTEGER NOT NULL, resolution TEXT NULL);`;

/** A fixture DB with three loop posts; `controls` adds the controls table. */
function fixture(name, controls) {
  const dbPath = path.join(dir, `${name}.db`);
  initDb(dbPath);
  const w = new Database(dbPath);
  w.exec(DDL + (controls ? CONTROLS_DDL : ""));
  const now = Date.now();
  w.prepare("INSERT INTO web_threads(id,title,created_at,updated_at,changed_at) VALUES ('t1','Reminders',?,?,?)").run(now, now, now);
  const turn = w.prepare("INSERT INTO web_turns(turn_id,thread_id,text_sha256,status,created_at,updated_at,finished_at) VALUES (?,'t1','x','done',?,?,?)");
  const msg = w.prepare("INSERT INTO web_chat_messages(thread_id,turn_id,role,text,created_at) VALUES ('t1',?,'jarvis',?,?)");
  const posts = [
    ["loop-a", "🔁 loop `a1` · result one"],
    ["loop-b", "🔁 loop `b2` · take meds"],
    ["loop-c", "🔁 loop `b2` · take meds again"],
  ];
  posts.forEach(([id, text], i) => {
    turn.run(id, now + i, now + i, now + i);
    msg.run(id, text, now + i);
  });
  if (controls) {
    const c = w.prepare("INSERT INTO web_loop_controls(turn_id,loop_id,cycle_ms,resolution) VALUES (?,?,?,?)");
    c.run("loop-b", "b2", 1000, null);
    c.run("loop-c", "b2", 2000, "acknowledged");
  }
  w.close();
  return dbPath;
}

async function fakeDaemon(t, reply) {
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "wld-"));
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
  process.env.AUGMENTAGENT_WEB_SOCKET = socketPath;
  t.after(() => {
    delete process.env.AUGMENTAGENT_WEB_SOCKET;
    server.close();
    fs.rmSync(sockDir, { recursive: true, force: true });
  });
  return requests;
}

async function startApp(t, dbPath) {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.use(express.urlencoded({ extended: true }));
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.close();
    readDb.close();
  });
  const base = `http://127.0.0.1:${server.address().port}`;
  return async (method, url, form) => {
    const res = await fetch(base + url, {
      method,
      headers: form ? { "content-type": "application/x-www-form-urlencoded" } : {},
      body: form ? new URLSearchParams(form).toString() : undefined,
    });
    return { status: res.status, headers: res.headers, html: await res.text() };
  };
}

test("loop posts render as Jarvis messages and open reminders offer Acknowledge and Dismiss", async (t) => {
  const call = await startApp(t, fixture("controls", true));
  const { status, html } = await call("GET", "/web/threads/t1/log");
  assert.equal(status, 200);
  assert.match(html, /result one/);
  assert.equal((html.match(/class="j-msg j-msg-jarvis"/g) || []).length, 3);
  assert.ok(!/j-msg-owner/.test(html), "loop posts have no owner bubble");
  assert.equal((html.match(/hx-post="\/web\/turns\/loop-b\/loop"/g) || []).length, 2, "Acknowledge and Dismiss");
  assert.match(html, /&#34;verb&#34;:&#34;ack&#34;/);
  assert.match(html, /&#34;verb&#34;:&#34;dismiss&#34;/);
  assert.ok(!/\/web\/turns\/loop-c\/loop/.test(html), "a resolved reminder has no buttons");
  assert.match(html, /Acknowledged/);
  assert.ok(!/\/web\/turns\/loop-a\/loop/.test(html), "a plain result has no buttons");
});

test("a database without the controls table still renders loop posts", async (t) => {
  const call = await startApp(t, fixture("bare", false));
  const { status, html } = await call("GET", "/web/threads/t1/log");
  assert.equal(status, 200);
  assert.match(html, /take meds again/);
  assert.ok(!/\/loop"/.test(html));
});

test("Acknowledge and Dismiss call loop.resolve and return the log", async (t) => {
  const requests = await fakeDaemon(t, (req) => ({ ok: true, turn_id: req.turn_id, outcome: "acknowledged" }));
  const call = await startApp(t, fixture("resolve", true));
  const acked = await call("POST", "/web/turns/loop-b/loop", { thread_id: "t1", verb: "ack" });
  assert.equal(acked.status, 200);
  assert.match(acked.html, /^<div id="log"/);
  assert.deepEqual(requests[0], { v: 1, op: "loop.resolve", turn_id: "loop-b", verb: "ack" });
  await call("POST", "/web/turns/loop-b/loop", { thread_id: "t1", verb: "dismiss" });
  assert.equal(requests[1].verb, "dismiss");

  const bad = await call("POST", "/web/turns/loop-b/loop", { thread_id: "t1", verb: "approve" });
  assert.equal(bad.status, 400);
  assert.equal(bad.headers.get("x-jarvis-error"), "bad_request");
  assert.equal(requests.length, 2, "a bad verb never reaches the daemon");
});
