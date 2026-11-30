// #2806 — in Access mode the owner's browser holds an Access JWT, not the
// Admin API key. requireApiKey routes (/api/repos*) must admit that owner,
// GET /api/auth/mode tells the admin pages the key is not needed, and the
// /repos key field hides itself. Unauthenticated and tunnel-shaped requests
// without a valid JWT must still be rejected. No network: JWKS is stubbed.

const test = require("node:test");
const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");

const TEAM = "test.cloudflareaccess.com";
const AUD = "test-aud";
const OWNER = "owner@example.com";
const API_KEY = "synthetic-dashboard-key";

process.env.MODE = "local";
process.env.AUGMENTAGENT_API_KEY = API_KEY;
process.env.GITHUB_WEBHOOK_SECRET = "ghsek";
process.env.LINEAR_WEBHOOK_SECRET = "linsek";
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "aa-accessadmin-"));
process.env.AUGMENTAGENT_DB = path.join(tmpDir, "data.db");

const security = require("../dist/security");
const { requireApiKey } = require("../dist/apiV1");
const db = require("../dist/db");
db.initDb(process.env.AUGMENTAGENT_DB);

const { privateKey, publicKey } = crypto.generateKeyPairSync("rsa", { modulusLength: 2048 });
const JWK = { ...publicKey.export({ format: "jwk" }), kid: "kid-1", alg: "RS256", use: "sig" };
const b64u = (v) => Buffer.from(JSON.stringify(v)).toString("base64url");
function sign(claims = {}) {
  const nowS = Math.floor(Date.now() / 1000);
  const h = b64u({ alg: "RS256", kid: "kid-1", typ: "JWT" });
  const p = b64u({ aud: [AUD], iss: `https://${TEAM}`, email: OWNER, iat: nowS, nbf: nowS, exp: nowS + 600, ...claims });
  const sig = crypto.sign("RSA-SHA256", Buffer.from(`${h}.${p}`), privateKey).toString("base64url");
  return `${h}.${p}.${sig}`;
}

const realFetch = globalThis.fetch;
function accessOn() {
  process.env.AUGMENTAGENT_CF_ACCESS_AUD = AUD;
  process.env.AUGMENTAGENT_CF_ACCESS_TEAM_DOMAIN = TEAM;
  process.env.AUGMENTAGENT_CF_ACCESS_EMAILS = OWNER;
  // Only the JWKS fetch is stubbed; the test's own HTTP calls use realFetch.
  globalThis.fetch = async () => ({ ok: true, status: 200, json: async () => ({ keys: [JWK] }) });
  security.resetAccessJwksCache();
}
function accessOff() {
  delete process.env.AUGMENTAGENT_CF_ACCESS_AUD;
  delete process.env.AUGMENTAGENT_CF_ACCESS_TEAM_DOMAIN;
  delete process.env.AUGMENTAGENT_CF_ACCESS_EMAILS;
  globalThis.fetch = realFetch;
}
test.afterEach(accessOff);

let server;
let base;
test.before(async () => {
  const express = require("express");
  const app = express();
  app.use(express.json());
  app.use(require("../dist/dashboard").default);
  server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  base = `http://127.0.0.1:${server.address().port}`;
});
test.after(async () => {
  await new Promise((r) => server.close(r));
  fs.rmSync(tmpDir, { recursive: true, force: true });
});

// Tunnel-shaped: cloudflared reaches us over loopback but adds XFF and a
// public Host, so the loopback admit must not apply.
const TUNNEL = { host: "dash.example.com", "x-forwarded-for": "198.51.100.7", accept: "application/json" };
const get = (p, headers = {}) => realFetch(`${base}${p}`, { headers: { ...TUNNEL, ...headers }, redirect: "manual" });

test("requireApiKey is the shared auth middleware", () => {
  assert.equal(requireApiKey, security.requireAuth);
});

test("Access mode: a JWT owner reaches the requireApiKey routes without the key", async () => {
  accessOn();
  const jwt = { "cf-access-jwt-assertion": sign() };
  const repos = await get("/api/repos", jwt);
  assert.equal(repos.status, 200);
  assert.ok(Array.isArray(await repos.json()));
  assert.equal((await get("/api/repos/runs", jwt)).status, 200);
});

test("Access mode: unauthenticated and bad-JWT tunnel requests are still rejected", async () => {
  accessOn();
  assert.equal((await get("/api/repos")).status, 401, "no JWT");
  assert.equal((await get("/api/repos", { "cf-access-jwt-assertion": "garbage" })).status, 401, "garbage JWT");
  assert.equal((await get("/api/repos", { "cf-access-jwt-assertion": sign({ email: "intruder@example.com" }) })).status, 401, "wrong email");
  assert.equal((await get("/api/repos", { "cf-access-jwt-assertion": sign({ aud: ["other"] }) })).status, 401, "wrong aud");
  assert.equal((await get("/api/repos", { authorization: "Bearer wrong" })).status, 401, "wrong key");
  assert.equal((await get("/api/auth/mode")).status, 401, "mode endpoint is gated");
});

