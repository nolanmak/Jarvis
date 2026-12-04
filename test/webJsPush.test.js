// #3232: "Turn on notifications" in the app subscribes this device to web push,
// so Inbox notices reach the phone without Discord.
const test = require("node:test");
const assert = require("node:assert/strict");
const { loadWebJs } = require("./helpers/webDom");

const settle = async () => { for (let i = 0; i < 20; i++) await new Promise((r) => setImmediate(r)); };

function page({ permission = "granted", vapidKey = "AQID-_8", existing = null, supported = true, subscribeStatus = 201 } = {}) {
  const calls = { registered: [], subscribed: [], posted: [], asked: 0 };
  const reg = {
    pushManager: {
      getSubscription: async () => existing,
      subscribe: async (opts) => {
        calls.subscribed.push(opts);
        return { toJSON: () => ({ endpoint: "https://push.example/new", keys: { p256dh: "p", auth: "a" } }) };
      },
    },
  };
  const navigator = supported
    ? { serviceWorker: { register: async (url) => { calls.registered.push(url); return reg; }, ready: Promise.resolve(reg) } }
    : {};
  const window = supported
    ? { atob: (s) => Buffer.from(s, "base64").toString("binary"), PushManager: function () {}, Notification: { permission: "default", requestPermission: async () => { calls.asked++; return permission; } } }
    : {};
  const fetch = async (url, init = {}) => {
    if (url === "/api/push/vapid") return { ok: true, json: async () => ({ publicKey: vapidKey }) };
    if (url === "/api/push/subscribe") {
      calls.posted.push(JSON.parse(init.body));
      return { ok: subscribeStatus < 300, status: subscribeStatus, json: async () => ({}) };
    }
    throw new Error("unexpected fetch " + url);
  };
  const p = loadWebJs({ navigator, window, fetch });
  const button = p.makeElement("", { tagName: "BUTTON" });
  button.dataset.action = "enable-push";
  button.closest = () => button;
  const click = async () => {
    p.docFire("click", { target: button });
    await settle();
  };
  const toast = () => p.byId["j-toast"].querySelector("span")?.textContent || p.byId["j-toast"].innerHTML;
  return { p, calls, click, toast };
}

function withSpan(p) {
  // The fake element's innerHTML does not build children; give the toast a span.
  const span = p.makeElement("", { tagName: "SPAN" });
  p.byId["j-toast"].query = { span };
  return span;
}

test("turning notifications on asks permission, subscribes with the server key and saves the subscription", async () => {
  const t = page();
  const span = withSpan(t.p);
  await t.click();
  assert.equal(t.calls.asked, 1);
  assert.deepEqual(t.calls.registered, ["/sw.js"]);
  assert.equal(t.calls.subscribed.length, 1);
  assert.equal(t.calls.subscribed[0].userVisibleOnly, true);
  // base64url "AQID-_8" decodes to bytes 1,2,3,251,255.
  assert.deepEqual([...t.calls.subscribed[0].applicationServerKey], [1, 2, 3, 251, 255]);
  assert.deepEqual(t.calls.posted, [{ endpoint: "https://push.example/new", keys: { p256dh: "p", auth: "a" } }]);
  assert.match(span.textContent, /Notifications are on/);
});

test("an existing subscription is re-saved instead of creating another", async () => {
  const existing = { toJSON: () => ({ endpoint: "https://push.example/old", keys: { p256dh: "p", auth: "a" } }) };
  const t = page({ existing });
  withSpan(t.p);
  await t.click();
  assert.equal(t.calls.subscribed.length, 0);
  assert.deepEqual(t.calls.posted.map((s) => s.endpoint), ["https://push.example/old"]);
});

test("a denied permission subscribes nothing and says how to fix it", async () => {
  const t = page({ permission: "denied" });
  const span = withSpan(t.p);
  await t.click();
  assert.equal(t.calls.subscribed.length, 0);
  assert.deepEqual(t.calls.posted, []);
  assert.match(span.textContent, /blocked/i);
});

test("a browser without push (iPhone Safari outside the Home Screen app) explains the fix", async () => {
  const t = page({ supported: false });
  const span = withSpan(t.p);
  await t.click();
  assert.match(span.textContent, /Home Screen/);
});

test("a server without VAPID keys says notifications are not set up", async () => {
  const t = page({ vapidKey: "" });
  const span = withSpan(t.p);
  await t.click();
  assert.equal(t.calls.subscribed.length, 0);
  assert.match(span.textContent, /not set up/i);
});

test("a failed save is reported, not shown as success", async () => {
  const t = page({ subscribeStatus: 500 });
  const span = withSpan(t.p);
  await t.click();
  assert.doesNotMatch(span.textContent, /are on/);
  assert.match(span.textContent, /couldn.t/i);
});
