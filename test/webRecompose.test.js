// #3234 — Recompose in the app: approving a draft a newer one superseded says
// why (Discord's #1199 copy) and, when the draft can come back, offers the
// Discord recovery button's Recompose.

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

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "wr-"));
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
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "wrd-"));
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

const outcomeOf = (html) => html.slice(html.indexOf('class="j-outcome'));

test("a recomposable superseded draft explains itself and offers Recompose", async (t) => {
  const requests = await fakeDaemon(t, (req) => req.verb === "approve"
    ? { ok: true, outcome: { kind: "superseded", summary: "A newer version replaced this draft. Act on the newest card for this thread.", recompose: true } }
    : { ok: true, outcome: { kind: "recomposed", summary: "Draft restored for approval." } });
  const call = await startApp(t);
  const res = await call("POST", "/web/approvals/a-1", { verb: "approve" });
  assert.equal(res.status, 200);
  const o = outcomeOf(res.html);
  assert.match(o, /A newer version replaced this draft/);
  assert.match(o, /j-outcome-manual/, "stays on screen; not a success");
  assert.ok(!o.slice(0, o.indexOf(">")).includes("data-autodismiss"));
  assert.match(o, /<button[^>]*hx-post="\/web\/approvals\/a-1"[^>]*hx-vals='\{"verb":"recompose"\}'[^>]*>Recompose<\/button>/);

  const restored = await call("POST", "/web/approvals/a-1", { verb: "recompose" });
  assert.equal(restored.status, 200);
  assert.deepEqual(requests[1], { v: 1, op: "action.resolve", action_id: "a-1", verb: "recompose" });
  assert.match(outcomeOf(restored.html), /Draft restored for approval/);
});

test("a superseded draft that cannot come back gets the reason and no button", async (t) => {
  await fakeDaemon(t, () => ({ ok: true, outcome: { kind: "superseded", summary: "You already handled this thread, so the draft was retired — nothing left to send.", recompose: false } }));
  const call = await startApp(t);
  const res = await call("POST", "/web/approvals/a-1", { verb: "approve" });
  const o = outcomeOf(res.html);
  assert.match(o, /You already handled this thread/);
  assert.ok(!o.includes("Recompose"));
});
