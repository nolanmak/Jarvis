// #3232 — notices mirrored into the app's Inbox thread also arrive as web push
// notifications, so the owner never has to watch Discord for them.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const push = require("../dist/web/inboxPush");

const sub = (n) => ({ endpoint: `https://push.example/${n}`, keys: { p256dh: "p", auth: "a" } });

test("the Inbox thread id matches the daemon's INBOX_THREAD_ID", () => {
  const rust = fs.readFileSync(
    path.join(__dirname, "..", "crates", "augmentagent-store", "src", "web_chat.rs"), "utf8");
  const m = rust.match(/pub const INBOX_THREAD_ID: &str = "([^"]+)";/);
  assert.ok(m, "INBOX_THREAD_ID in web_chat.rs");
  assert.equal(push.INBOX_THREAD_ID, m[1]);
});

test("a notice becomes a short plain-text notification that opens the Inbox", () => {
  const p = push.inboxPayload("🚩 **Important**: from `Dana <dana@example.com>`\n**Lease renewal**\n*Reason: sign by Friday*");
  assert.equal(p.title, "Jarvis");
  assert.equal(p.body, "🚩 Important: from Dana <dana@example.com> · Lease renewal · Reason: sign by Friday");
  assert.equal(p.url, `/?thread=${push.INBOX_THREAD_ID}`);
  assert.ok(push.inboxPayload("x".repeat(500)).body.length <= 180);
});

test("pushToAll reaches every device and drops subscriptions the push service says are gone", async () => {
  const removed = [];
  const sent = [];
  const deps = {
    subscriptions: () => [sub(1), sub(2), sub(3), sub(4)],
    remove: (endpoint) => removed.push(endpoint),
    send: async (s, payload) => {
      sent.push([s.endpoint, JSON.parse(payload).body]);
      if (s.endpoint.endsWith("/2")) throw Object.assign(new Error("gone"), { statusCode: 410 });
      if (s.endpoint.endsWith("/3")) throw Object.assign(new Error("missing"), { statusCode: 404 });
      if (s.endpoint.endsWith("/4")) throw Object.assign(new Error("busy"), { statusCode: 503 });
    },
  };
  const r = await push.pushToAll(deps, push.inboxPayload("hello"));
  assert.deepEqual(sent.map((s) => s[1]), ["hello", "hello", "hello", "hello"]);
  assert.deepEqual(removed, ["https://push.example/2", "https://push.example/3"]);
  assert.deepEqual(r, { sent: 1, removed: 2, failed: 1 });
});

test("the poller pushes each new Inbox notice once, never the backlog from before it started", async () => {
  let rows = [{ seq: 1, text: "old one" }, { seq: 2, text: "old two" }];
  const pushed = [];
  const poller = push.createInboxPoller({
    maxSeq: () => Math.max(0, ...rows.map((r) => r.seq)),
    after: (seq) => rows.filter((r) => r.seq > seq),
    notify: async (payload) => { pushed.push(payload.body); },
  });
  await poller.tick();
  assert.deepEqual(pushed, [], "nothing from before start");
  rows = rows.concat([{ seq: 3, text: "new A" }, { seq: 4, text: "new B" }]);
  await poller.tick();
  await poller.tick();
  assert.deepEqual(pushed, ["new A", "new B"]);
  rows.push({ seq: 5, text: "new C" });
  await poller.tick();
  assert.deepEqual(pushed, ["new A", "new B", "new C"]);
});

test("push stays off without VAPID keys", () => {
  assert.equal(push.vapidFromEnv({}), null);
  assert.deepEqual(push.vapidFromEnv({ VAPID_PUBLIC_KEY: "pub", VAPID_PRIVATE_KEY: "priv" }),
    { publicKey: "pub", privateKey: "priv", subject: "https://jarvis.local" });
  assert.equal(push.vapidFromEnv({ VAPID_PUBLIC_KEY: "pub", VAPID_PRIVATE_KEY: "priv", VAPID_SUBJECT: "https://x.example" }).subject,
    "https://x.example");
});

