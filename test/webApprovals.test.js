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

// #2816 — send times render in the owner's zone, like the daemon's.
process.env.AUGMENTAGENT_TIMEZONE = "America/New_York";
// Mon Jan 7 2030, 9:00 AM EST / Tue Jan 8 2030, 2:30 PM EST.
const MON_9AM = Date.UTC(2030, 0, 7, 14, 0);
const TUE_230PM = Date.UTC(2030, 0, 8, 19, 30);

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
  // The daemon's #500 migration; a pending row with a time is a proposal (#502).
  db.exec("ALTER TABLE actions ADD COLUMN scheduledAtMs INTEGER");
  db.prepare("UPDATE actions SET scheduledAtMs = ? WHERE id = 'a-new'").run(TUE_230PM);
  email.run("m4", "Sam <sam@example.com>", "Intro", now, "gmail", "dm");
  email.run("m5", "Alex <alex@example.com>", "Follow up", now, "slack", "dm");
  const armed = db.prepare(
    `INSERT INTO actions(id,messageId,fromEmail,subject,draftBody,status,createdAt,updatedAt,scheduledAtMs)
     VALUES (?,?,?,?,?,'scheduled',?,?,?)`,
  );
  armed.run("s-late", "m5", "Alex <alex@example.com>", "Re: Follow up", "Following up <soon>.", now, now, TUE_230PM);
  armed.run("s-soon", "m4", "Sam <sam@example.com>", "Re: Intro", "Great to meet you.", now, now, MON_9AM);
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

// --- #2816 web scheduling ---

function cardOf(html, id) {
  const start = html.indexOf(`data-action-id="${id}"`);
  assert.ok(start >= 0, `card ${id}`);
  const end = html.indexOf("</form>", start);
  return html.slice(start, end);
}

test("each pending card has a Schedule picker: presets one tap away plus custom text", async (t) => {
  const call = await startApp(t);
  const card = cardOf((await call("GET", "/web/approvals")).html, "a-old");
  assert.match(card, /<button type="button"[^>]*data-action="schedule"[^>]*>Schedule</);
  const panel = card.slice(card.indexOf('class="j-schedule"'));
  assert.match(card, /class="j-schedule"[^>]*hidden/);
  const chips = [...panel.matchAll(/<button[^>]*name="when" value="([^"]+)"[^>]*>([^<]+)</g)];
  assert.ok(chips.length >= 6, "a handful of presets");
  for (const [chip] of chips) {
    assert.match(chip, /hx-post="\/web\/approvals\/a-old"/);
    assert.match(chip, /hx-vals='\{"verb":"schedule"\}'/);
  }
  assert.deepEqual(chips.slice(0, 2).map((c) => [c[1], c[2]]), [["in1h", "In 1 hour"], ["in3h", "In 3 hours"]]);
  assert.match(panel, /<input[^>]*name="when_text"[^>]*enterkeyhint="send"/);
  assert.match(panel, /<button type="submit" name="verb" value="schedule"/);
  assert.match(panel, /EST|EDT/, "the picker names the owner's clock");
});

test("the web presets are daemon presets with the same labels", async () => {
  const { WEB_SCHEDULE_PRESETS } = require("../dist/web/sendTime.logic");
  const rust = fs.readFileSync(
    path.join(__dirname, "..", "crates", "augmentagent-approval-discord", "src", "timeparse.rs"), "utf8");
  const table = rust.slice(rust.indexOf("pub const SCHEDULE_PRESETS"), rust.indexOf("];", rust.indexOf("pub const SCHEDULE_PRESETS")));
  const daemon = new Map([...table.matchAll(/\("([^"]+)", "([^"]+)"\)/g)].map((m) => [m[2], m[1]]));
  assert.ok(daemon.size >= 10);
  for (const { token, label } of WEB_SCHEDULE_PRESETS) assert.equal(daemon.get(token), label, token);
});

test("a pending card with a proposed send time shows when Approve will send", async (t) => {
  const call = await startApp(t);
  const html = (await call("GET", "/web/approvals")).html;
  assert.match(cardOf(html, "a-new"), /class="j-card-sends"[^>]*>[\s\S]*Sends Tue Jan 8, 2:30 PM EST/);
  assert.ok(!cardOf(html, "a-old").includes("j-card-sends"), "no proposal, no marker");
});

