// Composer attachments: the dashboard stages each file beside the daemon
// socket and turn.submit names the staged uploads by id.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const { initDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { createWebRoutes } = require("../dist/web/routes");
const { createFragmentRoutes } = require("../dist/web/fragments");
const uploads = require("../dist/web/uploads");

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "wa-"));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));
{
  const db = new (require("better-sqlite3"))(dbPath);
  db.exec(`CREATE TABLE web_threads(id TEXT PRIMARY KEY, title TEXT NOT NULL,
      title_set INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
      updated_at INTEGER NOT NULL, changed_at INTEGER NOT NULL,
      pinned INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE web_chat_messages(seq INTEGER PRIMARY KEY AUTOINCREMENT,
      thread_id TEXT NOT NULL, turn_id TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
      created_at INTEGER NOT NULL, UNIQUE(turn_id, role));
    CREATE TABLE web_turns(turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, text_sha256 TEXT NOT NULL,
      status TEXT NOT NULL, error_code TEXT NULL, error TEXT NULL, created_at INTEGER NOT NULL,
      updated_at INTEGER NOT NULL, finished_at INTEGER NULL);
    INSERT INTO web_threads(id,title,created_at,updated_at,changed_at) VALUES ('t1','T',1,1,1);`);
  db.close();
}

const TURN = (n) => `0193a000-0000-7000-8000-${String(n).padStart(12, "0")}`;

async function fakeDaemon(t) {
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "wad-"));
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
      conn.end(JSON.stringify({ ok: true, turn_id: req.turn_id, status: "queued" }) + "\n");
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
  return { requests, sockDir };
}

async function startApp(t) {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.use(express.json());
  app.use(express.urlencoded({ extended: true }));
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createWebRoutes({ readDb: () => readDb }));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.close();
    readDb.close();
  });
  return `http://127.0.0.1:${server.address().port}`;
}

function upload(base, name, type, bytes) {
  return fetch(base + "/api/web/uploads", {
    method: "POST",
    headers: {
      "content-type": "application/octet-stream",
      "x-filename": encodeURIComponent(name),
      "x-file-type": type,
    },
    body: bytes,
  });
}

test("an upload is staged owner-only beside the daemon socket", async (t) => {
  const { sockDir } = await fakeDaemon(t);
  const base = await startApp(t);
  const res = await upload(base, "Screen shot ü.png", "image/png", Buffer.from("png-bytes"));
  assert.equal(res.status, 201);
  const body = await res.json();
  assert.match(body.id, uploads.UPLOAD_ID_RE);
  assert.deepEqual({ name: body.name, mime: body.mime, size: body.size }, { name: "Screen shot ü.png", mime: "image/png", size: 9 });

  const staged = path.join(sockDir, "web-uploads", body.id);
  assert.equal(fs.readFileSync(staged, "utf8"), "png-bytes");
  assert.equal(fs.statSync(staged).mode & 0o777, 0o600);
  assert.equal(fs.statSync(path.dirname(staged)).mode & 0o777, 0o700);
  assert.deepEqual(JSON.parse(fs.readFileSync(staged + ".json", "utf8")), { name: "Screen shot ü.png", mime: "image/png", size: 9 });

  const del = await fetch(`${base}/api/web/uploads/${body.id}`, { method: "DELETE" });
  assert.equal(del.status, 200);
  assert.equal(fs.existsSync(staged), false);
  assert.equal(fs.existsSync(staged + ".json"), false);
});

test("uploads refuse an empty body, a missing name and an oversize file", async (t) => {
  await fakeDaemon(t);
  const base = await startApp(t);
  assert.equal((await upload(base, "a.txt", "text/plain", Buffer.alloc(0))).status, 400);
  const noName = await fetch(base + "/api/web/uploads", {
    method: "POST",
    headers: { "content-type": "application/octet-stream" },
    body: Buffer.from("x"),
  });
  assert.equal(noName.status, 400);
  const big = await upload(base, "big.bin", "application/octet-stream", Buffer.alloc(uploads.MAX_UPLOAD_BYTES + 1));
  assert.equal(big.status, 413);
  assert.equal((await fetch(`${base}/api/web/uploads/../../etc`, { method: "DELETE" })).status, 404);
});

test("submit forwards attachment ids, and attachments alone are a message", async (t) => {
  const { requests } = await fakeDaemon(t);
  const base = await startApp(t);
  const a = await (await upload(base, "a.png", "image/png", Buffer.from("a"))).json();
  const b = await (await upload(base, "b.pdf", "application/pdf", Buffer.from("b"))).json();

  const form = new URLSearchParams([["turn_id", TURN(1)], ["text", ""], ["attachments", a.id], ["attachments", b.id]]);
  const res = await fetch(`${base}/web/threads/t1/turns`, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: form.toString(),
  });
  assert.equal(res.status, 200, await res.text());
  assert.deepEqual(requests.at(-1), {
    v: 1, op: "turn.submit", thread_id: "t1", turn_id: TURN(1), text: "", attachments: [a.id, b.id],
  });

  const one = await fetch(`${base}/api/web/threads/t1/turns`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ turn_id: TURN(2), text: "look", attachments: [a.id] }),
  });
  assert.equal(one.status, 202);
  assert.deepEqual(requests.at(-1).attachments, [a.id]);
});

test("submit refuses unknown, malformed and too many attachments", async (t) => {
  const { requests } = await fakeDaemon(t);
  const base = await startApp(t);
  const post = (body) =>
    fetch(`${base}/api/web/threads/t1/turns`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    });
  assert.equal((await post({ turn_id: TURN(3), text: "x", attachments: ["../../etc/passwd"] })).status, 400);
  assert.equal((await post({ turn_id: TURN(3), text: "x", attachments: ["0193a000-0000-4000-8000-000000000000"] })).status, 400);
  assert.equal((await post({ turn_id: TURN(3), text: "", attachments: [] })).status, 400);
  const ids = [];
  for (let i = 0; i <= uploads.MAX_ATTACHMENTS; i++) {
    ids.push((await (await upload(base, `f${i}.txt`, "text/plain", Buffer.from("x"))).json()).id);
  }
  assert.equal((await post({ turn_id: TURN(3), text: "x", attachments: ids })).status, 400);
  assert.equal(requests.length, 0);
});

test("stale uploads are swept", (t) => {
  const root = fs.mkdtempSync(path.join(tmpRoot, "was-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const old = path.join(root, "0193a000-0000-4000-8000-000000000001");
  const fresh = path.join(root, "0193a000-0000-4000-8000-000000000002");
  for (const f of [old, old + ".json", fresh, fresh + ".json"]) fs.writeFileSync(f, "x");
  const past = new Date(Date.now() - uploads.STALE_UPLOAD_MS - 1000);
  fs.utimesSync(old, past, past);
  fs.utimesSync(old + ".json", past, past);
  uploads.sweepStaleUploads(root);
  assert.deepEqual(fs.readdirSync(root).sort(), [path.basename(fresh), path.basename(fresh) + ".json"]);
});

test("the composer has an attach button, a file picker and a chip list", async (t) => {
  await fakeDaemon(t);
  const base = await startApp(t);
  const html = await (await fetch(`${base}/?thread=t1`)).text();
  assert.match(html, /<button type="button" class="j-attach" data-action="attach" aria-label="Attach files">/);
  assert.match(html, /<input type="file" id="attach-input" multiple hidden/);
  assert.match(html, /<div id="attach-list" class="j-attach-list"/);
});