test("Access mode: machine clients still use the key", async () => {
  accessOn();
  assert.equal((await get("/api/repos", { authorization: `Bearer ${API_KEY}` })).status, 200);
  assert.equal((await get("/api/repos", { "x-api-key": API_KEY })).status, 200);
});

test("GET /api/auth/mode: keyRequired is false only in Access mode", async () => {
  accessOn();
  const on = await get("/api/auth/mode", { "cf-access-jwt-assertion": sign() });
  assert.equal(on.status, 200);
  assert.deepEqual(await on.json(), { access: true, keyRequired: false });

  accessOff();
  const off = await get("/api/auth/mode", { authorization: `Bearer ${API_KEY}` });
  assert.equal(off.status, 200);
  assert.deepEqual(await off.json(), { access: false, keyRequired: true });
});

test("outside Access mode nothing changes: a JWT does not replace the key", async () => {
  accessOff();
  assert.equal((await get("/api/repos", { "cf-access-jwt-assertion": sign() })).status, 401);
  assert.equal((await get("/api/repos", { authorization: `Bearer ${API_KEY}` })).status, 200);
});

// --- client: public/js/admin-auth.js ----------------------------------------

const CLIENT_PATH = path.join(__dirname, "..", "public", "js", "admin-auth.js");

// Minimal DOM: #key-gate holding the Unlock button, and #admin-body which the
// page's unlock handler reveals on a successful load.
function classList(initial) {
  const set = new Set(initial);
  return { add: (c) => set.add(c), remove: (c) => set.delete(c), contains: (c) => set.has(c) };
}

async function runClient(modeResponse, { unlockLoads = true, readyState = "complete", beforeReady } = {}) {
  const calls = [];
  const observers = [];
  let clicks = 0;
  const body = { classList: classList(["hidden"]) };
  const unlock = {
    click() {
      clicks++;
      if (!unlockLoads) return; // e.g. the handler is blocked or the load 401s
      body.classList.remove("hidden");
      for (const o of observers) if (o.target === body && !o.done) o.cb([]);
    },
  };
  const gate = { classList: classList([]), querySelector: (sel) => (sel === "button" ? unlock : null) };
  const listeners = [];
  const on = (type, fn) => listeners.push({ type, fn });
  const document = {
    readyState,
    getElementById: (id) => ({ "key-gate": gate, "admin-body": body })[id] || null,
    addEventListener: on,
  };
  class MutationObserver {
    constructor(cb) { this.cb = cb; this.done = false; observers.push(this); }
    observe(target) { this.target = target; }
    disconnect() { this.done = true; }
  }
  const fetch = async (url, init) => {
    calls.push({ url, init });
    if (modeResponse instanceof Error) throw modeResponse;
    return { ok: modeResponse.status === 200, status: modeResponse.status, json: async () => modeResponse.body };
  };
  vm.runInNewContext(fs.readFileSync(CLIENT_PATH, "utf8"), { document, window: { addEventListener: on }, fetch, MutationObserver, console, Promise });
  await new Promise((r) => setImmediate(r));
  await new Promise((r) => setImmediate(r));
  if (beforeReady) {
    beforeReady({ clicks });
    for (const l of listeners) if (l.type === "DOMContentLoaded") l.fn();
    await new Promise((r) => setImmediate(r));
  }
  return { calls, clicks, hidden: gate.classList.contains("hidden") };
}

test("admin-auth.js hides the key field and unlocks when keyRequired is false", async () => {
  const out = await runClient({ status: 200, body: { access: true, keyRequired: false } });
  assert.equal(out.calls[0].url, "/api/auth/mode");
  assert.equal(out.clicks, 1, "page loads without a key");
  assert.equal(out.hidden, true, "key field hidden in Access mode");
});

test("admin-auth.js waits for DOMContentLoaded so later deferred scripts can wire Unlock", async () => {
  let clicksBeforeReady;
  const out = await runClient(
    { status: 200, body: { access: true, keyRequired: false } },
    { readyState: "interactive", beforeReady: (s) => { clicksBeforeReady = s.clicks; } },
  );
  assert.equal(clicksBeforeReady, 0, "no click while deferred scripts may still be pending");
  assert.equal(out.clicks, 1, "clicked after DOMContentLoaded");
  assert.equal(out.hidden, true);
});

test("admin-auth.js keeps the key field when the keyless unlock does not load", async () => {
  const out = await runClient({ status: 200, body: { access: true, keyRequired: false } }, { unlockLoads: false });
  assert.equal(out.clicks, 1);
  assert.equal(out.hidden, false, "no blank page: the field and its error stay");
});

test("admin-auth.js leaves the key field alone when the key is required or the check fails", async () => {
  for (const resp of [
    { status: 200, body: { access: false, keyRequired: true } },
    { status: 401, body: { error: "authentication required" } },
    new Error("offline"),
  ]) {
    const out = await runClient(resp);
    assert.equal(out.hidden, false);
    assert.equal(out.clicks, 0);
  }
});

test("repos.ejs loads admin-auth.js", () => {
  const view = fs.readFileSync(path.join(__dirname, "..", "views", "repos.ejs"), "utf8");
  assert.match(view, /<script src="\/js\/admin-auth\.js" defer><\/script>/);
  assert.match(view, /id="key-gate"/);
});