test("scheduled sends get their own section, soonest first, with Send now, Back to queue and Cancel", async (t) => {
  const call = await startApp(t);
  const html = (await call("GET", "/web/approvals")).html;
  const section = html.slice(html.indexOf('class="j-scheduled"'));
  assert.match(section, /<h2[^>]*>Scheduled <span class="j-badge j-badge-quiet">2<\/span>/);
  assert.ok(section.indexOf('data-action-id="s-soon"') < section.indexOf('data-action-id="s-late"'), "soonest first");
  const soon = cardOf(html, "s-soon");
  assert.match(soon, /<time class="j-card-sendtime" datetime="2030-01-07T14:00:00.000Z">Mon Jan 7, 9:00 AM EST<\/time>/);
  assert.match(soon, /hx-post="\/web\/approvals\/s-soon"/);
  for (const verb of ["send_now", "back_to_queue", "cancel_schedule"]) {
    assert.match(soon, new RegExp(`name="verb" value="${verb}"`), verb);
  }
  assert.ok(!soon.includes('value="approve"'), "a scheduled send is not approved again");
  assert.ok(cardOf(html, "s-late").includes("Following up &lt;soon&gt;."), "previews stay escaped");
  // The badge counts what needs review; scheduled sends do not.
  assert.match(html, /id="approvals-count"[^>]*>2</);
});

test("scheduling posts the preset or the custom text as when; other verbs send none", async (t) => {
  const requests = await fakeDaemon(t, () => ({ ok: true, outcome: { kind: "scheduled", summary: "Scheduled for Mon Jan 7, 9:00 AM.", local: "Mon Jan 7, 9:00 AM" } }));
  const call = await startApp(t);
  const preset = await call("POST", "/web/approvals/a-old", { verb: "schedule", when: "in1h", when_text: "ignored", note: "" });
  assert.equal(preset.status, 200);
  assert.match(preset.html, /j-outcome-scheduled/);
  await call("POST", "/web/approvals/a-old", { verb: "schedule", when_text: " tomorrow 2pm ", note: "" });
  await call("POST", "/web/approvals/s-soon", { verb: "send_now" });
  await call("POST", "/web/approvals/s-soon", { verb: "back_to_queue" });
  await call("POST", "/web/approvals/s-late", { verb: "cancel_schedule" });
  assert.deepEqual(requests.map(({ v, op, ...r }) => r), [
    { action_id: "a-old", verb: "schedule", when: "in1h" },
    { action_id: "a-old", verb: "schedule", when: "tomorrow 2pm" },
    { action_id: "s-soon", verb: "send_now" },
    { action_id: "s-soon", verb: "back_to_queue" },
    { action_id: "s-late", verb: "cancel_schedule" },
  ]);
});

test("an unreadable send time shows the daemon's reason in the toast", async (t) => {
  await fakeDaemon(t, () => ({ ok: false, code: "bad_request", error: "that time is too soon — schedule at least 2 minutes out" }));
  const call = await startApp(t);
  const res = await call("POST", "/web/approvals/a-old", { verb: "schedule", when_text: "in 1m" });
  assert.equal(res.status, 400);
  assert.equal(res.headers.get("hx-retarget"), "#j-toast");
  assert.match(res.html, /schedule at least 2 minutes out/);
  const empty = await call("POST", "/web/approvals/a-old", { verb: "schedule", when_text: "  " });
  assert.equal(empty.status, 400);
  assert.match(empty.html, /schedule needs a send time/);
});

