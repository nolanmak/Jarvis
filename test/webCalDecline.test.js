// #3234 — Decline invite in the app: invites calendar auto-accept answered in
// the last week show in the approvals rail with the Discord notice's Decline,
// sent as action.resolve cal_decline.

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
const dir = fs.mkdtempSync(path.join(tmpRoot, "wk-"));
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
  const email = db.prepare("INSERT INTO emails(messageId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,'gcal','rsvp_auto')");
  const receipt = db.prepare(`INSERT INTO actions(id,messageId,fromEmail,subject,draftBody,status,createdAt,updatedAt)
     VALUES (?,?,'owner@example.test',?,?,'sent',?,?)`);
  const day = 86_400_000;
  email.run("r1", "owner@example.test", "Auto-RSVP accepted: Weekly sync", now);
  receipt.run("rsvp-new", "r1", "Auto-RSVP accepted: Weekly sync", "✅ Accepted <Weekly sync> Tue 10:00", now, now);
  email.run("r2", "owner@example.test", "Auto-RSVP accepted: Offsite", now);
  receipt.run("rsvp-declined", "r2", "Auto-RSVP accepted: Offsite", "✅ Accepted Offsite\ndeclined via Discord at 2030-01-01T00:00:00Z", now, now);
  email.run("r3", "owner@example.test", "Auto-RSVP accepted: Old", now);
  receipt.run("rsvp-old", "r3", "Auto-RSVP accepted: Old", "✅ Accepted Old", now - 8 * day, now - 8 * day);
}

async function fakeDaemon(t, reply) {
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "wkd-"));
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

test("recent undeclined auto-answers show with Decline; declined and old ones do not", async (t) => {
  const call = await startApp(t);
  const { html } = await call("GET", "/web/approvals");
  const start = html.indexOf('data-action-id="rsvp-new"');
  assert.ok(start >= 0, "recent auto-answer listed");
  const card = html.slice(start, html.indexOf("</form>", start));
  assert.match(card, /Accepted &lt;Weekly sync&gt; Tue 10:00/);
  assert.match(card, /<button type="submit" name="verb" value="cal_decline"[^>]*>Decline<\/button>/);
  assert.ok(!html.includes('data-action-id="rsvp-declined"'));
  assert.ok(!html.includes('data-action-id="rsvp-old"'));
  assert.match(html, /Calendar auto-answers/);
});

test("Decline sends cal_decline and reports the answer", async (t) => {
  const requests = await fakeDaemon(t, () => ({ ok: true, outcome: { kind: "calendar_responded", summary: "Responded declined to Weekly sync." } }));
  const call = await startApp(t);
  const res = await call("POST", "/web/approvals/rsvp-new", { verb: "cal_decline" });
  assert.equal(res.status, 200);
  assert.deepEqual(requests[0], { v: 1, op: "action.resolve", action_id: "rsvp-new", verb: "cal_decline" });
  assert.match(res.html, /Responded declined to Weekly sync/);
});