test("ReadDb reads only Jarvis notices in the Inbox thread, after a cursor", () => {
  const os = require("node:os");
  const Database = require("better-sqlite3");
  const { ReadDb } = require("../dist/web/readDb");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "inbox-push-"));
  try {
    const dbPath = path.join(dir, "data.db");
    const w = new Database(dbPath);
    const empty = new ReadDb(dbPath);
    assert.equal(empty.inboxMaxSeq(), 0, "no table yet means an empty Inbox");
    assert.deepEqual(empty.inboxNoticesAfter(0), []);
    empty.close();
    w.exec(`CREATE TABLE web_chat_messages(seq INTEGER PRIMARY KEY AUTOINCREMENT,
      thread_id TEXT NOT NULL, turn_id TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
      created_at INTEGER NOT NULL, UNIQUE(turn_id, role));`);
    const ins = w.prepare("INSERT INTO web_chat_messages(thread_id,turn_id,role,text,created_at) VALUES (?,?,?,?,0)");
    ins.run(push.INBOX_THREAD_ID, "a", "jarvis", "first notice");
    ins.run("other-thread", "b", "jarvis", "an ordinary answer");
    ins.run(push.INBOX_THREAD_ID, "c", "owner", "owner typed in the Inbox");
    ins.run(push.INBOX_THREAD_ID, "d", "jarvis", "second notice");
    w.close();
    const r = new ReadDb(dbPath);
    assert.equal(r.inboxMaxSeq(), 4);
    assert.deepEqual(r.inboxNoticesAfter(0), [{ seq: 1, text: "first notice" }, { seq: 4, text: "second notice" }]);
    assert.deepEqual(r.inboxNoticesAfter(1), [{ seq: 4, text: "second notice" }]);
    r.close();
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("startInboxPush stays off without keys and otherwise sends each new notice to every device", async () => {
  const fake = () => {
    const calls = { vapid: null, sent: [] };
    return {
      calls,
      webpush: {
        setVapidDetails: (...a) => { calls.vapid = a; },
        sendNotification: async (s, body) => { calls.sent.push([s.endpoint, JSON.parse(body).body]); },
      },
    };
  };
  const off = fake();
  assert.equal(push.startInboxPush({ env: {}, webpush: off.webpush }), null);
  assert.equal(off.calls.vapid, null);

  const on = fake();
  let rows = [{ seq: 1, text: "before start" }];
  const handle = push.startInboxPush({
    env: { VAPID_PUBLIC_KEY: "pub", VAPID_PRIVATE_KEY: "priv" },
    webpush: on.webpush,
    readDb: {
      inboxMaxSeq: () => Math.max(0, ...rows.map((r) => r.seq)),
      inboxNoticesAfter: (seq) => rows.filter((r) => r.seq > seq),
    },
    subscriptions: () => [{ endpoint: "https://push.example/phone", keys: { p256dh: "p", auth: "a" } }],
    remove: () => {},
    intervalMs: 0,
  });
  assert.deepEqual(on.calls.vapid, ["https://jarvis.local", "pub", "priv"]);
  await handle.tick();
  rows.push({ seq: 2, text: "🚩 **New flag**" });
  await handle.tick();
  handle.stop();
  assert.deepEqual(on.calls.sent, [["https://push.example/phone", "🚩 New flag"]]);
});

function serviceWorker({ windows = [] } = {}) {
  const vm = require("node:vm");
  const listeners = {};
  const shown = [];
  const opened = [];
  const focused = [];
  const self = {
    addEventListener: (type, fn) => (listeners[type] = fn),
    registration: { showNotification: async (title, opts) => shown.push({ title, ...opts }) },
    clients: {
      claim: async () => {},
      matchAll: async () => windows.map((url) => ({ url, focus: async () => focused.push(url), navigate: async (u) => opened.push(["navigate", url, u]) })),
      openWindow: async (u) => opened.push(["open", u]),
    },
  };
  const src = fs.readFileSync(path.join(__dirname, "..", "public", "sw.js"), "utf8");
  vm.runInNewContext(src, { self, caches: {}, fetch: async () => ({}), URL, Promise, console });
  const fire = async (type, event) => {
    let wait;
    listeners[type]({ ...event, waitUntil: (p) => (wait = p) });
    await wait;
  };
  return { shown, opened, focused, fire };
}

test("an Inbox push shows its text and a tap opens the Inbox thread", async () => {
  const p = push.inboxPayload("🚩 **New flag**", "inbox-7");
  const sw = serviceWorker();
  await sw.fire("push", { data: { json: () => p } });
  assert.equal(sw.shown.length, 1);
  assert.equal(sw.shown[0].title, "Jarvis");
  assert.equal(sw.shown[0].body, "🚩 New flag");
  assert.equal(sw.shown[0].tag, "inbox-7");
  let closed = false;
  await sw.fire("notificationclick", { notification: { data: sw.shown[0].data, close: () => { closed = true; } } });
  assert.ok(closed);
  assert.deepEqual(sw.opened, [["open", `/?thread=${push.INBOX_THREAD_ID}`]]);
});

test("a tap reuses an open app window instead of opening another", async () => {
  const p = push.inboxPayload("hello");
  const sw = serviceWorker({ windows: ["https://jarvis.example/?thread=abc"] });
  await sw.fire("push", { data: { json: () => p } });
  await sw.fire("notificationclick", { notification: { data: sw.shown[0].data, close: () => {} } });
  assert.deepEqual(sw.focused, ["https://jarvis.example/?thread=abc"]);
  assert.deepEqual(sw.opened, [["navigate", "https://jarvis.example/?thread=abc", `/?thread=${push.INBOX_THREAD_ID}`]]);
});

test("approval pushes still open the queue entry", async () => {
  const sw = serviceWorker();
  await sw.fire("push", { data: { json: () => ({ actionId: "a1", title: "Approval pending", body: "Draft" }) } });
  await sw.fire("notificationclick", { notification: { data: sw.shown[0].data, close: () => {} } });
  assert.deepEqual(sw.opened, [["open", "/queue?action=a1"]]);
});
