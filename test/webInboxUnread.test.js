// #3232: the Inbox row in the sidebar shows how many notices the owner has not
// seen; opening the Inbox clears it on every device (the read point is stored
// server-side, not per browser).
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const Database = require("better-sqlite3");
const { initDb, inboxSeenSeq, markInboxSeen } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { createFragmentRoutes } = require("../dist/web/fragments");
const { INBOX_THREAD_ID } = require("../dist/web/inboxPush");

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "inbox-unread-"));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

const w = new Database(dbPath);
w.exec(`
  CREATE TABLE web_threads(id TEXT PRIMARY KEY, title TEXT NOT NULL,
    title_set INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL, changed_at INTEGER NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0);
  CREATE TABLE web_chat_messages(seq INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL, turn_id TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
    created_at INTEGER NOT NULL, UNIQUE(turn_id, role));
  CREATE TABLE web_turns(turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, text_sha256 TEXT NOT NULL,
    status TEXT NOT NULL, error_code TEXT NULL, error TEXT NULL, created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL, finished_at INTEGER NULL);`);
const now = Date.now();
w.prepare("INSERT INTO web_threads(id,title,created_at,updated_at,changed_at,pinned) VALUES (?,?,?,?,?,?)")
  .run(INBOX_THREAD_ID, "Inbox", now, now, now, 1);
w.prepare("INSERT INTO web_threads(id,title,created_at,updated_at,changed_at,pinned) VALUES (?,?,?,?,?,?)")
  .run("t-other", "Trip planning", now, now, now, 0);
let turnN = 0;
function notice(text, thread = INBOX_THREAD_ID, role = "jarvis") {
  const turn = `turn-${++turnN}`;
  w.prepare("INSERT INTO web_turns(turn_id,thread_id,text_sha256,status,created_at,updated_at,finished_at) VALUES (?,?,'x','done',?,?,?)")
    .run(turn, thread, now, now, now);
  w.prepare("INSERT INTO web_chat_messages(thread_id,turn_id,role,text,created_at) VALUES (?,?,?,?,?)")
    .run(thread, turn, role, text, now);
}

async function startApp(t) {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => { server.close(); readDb.close(); });
  const base = `http://127.0.0.1:${server.address().port}`;
  return async (url) => (await fetch(base + url)).text();
}

// The sidebar row for one thread.
function row(html, id) {
  const start = html.indexOf(`href="/?thread=${encodeURIComponent(id)}"`);
  assert.ok(start >= 0, `row for ${id}`);
  return html.slice(start, html.indexOf("</a>", start));
}
const badge = (html) => (row(html, INBOX_THREAD_ID).match(/class="j-unread"[^>]*>(\d+)</) || [])[1] ?? null;

test("the read point only moves forward", () => {
  assert.equal(inboxSeenSeq(), 0);
  markInboxSeen(5);
  markInboxSeen(3);
  assert.equal(inboxSeenSeq(), 5);
  markInboxSeen(0);
});

test("unseen Inbox notices show a count that opening the Inbox clears", async (t) => {
  w.exec("DELETE FROM config WHERE key = 'web_inbox_seen_seq'");
  const get = await startApp(t);
  notice("🚩 first");
  notice("🚩 second");
  notice("owner reply in the Inbox", INBOX_THREAD_ID, "owner");
  notice("an answer elsewhere", "t-other");

  let html = await get("/web/threads?archived=0&active=");
  assert.equal(badge(html), "2", "only Jarvis notices in the Inbox count");
  assert.doesNotMatch(row(html, "t-other"), /j-unread/);
  assert.match(row(html, INBOX_THREAD_ID), /aria-label="2 unread"/);

  html = await get(`/?thread=${INBOX_THREAD_ID}`);
  assert.equal(badge(html), null, "opening the Inbox marks it read");

  notice("🚩 third");
  html = await get("/web/threads?archived=0&active=t-other");
  assert.equal(badge(html), "1", "a new notice after reading counts again");

  html = await get(`/web/threads?archived=0&active=${INBOX_THREAD_ID}`);
  assert.equal(badge(html), null, "a sidebar refresh while the Inbox is open keeps it read");
});

test("opening another thread does not mark the Inbox read", async (t) => {
  w.exec("DELETE FROM config WHERE key = 'web_inbox_seen_seq'");
  const get = await startApp(t);
  const html = await get("/?thread=t-other");
  assert.ok(Number(badge(html)) > 0);
});
