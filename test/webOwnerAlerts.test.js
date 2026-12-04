// #3233 — open owner alerts show in the app's approvals rail with Mark as
// seen, Snooze 10 min and Mark done, which run the Discord buttons' store
// transitions through the daemon's alert.control op.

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
const { alertHeading } = require("../dist/web/alerts.logic");

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "oa-"));
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

const NOW = Date.now();
const ALERTS_DDL = `
  CREATE TABLE owner_alerts (
    id TEXT PRIMARY KEY, source_url TEXT NOT NULL, sender TEXT NOT NULL,
    action TEXT NOT NULL, reason TEXT NOT NULL, urgency TEXT NOT NULL,
    due_at_ms INTEGER, timezone TEXT NOT NULL, meeting_id TEXT,
    expires_at_ms INTEGER NOT NULL, text_after_ms INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'open', created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL, snoozed_until_ms INTEGER);`;

function fixture(name, withAlerts = true) {
  const dbPath = path.join(dir, `${name}.db`);
  initDb(dbPath);
  if (!withAlerts) return dbPath;
  const w = new Database(dbPath);
  w.exec(ALERTS_DDL);
  const ins = w.prepare(`INSERT INTO owner_alerts (id, source_url, sender, action, reason, urgency, due_at_ms,
    timezone, expires_at_ms, text_after_ms, state, created_at_ms, updated_at_ms, snoozed_until_ms)
    VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)`);
  const day = 86_400_000;
  ins.run("lease", "https://mail.example/lease", "Landlord", "Sign the lease renewal", "Due Friday", "high",
    NOW + day, "America/New_York", NOW + 2 * day, NOW + 3600_000, "open", NOW, NOW, null);
  ins.run("tax", "javascript:alert(1)", "Accountant <script>", "File the extension", "IRS deadline", "critical",
    null, "Not/AZone", NOW + day, NOW, "acknowledged", NOW - 10, NOW, null);
  ins.run("done", "https://mail.example/done", "Bank", "Already handled", "x", "high",
    null, "UTC", NOW + day, NOW, "resolved", NOW - 20, NOW, null);
  ins.run("stale", "https://mail.example/stale", "Old", "Expired alert", "x", "high",
    null, "UTC", NOW - 1, NOW, "open", NOW - 30, NOW, null);
  w.close();
  return dbPath;
}

async function fakeDaemon(t, reply) {
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "oad-"));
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

function card(html, id) {
  const start = html.indexOf(`data-alert-id="${id}"`);
  assert.ok(start >= 0, `card for ${id}`);
  return html.slice(start, html.indexOf("</form>", start));
}

test("the heading matches the Discord card's", () => {
  const a = { state: "open", urgency: "high", snoozed_until_ms: null };
  assert.equal(alertHeading(a, NOW), "⚠️ Action required");
  assert.equal(alertHeading({ ...a, urgency: "critical" }, NOW), "🚨 CRITICAL — action required");
  assert.equal(alertHeading({ ...a, state: "acknowledged" }, NOW), "👀 Seen — still open; preparation reminders remain");
  assert.match(alertHeading({ ...a, snoozed_until_ms: NOW + 600_000 }, NOW), /^💤 Snoozed until .+ — still open$/);
  assert.equal(alertHeading({ ...a, snoozed_until_ms: NOW - 1 }, NOW), "⚠️ Action required", "an elapsed snooze no longer shows");
});

test("open alerts render in the rail with their three controls; resolved and expired ones do not", async (t) => {
  const call = await startApp(t, fixture("render"));
  for (const url of ["/", "/web/alerts"]) {
    const { status, html } = await call("GET", url);
    assert.equal(status, 200);
    const lease = card(html, "lease");
    assert.match(lease, /Sign the lease renewal/);
    assert.match(lease, /Landlord/);
    assert.match(lease, /Due Friday/);
    assert.match(lease, /href="https:\/\/mail.example\/lease"/);
    assert.match(lease, /value="ack"/);
    assert.match(lease, /value="snooze"/);
    assert.match(lease, /value="resolve"/);
    assert.match(lease, /⚠️ Action required/);
    assert.ok(!html.includes('data-alert-id="done"'), "resolved alerts are gone");
    assert.ok(!html.includes('data-alert-id="stale"'), "expired alerts are gone");
  }
  const { html } = await call("GET", "/web/alerts");
  const tax = card(html, "tax");
  assert.ok(html.indexOf('data-alert-id="tax"') < html.indexOf('data-alert-id="lease"'), "critical first");
  assert.match(tax, /value="ack"[^>]*disabled/, "Mark as seen is disabled once seen");
  assert.ok(!tax.includes("javascript:"), "a non-http source link is not rendered");
  assert.ok(!tax.includes("<script>"), "text is escaped");
  assert.match(tax, /<dd>Unknown — confirm the deadline<\/dd>/);
});

test("a database before the daemon migrated renders no alerts and no error", async (t) => {
  const call = await startApp(t, fixture("bare", false));
  const { status, html } = await call("GET", "/web/alerts");
  assert.equal(status, 200);
  assert.match(html, /^<div id="alerts"/);
  assert.ok(!html.includes("data-alert-id"));
});

test("each control calls alert.control and re-renders the alerts with its message", async (t) => {
  const requests = await fakeDaemon(t, (req) => ({ ok: true, alert_id: req.alert_id, state: "open", message: "Snoozed for 10 minutes. This does not mark the task complete." }));
  const call = await startApp(t, fixture("control"));
  const res = await call("POST", "/web/alerts/lease", { verb: "snooze" });
  assert.equal(res.status, 200);
  assert.match(res.html, /^<div id="alerts"/);
  assert.match(res.html, /Snoozed for 10 minutes/);
  assert.deepEqual(requests[0], { v: 1, op: "alert.control", alert_id: "lease", verb: "snooze" });
  await call("POST", "/web/alerts/lease", { verb: "ack" });
  await call("POST", "/web/alerts/lease", { verb: "resolve" });
  assert.deepEqual(requests.map((r) => r.verb), ["snooze", "ack", "resolve"]);

  const bad = await call("POST", "/web/alerts/lease", { verb: "delete" });
  assert.equal(bad.status, 400);
  assert.equal(bad.headers.get("x-jarvis-error"), "bad_request");
  assert.equal(requests.length, 3, "a bad verb never reaches the daemon");
});

test("an alert the daemon no longer has reports so", async (t) => {
  await fakeDaemon(t, () => ({ ok: false, code: "alert_not_found", error: "no such alert" }));
  const call = await startApp(t, fixture("missing"));
  const res = await call("POST", "/web/alerts/gone", { verb: "ack" });
  assert.equal(res.status, 404);
  assert.match(res.html, /That alert no longer exists/);
});
