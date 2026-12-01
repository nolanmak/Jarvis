// #3091 — the dashboard page a Discord live status links to: a Discord
// message turn's browser (run `discord:<message_id>`), live while it runs and
// then its TabAgent replay. Stub bridge and stub `tabagent`; no real TabAgent.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const express = require("express");

process.env.MODE = "local";
process.env.AUGMENTAGENT_API_KEY = "synthetic-dashboard-pass";
const { requireAuth } = require("../dist/security");
const { createLiveRoutes } = require("../dist/web/live");
const { createReplayRoutes, resetReplayCaches } = require("../dist/web/replay");
const logic = require("../dist/web/replay.logic");
const { loadWebJs } = require("./helpers/webDom");

const root = path.join(__dirname, "..");
const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const MSG = "1234567890123456789";
const RUN = `discord:${MSG}`;
const REC = "r-3f9c2a1b7d4e6f80";
const TOKEN = ["bridge", "token", "for", "tests"].join("-");
const AUTH = { Authorization: "Bearer synthetic-dashboard-pass" };
const JPEG = Buffer.from([0xff, 0xd8, 0xff, 0xe0, 1, 2, 3, 0xff, 0xd9]);

function setEnv(t, vars) {
  const saved = {};
  for (const [k, v] of Object.entries(vars)) {
    saved[k] = process.env[k];
    if (v === undefined) delete process.env[k];
    else process.env[k] = v;
  }
  t.after(() => {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
  });
}