test("a double click's loser renders as nothing repeated, not as a failure", async (t) => {
  await fakeDaemon(t, () => ({ ok: true, outcome: { kind: "already_in_progress", summary: "Already being handled elsewhere — no duplicate was sent." } }));
  const call = await startApp(t);
  const html = (await call("POST", "/web/approvals/s-soon", { verb: "send_now" })).html;
  const oob = html.slice(html.indexOf('hx-swap-oob="afterbegin:#approval-outcomes"'));
  assert.match(oob, /j-outcome-already_in_progress/);
  assert.match(oob, /<strong>Nothing repeated<\/strong>/);
  assert.match(oob, /no duplicate was sent/);
  assert.ok(!oob.includes("j-outcome-bad") && !oob.includes(">Failed<"), "not shown as a failure");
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

// --- #3107 conversation drawer ---

function conversation(overrides = {}) {
  return {
    action_id: "a-old", status: "pending", platform: "gmail", counterpart: "Riley <riley@example.com>",
    subject: "Re: Renewal terms", compose: false, has_more: false, next_before: null, partial: false, reason: null,
    source: "mixed", open_link: null, draft_body: "Hi Riley,\nDeal <b>if</b> support stays.", original_body: null,
    messages: [
      { message_id: "m0", sender: "Riley <riley@example.com>", body: "Can we talk renewal?", timestamp_ms: MON_9AM - 3_600_000, from_me: false, is_trigger: false },
      { message_id: "m0b", sender: "owner@example.com", body: "Sure, send terms.", timestamp_ms: MON_9AM - 1_800_000, from_me: true, is_trigger: false },
      { message_id: "m1", sender: "Riley <riley@example.com>", body: "Terms: <script>x</script>\nprice up 5%", timestamp_ms: MON_9AM, from_me: false, is_trigger: true },
    ],
    ...overrides,
  };
}

test("every pending and scheduled card has a View conversation button", async (t) => {
  const call = await startApp(t);
  const html = (await call("GET", "/web/approvals")).html;
  for (const id of ["a-old", "a-new", "s-soon", "s-late"]) {
    assert.match(cardOf(html, id), new RegExp(`<button type="button"[^>]*data-action="view-conversation" data-conversation-id="${id}"[^>]*aria-haspopup="dialog"[^>]*aria-label="View conversation with [^"]+"`), id);
  }
});

test("the drawer renders the conversation oldest first with the owner's side, the trigger and the pending reply", async (t) => {
  const requests = await fakeDaemon(t, () => ({ ok: true, conversation: conversation() }));
  const call = await startApp(t);
  const res = await call("GET", "/web/approvals/a-old/conversation");
  assert.equal(res.status, 200);
  const html = res.html;
  assert.deepEqual(requests.map(({ v, ...r }) => r), [{ op: "conversation.read", action_id: "a-old" }]);
  // Header: platform tag, counterpart, subject; a close button with a label.
  assert.match(html, /<h2 id="conversation-title"[^>]*><span class="j-tag">Gmail<\/span><span>Riley &lt;riley@example\.com&gt;<\/span>/);
  assert.match(html, /class="j-convo-subject">Re: Renewal terms</);
  assert.match(html, /data-action="close-conversation" aria-label="Close conversation"/);
  // Oldest first, as the daemon sends them.
  assert.ok(html.indexOf('data-message-id="m0"') < html.indexOf('data-message-id="m0b"'));
  assert.ok(html.indexOf('data-message-id="m0b"') < html.indexOf('data-message-id="m1"'));
  // The owner's message is marked and labelled "You"; the trigger is highlighted.
  assert.match(html, /<li class="j-msgc is-me" data-message-id="m0b">\s*<div class="j-msgc-meta"><span class="j-msgc-sender">You<\/span>/);
  assert.match(html, /<li class="j-msgc is-trigger" data-message-id="m1" aria-current="true">[\s\S]*?Replying to this/);
  // Bodies are escaped plain text, never HTML.
  assert.ok(html.includes("Terms: &lt;script&gt;x&lt;/script&gt;<br>price up 5%"));
  assert.ok(!html.includes("<script>x"));
  // Times are in the owner's zone, like the rest of the dashboard.
  assert.match(html, /<time class="j-convo-time" datetime="2030-01-07T14:00:00\.000Z">Mon Jan 7, 9:00 AM EST<\/time>/);
  // No paging, no banner, no link when the daemon sends none.
  assert.ok(!html.includes("Load earlier") && !html.includes("j-convo-banner") && !html.includes("Open in app"));
  // The draft is pinned as Pending reply and posts to the card's resolve route.
  const form = html.slice(html.indexOf('<form class="j-card j-convo-reply"'));
  assert.match(form, /hx-post="\/web\/approvals\/a-old" hx-target="#approvals" hx-swap="outerHTML"/);
  assert.match(form, /Pending reply/);
  assert.ok(form.includes("Hi Riley,<br>Deal &lt;b&gt;if&lt;/b&gt; support stays."));
  for (const verb of ["approve", "skip", "revise", "schedule"]) assert.match(form, new RegExp(`name="verb" value="${verb}"`), verb);
  assert.match(form, /data-action="revise"/);
  assert.match(form, /data-action="schedule"/);
  assert.match(form, /name="when" value="in1h"/);
});

test("the drawer pages earlier messages, flags a partial read, and links out safely", async (t) => {
  let reply = conversation({
    has_more: true, next_before: MON_9AM - 3_600_000, partial: true,
    reason: "Instagram didn't answer; showing what Jarvis has stored", open_link: "https://mail.example.com/t/1",
  });
  const requests = await fakeDaemon(t, () => ({ ok: true, conversation: reply }));
  const call = await startApp(t);
  const html = (await call("GET", "/web/approvals/a-old/conversation")).html;
  const more = html.slice(html.indexOf('class="j-convo-more"'));
  assert.match(more, new RegExp(`hx-get="/web/approvals/a-old/conversation\\?before=${MON_9AM - 3_600_000}" hx-target="closest li" hx-swap="outerHTML"`));
  assert.ok(html.indexOf("j-convo-more") < html.indexOf('data-message-id="m0"'), "Load earlier sits above the oldest message");
  assert.match(html, /class="j-convo-banner" role="status">Instagram didn&#39;t answer; showing what Jarvis has stored</);
  assert.match(html, /<a class="j-btn-text j-convo-open" href="https:\/\/mail\.example\.com\/t\/1" target="_blank" rel="noopener noreferrer">Open in app/);

  // The earlier page renders only its messages, ready to replace the button.
  reply = conversation({
    has_more: false,
    messages: [{ message_id: "m-old", sender: "Riley", body: "First note", timestamp_ms: MON_9AM - 7_200_000, from_me: false, is_trigger: false }],
  });
  const page = await call("GET", `/web/approvals/a-old/conversation?before=${MON_9AM - 3_600_000}&limit=20`);
  assert.equal(page.status, 200);
  assert.match(page.html.trim(), /^<li class="j-msgc" data-message-id="m-old">/);
  assert.ok(!page.html.includes("j-convo-head") && !page.html.includes("<form"), "no drawer chrome in a page");
  assert.deepEqual(requests.at(-1), { v: 1, op: "conversation.read", action_id: "a-old", before: MON_9AM - 3_600_000, limit: 20 });

  reply = conversation({ open_link: "javascript:alert(1)" });
  assert.ok(!(await call("GET", "/web/approvals/a-old/conversation")).html.includes("javascript:"), "unsafe links are dropped");
});

test("a compose draft with no thread says it starts a new conversation", async (t) => {
  await fakeDaemon(t, () => ({ ok: true, conversation: conversation({ compose: true, messages: [], source: "none", platform: "imessage", subject: "Hey, are you around Friday?" }) }));
  const call = await startApp(t);
  const html = (await call("GET", "/web/approvals/a-old/conversation")).html;
  assert.match(html, /class="j-convo-empty">New conversation, no earlier messages</);
  assert.ok(!html.includes("j-convo-msgs"));
  assert.ok(!html.includes("j-convo-subject"), "a compose card's first draft is not shown as its subject");
  assert.match(html, /<span class="j-tag">iMessage<\/span>/);
  assert.match(html, /Pending reply/);
});

test("a resolved action shows the conversation read-only; an unknown one shows Already handled", async (t) => {
  let reply = { ok: true, conversation: conversation({ status: "sent" }) };
  await fakeDaemon(t, () => reply);
  const call = await startApp(t);
  const handled = (await call("GET", "/web/approvals/a-old/conversation")).html;
  assert.match(handled, /data-conversation-state="handled"/);
  assert.match(handled, /Already handled/);
  assert.match(handled, /data-message-id="m1"/);
  assert.ok(!handled.includes("<form") && !handled.includes('name="verb"'), "no action buttons");

  reply = { ok: false, code: "action_not_found", error: "no such action" };
  const gone = await call("GET", "/web/approvals/stale/conversation");
  assert.equal(gone.status, 404);
  assert.equal(gone.headers.get("x-jarvis-error"), "action_not_found");
  assert.equal(gone.headers.get("hx-retarget"), null, "renders in the drawer, not the toast");
  assert.match(gone.html, /data-conversation-state="gone"/);
  assert.match(gone.html, /Already handled/);
  assert.match(gone.html, /data-action="close-conversation"/);

  // Other failures say so in the drawer instead of loading forever.
  reply = { ok: false, code: "internal", error: "boom" };
  const failed = await call("GET", "/web/approvals/a-old/conversation");
  assert.equal(failed.status, 500);
  assert.match(failed.html, /data-conversation-state="error"/);
  assert.match(failed.html, /Something went wrong/);
});

test("a scheduled send's drawer offers the scheduled verbs", async (t) => {
  await fakeDaemon(t, () => ({ ok: true, conversation: conversation({ action_id: "s-soon", status: "scheduled" }) }));
  const call = await startApp(t);
  const form = (await call("GET", "/web/approvals/s-soon/conversation")).html;
  assert.match(form, /Scheduled reply/);
  for (const verb of ["send_now", "back_to_queue", "cancel_schedule"]) assert.match(form, new RegExp(`name="verb" value="${verb}"`), verb);
  assert.ok(!form.includes('value="approve"'));
});

test("the deep link opens the drawer for its action on load, at / and /web", async (t) => {
  const call = await startApp(t);
  for (const base of ["/", "/web"]) {
    const html = (await call("GET", `${base}?pane=approvals&action=a-old&view=conversation`)).html;
    assert.match(html, /<body [^>]*data-pane="approvals"[^>]*data-conversation="a-old"/, base);
    assert.match(html, /<dialog id="conversation-drawer" class="j-dialog j-convo-drawer" aria-labelledby="conversation-title">/);
  }
  const quoted = (await call("GET", `/web?action=${encodeURIComponent('x"><b>')}&view=conversation`)).html;
  assert.match(quoted, /data-conversation="x&#34;&gt;&lt;b&gt;"/, "the id is escaped");
  const plain = (await call("GET", "/web?pane=approvals&action=a-old")).html;
  assert.match(plain, /data-conversation=""/, "no view=conversation, no drawer");
});
