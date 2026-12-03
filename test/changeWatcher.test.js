// #3095 — the change watcher streams wiki_touches rows as `wiki_touch` and a
// moved brain-graph cache key as `wiki_changed`.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const Database = require("better-sqlite3");
const { ReadDb } = require("../dist/web/readDb");
const { ChangeWatcher } = require("../dist/web/changeWatcher");
const { createWebRoutes } = require("../dist/web/routes");

// Copied from crates/augmentagent-store/src/wiki_touches.rs; keep in step with it.
const TOUCH_DDL = `
CREATE TABLE IF NOT EXISTS wiki_touches (
  id INTEGER PRIMARY KEY,
  path TEXT NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN ('read','write','search_hit')),
  actor TEXT NOT NULL,
  at_ms INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_wiki_touches_at ON wiki_touches(at_ms);
`;

function tempDb(t, ddl = TOUCH_DDL) {
  const dir = fs.mkdtempSync(path.join(os.platform() === "darwin" ? "/tmp" : os.tmpdir(), "cw-"));
  const dbPath = path.join(dir, "data.db");
  const w = new Database(dbPath);
  w.exec(ddl);
  const readDb = new ReadDb(dbPath);
  t.after(() => {
    readDb.close();
    w.close();
    fs.rmSync(dir, { recursive: true, force: true });
  });
  const touch = (p, kind, at, actor = "agent") =>
    w.prepare("INSERT INTO wiki_touches(path,kind,actor,at_ms) VALUES (?,?,?,?)").run(p, kind, actor, at);
  return { w, readDb, touch };
}

function record(watcher) {
  const seen = [];
  watcher.on("event", (ev) => seen.push(ev));
  return seen;
}

test("wiki_touch: each row is emitted once, including a same-millisecond row at the boundary", (t) => {
  const { w, readDb, touch } = tempDb(t);
  const watcher = new ChangeWatcher(readDb, { now: () => 50 });
  const seen = record(watcher);
  touch("people/old.md", "read", 10); // before the watcher started
  touch("people/ada.md", "read", 200);
  watcher.tick();
  assert.deepEqual(seen, [{ type: "wiki_touch", path: "people/ada.md", kind: "read", actor: "agent", at_ms: 200 }]);
  watcher.tick(); // no commit since: nothing re-emitted
  w.exec("CREATE TABLE unrelated(x INTEGER)");
  watcher.tick(); // an unrelated commit: the boundary row is not re-emitted
  assert.equal(seen.length, 1);
  touch("orgs/acme.md", "write", 200, "owner"); // same millisecond as the boundary
  watcher.tick();
  assert.deepEqual(seen.slice(1), [{ type: "wiki_touch", path: "orgs/acme.md", kind: "write", actor: "owner", at_ms: 200 }]);
  touch("people/ada.md", "search_hit", 201);
  watcher.tick();
  assert.deepEqual(seen.slice(2).map((e) => [e.path, e.kind, e.at_ms]), [["people/ada.md", "search_hit", 201]]);
});

test("a missing wiki_touches table reads as no touches", (t) => {
  const { readDb } = tempDb(t, "CREATE TABLE other(x INTEGER)");
  const watcher = new ChangeWatcher(readDb, { now: () => 50 });
  const seen = record(watcher);
  watcher.tick();
  assert.deepEqual(seen, []);
});

test("wiki_changed fires when the cache key moves, not on the first read", async (t) => {
  const { readDb } = tempDb(t);
  let key = "k1";
  const watcher = new ChangeWatcher(readDb, { now: () => 50, wikiKey: async () => key });
  const seen = record(watcher);
  await watcher.checkWiki();
  await watcher.checkWiki();
  assert.deepEqual(seen, []);
  key = "k2";
  await watcher.checkWiki();
  assert.deepEqual(seen, [{ type: "wiki_changed" }]);
  await watcher.checkWiki();
  assert.equal(seen.length, 1);
});

test("a failing key read does not emit or stop later checks", async (t) => {
  const { readDb } = tempDb(t);
  let key = "k1";
  const watcher = new ChangeWatcher(readDb, {
    now: () => 50,
    wikiKey: async () => {
      if (key === "fail") throw new Error("git gone");
      return key;
    },
  });
  const seen = record(watcher);
  await watcher.checkWiki();
  key = "fail";
  const err = console.error;
  console.error = () => {};
  try {
    await watcher.checkWiki();
  } finally {
    console.error = err;
  }
  key = "k2";
  await watcher.checkWiki();
  assert.deepEqual(seen, [{ type: "wiki_changed" }]);
});

test("SSE carries wiki_touch and wiki_changed with the watcher's fields as data", async (t) => {
  const { readDb } = tempDb(t);
  const watcher = new ChangeWatcher(readDb);
  const app = express();
  app.use(createWebRoutes({ readDb: () => readDb, watcher: () => watcher }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  const ac = new AbortController();
  const res = await fetch(`http://127.0.0.1:${server.address().port}/api/web/events`, { signal: ac.signal });
  const reader = res.body.getReader();
  await reader.read(); // ": connected"
  watcher.emit("event", { type: "wiki_touch", path: "people/ada.md", kind: "read", actor: "agent", at_ms: 7 });
  watcher.emit("event", { type: "wiki_changed" });
  let text = "";
  while (!text.includes("event: wiki_changed")) text += new TextDecoder().decode((await reader.read()).value);
  ac.abort();
  assert.match(text, /event: wiki_touch\ndata: \{"path":"people\/ada.md","kind":"read","actor":"agent","at_ms":7\}\n\n/);
  assert.match(text, /event: wiki_changed\ndata: \{\}\n\n/);
});