/** Stub bridge, token file, stub `tabagent` listing one local recording, and the app. */
async function setup(t, { ended = true } = {}) {
  resetReplayCaches();
  const dir = fs.mkdtempSync(path.join(tmpRoot, "wd-"));
  t.after(() => { fs.rmSync(dir, { recursive: true, force: true }); resetReplayCaches(); });

  const requests = [];
  const bridge = http.createServer((req, res) => {
    requests.push({ url: req.url, auth: req.headers.authorization });
    res.writeHead(200, { "content-type": "text/event-stream" });
    res.write(`event: step\ndata: ${JSON.stringify({ seq: 1, ts: 1, tool: "nav.goto", outcome: "ok" })}\n\n`);
    res.end(`event: end\ndata: ${JSON.stringify({ seq: 2, reason: "session-ended" })}\n\n`);
  });
  await new Promise((r) => bridge.listen(0, "127.0.0.1", r));
  t.after(() => { bridge.closeAllConnections(); bridge.close(); });

  const tokenFile = path.join(dir, "tabagent.token");
  fs.writeFileSync(tokenFile, TOKEN);
  fs.chmodSync(tokenFile, 0o600);

  const home = path.join(dir, "home");
  const recDir = path.join(home, "recordings", "mcp_jarvis_42", REC);
  fs.mkdirSync(path.join(recDir, "frames"), { recursive: true });
  fs.writeFileSync(path.join(recDir, "manifest.json"), JSON.stringify({ formatVersion: 1, recordingId: REC, runId: RUN, startedAt: "2026-12-01T18:00:00.000Z" }));
  fs.writeFileSync(path.join(recDir, "steps.jsonl"), JSON.stringify({ seq: 1, ts: 1764612000000, tabId: 7, url: "https://example.com/", tool: "nav.goto", outcome: "ok", ms: 900, frame: "frames/000001.jpg" }) + "\n");
  fs.writeFileSync(path.join(recDir, "frames", "000001.jpg"), JPEG);
  const list = [{ id: REC, runId: RUN, sessionId: "mcp:jarvis:42", startedAt: "2026-12-01T18:00:00.000Z", ...(ended ? { endedAt: "2026-12-01T18:01:00.000Z" } : {}),
    steps: 1, frames: 1, maskFailed: false, dir: recDir, upload: null, formatVersion: 1 }];
  const listFile = path.join(dir, "list.json");
  fs.writeFileSync(listFile, JSON.stringify(list));
  const bin = path.join(dir, "tabagent");
  fs.writeFileSync(bin, `#!/bin/sh\necho "$*" >> "${dir}/calls.log"\ncat "${listFile}"\n`);
  fs.chmodSync(bin, 0o755);

  setEnv(t, {
    AUGMENTAGENT_TABAGENT_URL: `http://127.0.0.1:${bridge.address().port}`,
    AUGMENTAGENT_TABAGENT_TOKEN_FILE: tokenFile,
    TABAGENT_BIN: bin,
    TABAGENT_HOME: home,
  });

  const app = express();
  app.set("view engine", "ejs");
  app.set("views", path.join(root, "views"));
  app.use(requireAuth);
  app.use(createReplayRoutes());
  app.use(createLiveRoutes({ readDb: () => ({ getTurn: () => null }) }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => { server.closeAllConnections(); server.close(); });
  const calls = () => (fs.existsSync(path.join(dir, "calls.log")) ? fs.readFileSync(path.join(dir, "calls.log"), "utf8") : "");
  return { base: `http://127.0.0.1:${server.address().port}`, requests, bridgePort: bridge.address().port, calls };
}

test("a Discord message id maps to its run id, nothing else does", () => {
  assert.equal(logic.runIdForDiscord(MSG), RUN);
  for (const bad of ["", "12a", "1".repeat(21), "../1", "web:1"]) assert.equal(logic.runIdForDiscord(bad), null, bad);
});

test("the live link shows the stream panel while the turn's recording runs", async (t) => {
  const { base, bridgePort } = await setup(t, { ended: false });
  const res = await fetch(`${base}/web/discord-turns/${MSG}?live=1`, { headers: AUTH });
  assert.equal(res.status, 200);
  const html = await res.text();
  assert.match(html, new RegExp(`data-live-stream="/web/discord-turns/${MSG}/live" data-replay="/web/discord-turns/${MSG}/replay"`));
  assert.match(html, /<script src="\/web-live\.js" defer><\/script>/);
  assert.ok(!html.includes(TOKEN) && !html.includes(String(bridgePort)));
});

test("once the recording ended, or without ?live=1, the page is the replay", async (t) => {
  const { base } = await setup(t, { ended: true });
  for (const q of ["?live=1", ""]) {
    const html = await (await fetch(`${base}/web/discord-turns/${MSG}${q}`, { headers: AUTH })).text();
    assert.ok(!html.includes("data-live-stream"), q);
    assert.match(html, new RegExp(`<div id="replay-discord-${MSG}" class="j-replay-slot" hx-get="/web/discord-turns/${MSG}/replay\\?settled=1" hx-trigger="load"`));
  }
});

test("the replay fragment and frames are served for the Discord run", async (t) => {
  const { base, calls } = await setup(t);
  const frag = await (await fetch(`${base}/web/discord-turns/${MSG}/replay`, { headers: AUTH })).text();
  assert.match(frag, new RegExp(`id="replay-discord-${MSG}"`));
  assert.match(frag, new RegExp(`data-replay-base="/web/discord-turns/${MSG}/replay/${REC}/frames/"`));
  assert.match(calls(), new RegExp(`recordings list --run ${RUN} --json`));
  const frame = await fetch(`${base}/web/discord-turns/${MSG}/replay/${REC}/frames/000001.jpg`, { headers: AUTH });
  assert.equal(frame.status, 200);
  assert.deepEqual(Buffer.from(await frame.arrayBuffer()), JPEG);
  const bad = await fetch(`${base}/web/discord-turns/not-a-message/replay/${REC}/frames/000001.jpg`, { headers: AUTH });
  assert.equal(bad.status, 404);
});

test("the Discord live route proxies run discord:<id> and keeps the token server-side", async (t) => {
  const { base, requests } = await setup(t);
  const res = await fetch(`${base}/web/discord-turns/${MSG}/live`, { headers: AUTH });
  const text = await res.text();
  assert.match(text, /event: step/);
  assert.match(text, /event: end\ndata: \{"seq":2,"reason":"session-ended"\}/);
  assert.ok(!text.includes(TOKEN));
  assert.equal(requests.length, 1);
  const url = new URL(requests[0].url, "http://x");
  assert.equal(url.searchParams.get("run"), RUN);
  assert.equal(requests[0].auth, `Bearer ${TOKEN}`);
});

test("Discord turn pages need the dashboard's auth and a numeric id", async (t) => {
  const { base, requests } = await setup(t);
  for (const p of [`/web/discord-turns/${MSG}`, `/web/discord-turns/${MSG}/live`, `/web/discord-turns/${MSG}/replay`]) {
    const res = await fetch(base + p);
    assert.equal(res.status, 401, p);
  }
  for (const p of ["/web/discord-turns/abc", "/web/discord-turns/abc/live"]) {
    const res = await fetch(base + p, { headers: AUTH });
    assert.equal(res.status, 404, p);
  }
  assert.equal(requests.length, 0);
});

test("web.js runs on a standalone page without the palette or thread search", () => {
  const page = loadWebJs({ setup: ({ byId }) => { delete byId.palette; delete byId["thread-search"]; } });
  page.fire("htmx:afterSwap", { target: page.byId.threads, elt: page.byId.threads });
  assert.ok(page.body.listeners["htmx:beforeSwap"].length > 0);
});
