// #2719 — Jarvis Dashboard approvals rail (spec §5.2.2, §5.4 approval card).
// Render tests with fixture actions and every outcome rendering.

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
const dir = fs.mkdtempSync(path.join(tmpRoot, "wp-"));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

{
  const db = getDb();
  const now = Date.now();
  const email = db.prepare(
    "INSERT INTO emails(messageId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?)",
  );
  const action = db.prepare(
    `INSERT INTO actions(id,messageId,fromEmail,recipientEmail,subject,draftBody,status,createdAt,updatedAt)
     VALUES (?,?,?,?,?,?,?,?,?)`,
  );
  email.run("m1", "Riley <riley@example.com>", "Renewal terms", now, "gmail", "dm");
  email.run("m2", "casey#1234", "Lunch Friday?", now, "discord", "dm");
  email.run("m3", "ops@example.com", "Old thread", now, "gmail", "dm");
  action.run("a-old", "m1", "Riley <riley@example.com>", "riley@vendor.example", "Re: Renewal terms",
    "Hi Riley,\nWe can accept the price <b>if</b> priority support stays.", "pending", now - 60_000, now - 60_000);
  action.run("a-new", "m2", "casey#1234", null, "Lunch Friday?", "Friday works, see you at noon.", "pending", now, now);
  action.run("a-done", "m3", "ops@example.com", null, "Old thread", "Done already", "sent", now, now);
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

test("the rail lists pending actions newest first with escaped previews and the three verbs", async (t) => {
  const call = await startApp(t);
  const res = await call("GET", "/web/approvals");
  assert.equal(res.status, 200);
  const html = res.html;
  assert.match(html, /^<div id="approvals"[^>]*hx-get="\/web\/approvals"[^>]*hx-trigger="every 20s, jarvis:refresh"/);
  assert.ok(html.indexOf('data-action-id="a-new"') < html.indexOf('data-action-id="a-old"'), "newest first");
  assert.ok(!html.includes("a-done"), "only pending actions");
  // Recipient override wins over the sender; the kind is shown.
  assert.match(html, /riley@vendor\.example/);
  assert.match(html, /Discord/);
  // Previews are escaped plain text with line breaks, never markdown or HTML.
  assert.ok(html.includes("Hi Riley,<br>We can accept the price &lt;b&gt;if&lt;/b&gt; priority support stays."));
  assert.ok(!html.includes("<b>if</b>"));
  const card = html.slice(html.indexOf('data-action-id="a-old"'));
  assert.match(card, /hx-post="\/web\/approvals\/a-old"/);
  for (const verb of ["approve", "skip", "revise"]) assert.match(card, new RegExp(`name="verb" value="${verb}"`));
  assert.match(card, /<textarea[^>]*name="note"/);
  // The count badge updates out of band.
  assert.match(html, /id="approvals-count"[^>]*hx-swap-oob="true"[^>]*>2</);
});

test("the app shell renders the rail and the approvals count in the bottom bar", async (t) => {
  const call = await startApp(t);
  const html = (await call("GET", "/")).html;
  assert.match(html, /<div id="approvals"/);
  assert.match(html, /<nav class="j-tabbar"[\s\S]*id="approvals-count"[^>]*>2</);
  assert.ok(html.includes('<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">'));
});

const OUTCOMES = {
  approved: { kind: "approved", summary: "Sent to riley@vendor.example" },
  revised: { kind: "revised", summary: "Revised; a new draft is pending." },
  scheduled: { kind: "scheduled", summary: "Scheduled.", local: "Mon 9:00 AM" },
  failed: { kind: "failed", summary: "Send failed.", message: "SMTP 550 mailbox unavailable" },
  manual_send_ready: { kind: "manual_send_ready", summary: "Ready to send by hand.", text: "Friday <works>, see you", link: "https://discord.com/channels/@me/123" },
};

test("resolving renders the outcome summary, with failed and manual_send_ready special-cased", async (t) => {
  let outcome = OUTCOMES.approved;
  const requests = await fakeDaemon(t, () => ({ ok: true, outcome }));
  const call = await startApp(t);

  for (const [kind, o] of Object.entries(OUTCOMES)) {
    outcome = o;
    const res = await call("POST", "/web/approvals/a-old", { verb: "approve", note: "" });
    assert.equal(res.status, 200, kind);
    assert.match(res.html, /^<div id="approvals"/, kind);
    const oob = res.html.slice(res.html.indexOf('hx-swap-oob="afterbegin:#approval-outcomes"'));
    assert.ok(oob.length > 40, `${kind} outcome swapped in out of band`);
    assert.ok(oob.includes(o.summary.replace("<", "&lt;")), `${kind} summary`);
    assert.match(oob, new RegExp(`j-outcome-${kind}`));
  }
  // An empty note is not sent with approve.
  assert.deepEqual(requests[0], { v: 1, op: "action.resolve", action_id: "a-old", verb: "approve" });

  outcome = OUTCOMES.failed;
  const failed = (await call("POST", "/web/approvals/a-old", { verb: "approve" })).html;
  assert.match(failed, /SMTP 550 mailbox unavailable/);

  outcome = OUTCOMES.scheduled;
  assert.match((await call("POST", "/web/approvals/a-old", { verb: "approve" })).html, /Mon 9:00 AM/);

  outcome = OUTCOMES.manual_send_ready;
  const manual = (await call("POST", "/web/approvals/a-old", { verb: "approve" })).html;
  assert.match(manual, /Not sent: send this yourself/);
  assert.match(manual, /<textarea[^>]*readonly[^>]*>Friday &lt;works&gt;, see you<\/textarea>/);
  assert.match(manual, /data-action="copy"/);
  assert.match(manual, /href="https:\/\/discord\.com\/channels\/@me\/123"[^>]*rel="noopener noreferrer"/);

  outcome = { ...OUTCOMES.manual_send_ready, link: "javascript:alert(1)" };
  const unsafe = (await call("POST", "/web/approvals/a-old", { verb: "approve" })).html;
  assert.ok(!unsafe.includes("javascript:"), "unsafe links are dropped");

  outcome = OUTCOMES.revised;
  await call("POST", "/web/approvals/a-old", { verb: "revise", note: "Shorter please" });
  assert.deepEqual(requests.at(-1), { v: 1, op: "action.resolve", action_id: "a-old", verb: "revise", note: "Shorter please" });
});

test("resolve errors render in the toast with the mapped status", async (t) => {
  await fakeDaemon(t, () => ({ ok: false, code: "already_resolved", error: "already" }));
  const call = await startApp(t);
  const res = await call("POST", "/web/approvals/a-old", { verb: "skip" });
  assert.equal(res.status, 409);
  assert.equal(res.headers.get("hx-retarget"), "#j-toast");
  assert.match(res.html, /Already resolved elsewhere/);
  const bad = await call("POST", "/web/approvals/a-old", { verb: "revise", note: "  " });
  assert.equal(bad.status, 400);
  assert.match(bad.html, /revise needs a note/);
});

test("a revised card is marked fresh and the revise button says what it does", async (t) => {
  await fakeDaemon(t, () => ({ ok: true, outcome: { kind: "revised", summary: "Draft revised." } }));
  const call = await startApp(t);
  const html = (await call("POST", "/web/approvals/a-old", { verb: "revise", note: "Shorter please" })).html;
  const card = html.slice(html.indexOf('data-action-id="a-old"') - 80, html.indexOf('data-action-id="a-old"') + 600);
  assert.match(card, /class="j-card is-fresh"/);
  assert.match(html, /Revised just now/);
  const other = html.slice(html.indexOf('data-action-id="a-new"') - 80, html.indexOf('data-action-id="a-new"'));
  assert.ok(!other.includes("is-fresh"), "only the revised card is marked");
  assert.match(html, /value="revise"[^>]*data-busy-label="Revising…"[^>]*>Send revision</);
  assert.ok(!html.includes("Send note"));
  assert.match(html, /value="approve"[^>]*data-busy-label="Sending…"/);
});

test("card subjects: email keeps its subject, a chat compose hides its first draft", () => {
  const { cardSubject } = require("../dist/web/fragments");
  assert.equal(cardSubject({ platform: "gmail", subject: "Re: Renewal terms" }), "Re: Renewal terms");
  assert.equal(cardSubject({ platform: "imessage", subject: "iMessage: Charlotte" }), "iMessage: Charlotte");
  assert.equal(
    cardSubject({ platform: "imessage", subject: "Of course. Really glad it ended up being such a good one, chaos and all." }),
    null,
    "a compose card's subject is its original draft, never shown above the revised text",
  );
  assert.equal(cardSubject({ platform: "whatsapp", subject: "" }), null);
});

test("a card created in a web turn shows under that turn with a link to the rail", async (t) => {
  const db = getDb();
  const now = Date.now();
  db.exec(`
    CREATE TABLE IF NOT EXISTS web_threads(id TEXT PRIMARY KEY, title TEXT NOT NULL,
      title_set INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
      updated_at INTEGER NOT NULL, changed_at INTEGER NOT NULL,
      pinned INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS web_chat_messages(seq INTEGER PRIMARY KEY AUTOINCREMENT,
      thread_id TEXT NOT NULL, turn_id TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
      created_at INTEGER NOT NULL, UNIQUE(turn_id, role));
    CREATE TABLE IF NOT EXISTS web_turns(turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, text_sha256 TEXT NOT NULL,
      status TEXT NOT NULL, error_code TEXT NULL, error TEXT NULL, created_at INTEGER NOT NULL,
      updated_at INTEGER NOT NULL, finished_at INTEGER NULL);`);
  db.prepare("INSERT INTO web_threads(id,title,created_at,updated_at,changed_at,archived) VALUES (?,?,?,?,?,?)")
    .run("th-1", "reply to charlotte", now, now, now, 0);
  db.prepare("INSERT INTO web_turns(turn_id,thread_id,text_sha256,status,created_at,updated_at) VALUES (?,?,?,?,?,?)")
    .run("tu-1", "th-1", "x", "done", now, now);
  const msg = db.prepare("INSERT INTO web_chat_messages(thread_id,turn_id,role,text,created_at) VALUES (?,?,?,?,?)");
  msg.run("th-1", "tu-1", "owner", "reply to charlotte", now);
  msg.run("th-1", "tu-1", "jarvis", "Drafted it.", now + 1);
  db.prepare("INSERT INTO emails(messageId,threadId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?,?)")
    .run("ic-1", "imessage:+15555550100", "Synthetic Jane <+15555550100>", "hi", now, "imessage", "compose");
  db.prepare(`INSERT INTO actions(id,messageId,threadId,fromEmail,subject,draftBody,status,createdAt,updatedAt)
              VALUES (?,?,?,?,?,?,?,?,?)`)
    .run("a-web", "ic-1", "imessage:+15555550100", "Synthetic Jane <+15555550100>", "hi", "Hi Jane", "superseded", now, now);
  db.prepare("INSERT INTO action_origins(action_id,session,created_at) VALUES (?,?,?)").run("a-web", "web:th-1:tu-1", now);
  const call = await startApp(t);
  const html = (await call("GET", "/web/threads/th-1/log")).html;
  assert.match(html, /data-approval-id="a-web"/);
  assert.match(html, /Draft to Synthetic Jane/);
  assert.match(html, /Replaced by a newer draft/);
  assert.ok(!html.includes('data-action="open-approval" data-id="a-web"'), "a resolved card has no open link");
  db.prepare("UPDATE actions SET status='pending' WHERE id='a-web'").run();
  const open = (await call("GET", "/web/threads/th-1/log")).html;
  assert.match(open, /data-action="open-approval" data-id="a-web"[^>]*>Open in approvals</);
  db.prepare("UPDATE actions SET status='superseded' WHERE id='a-web'").run();
});

test("an approval's conversation lists its thread oldest first and marks the owner", async (t) => {
  const db = getDb();
  const email = db.prepare("INSERT INTO emails(messageId,threadId,fromEmail,subject,body,receivedAt,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?,?,?,?)");
  email.run("cv-1", "imessage:+15555550111", "+15555550111", "x", "how was thanksgiving?", "2026-11-27T10:00:00-05:00", 1, "imessage", "dm");
  email.run("cv-2", "imessage:+15555550111", "me", "x", "great, <hosted> 12 people", "2026-11-27T11:00:00-05:00", 2, "imessage", "dm");
  email.run("cv-3", "imessage:+15555550111", "+15555550111", "x", "wow nice", "2026-11-27T12:00:00-05:00", 3, "imessage", "dm");
  db.prepare(`INSERT INTO actions(id,messageId,threadId,fromEmail,subject,draftBody,status,createdAt,updatedAt)
              VALUES (?,?,?,?,?,?,?,?,?)`)
    .run("a-cv", "cv-3", "imessage:+15555550111", "+15555550111", "x", "thanks!", "superseded", 1, 1);
  const call = await startApp(t);
  const res = await call("GET", "/web/approvals/a-cv/conversation");
  assert.equal(res.status, 200);
  const order = ["how was thanksgiving?", "great, &lt;hosted&gt; 12 people", "wow nice"].map((s) => res.html.indexOf(s));
  assert.ok(order.every((i) => i >= 0) && order[0] < order[1] && order[1] < order[2], "oldest first, escaped");
  assert.match(res.html, /j-convo-msg is-mine[\s\S]*?You/);
  const missing = await call("GET", "/web/approvals/nope/conversation");
  assert.notEqual(missing.status, 200);
});
