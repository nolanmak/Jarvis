// #3234 — Quick refine on an app approval card: the Discord select's presets
// as one-tap chips in the Revise panel, sent as action.resolve quick_refine.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const { initDb, getDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { createFragmentRoutes } = require("../dist/web/fragments");
const { REFINE_PRESETS } = require("../dist/web/refinePresets");

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "wq-"));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));
{
  const db = getDb();
  const now = Date.now();
  db.prepare("INSERT INTO emails(messageId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?)")
    .run("m1", "Riley <riley@example.com>", "Renewal terms", now, "gmail", "dm");
  db.prepare(`INSERT INTO actions(id,messageId,fromEmail,recipientEmail,subject,draftBody,status,createdAt,updatedAt)
     VALUES (?,?,?,?,?,?,?,?,?)`)
    .run("a-1", "m1", "Riley <riley@example.com>", "riley@vendor.example", "Re: Renewal terms", "Sounds good.", "pending", now, now);
  db.exec("ALTER TABLE actions ADD COLUMN scheduledAtMs INTEGER");
}

async function fakeDaemon(t, reply) {
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "wqd-"));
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

async function startApp(t) {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.use(express.urlencoded({ extended: true }));
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => { server.close(); readDb.close(); });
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

test("the app's presets are the Discord select's, in order", () => {
  const rust = fs.readFileSync(path.join(__dirname, "..", "crates", "augmentagent-approval-discord", "src", "presets.rs"), "utf8");
  const table = rust.slice(rust.indexOf("pub const PRESETS"), rust.indexOf("pub const MAX_REDRAFT_ITERATIONS"));
  const rows = [...table.matchAll(/id: "([^"]+)",\s*label: "([^"]+)"/g)].map((m) => ({ id: m[1], label: m[2] }));
  assert.ok(rows.length >= 6);
  assert.deepEqual(REFINE_PRESETS, rows);
});

test("the Revise panel offers every preset as a one-tap chip", async (t) => {
  const call = await startApp(t);
  const { html } = await call("GET", "/web/approvals");
  const start = html.indexOf('data-action-id="a-1"');
  const card = html.slice(start, html.indexOf("</form>", start));
  const revise = card.slice(card.indexOf('class="j-revise"'));
  for (const p of REFINE_PRESETS) {
    assert.ok(revise.includes(`name="preset" value="${p.id}"`), p.id);
    assert.ok(revise.includes(`>${p.label.replace("&", "&amp;")}<`), p.label);
  }
  assert.match(revise, /hx-vals='\{"verb":"quick_refine"\}'/);
});

test("a chip sends quick_refine with its preset and nothing else", async (t) => {
  const requests = await fakeDaemon(t, () => ({ ok: true, outcome: { kind: "revised", summary: "Revised." } }));
  const call = await startApp(t);
  const res = await call("POST", "/web/approvals/a-1", { verb: "quick_refine", preset: "shorter", note: "" });
  assert.equal(res.status, 200);
  assert.deepEqual(requests[0], { v: 1, op: "action.resolve", action_id: "a-1", verb: "quick_refine", preset: "shorter" });

  const none = await call("POST", "/web/approvals/a-1", { verb: "quick_refine" });
  assert.equal(none.status, 400);
  const unknown = await call("POST", "/web/approvals/a-1", { verb: "quick_refine", preset: "explode" });
  assert.equal(unknown.status, 400);
  assert.equal(requests.length, 1, "bad presets never reach the daemon");
});

test("the daemon's refine-limit refusal reaches the owner", async (t) => {
  await fakeDaemon(t, () => ({ ok: false, code: "bad_request", error: "Refine limit reached for this draft. Approve, Skip, or use Revise for a free-form edit." }));
  const call = await startApp(t);
  const res = await call("POST", "/web/approvals/a-1", { verb: "quick_refine", preset: "warmer" });
  assert.equal(res.status, 400);
  assert.match(res.html, /Refine limit reached/);
});
