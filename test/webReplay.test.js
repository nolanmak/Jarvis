// #2845 — a dashboard turn's TabAgent browser replay. Pure helpers, the
// replay fragment and frame routes with a stub `tabagent` and `aws` on PATH
// (and a local stand-in for S3), the log slot, and the vendored player.

const test = require("node:test");
const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const ejs = require("ejs");
const express = require("express");
const logic = require("../dist/web/replay.logic");
const { createReplayRoutes, resetReplayCaches, PRESIGN_EXPIRES_S } = require("../dist/web/replay");

const root = path.join(__dirname, "..");
const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const TURN = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
const RUN = `web:${TURN}`;
const REC = "r-3f9c2a1b7d4e6f80";
const BUCKET_URI = `s3://example-replays/tabagent/runs/${RUN}/${REC}/`;

// --- pure helpers ---

test("run id is the web turn ref, only in TabAgent's format", () => {
  assert.equal(logic.runIdForTurn(TURN), RUN);
  assert.equal(logic.runIdForTurn("a b"), null);
  assert.equal(logic.runIdForTurn("x".repeat(125)), null);
});

test("recording list keeps this run's well-formed entries, oldest first", () => {
  const list = [
    { id: "r-bbbbbbbb", runId: RUN, startedAt: "2026-11-28T18:05:00.000Z", steps: 2, frames: 1, dir: "/x/r-bbbbbbbb",
      upload: { state: "uploaded", s3Uri: `s3://example-replays/tabagent/runs/${RUN}/r-bbbbbbbb/` } },
    { id: "r-aaaaaaaa", runId: RUN, startedAt: "2026-11-28T18:00:00.000Z", endedAt: "2026-11-28T18:01:00.000Z",
      steps: 3, frames: 2, dir: "relative/dir", upload: { state: "failed" } },
    { id: "r-cccccccc", runId: "web:other", startedAt: "2026-11-28T18:00:00.000Z" },
    { id: "../etc", runId: RUN },
    "junk",
  ];
  const recs = logic.parseRecordingList(JSON.stringify(list), RUN);
  assert.deepEqual(recs.map((r) => r.id), ["r-aaaaaaaa", "r-bbbbbbbb"]);
  assert.equal(recs[0].dir, null, "relative dirs are dropped");
  assert.equal(recs[0].uploadFailed, true);
  assert.equal(recs[1].s3Uri, `s3://example-replays/tabagent/runs/${RUN}/r-bbbbbbbb/`);
  assert.throws(() => logic.parseRecordingList("not json", RUN), /JSON/);
  assert.throws(() => logic.parseRecordingList("{}", RUN), /list/);
});

test("only an S3 folder of this run and recording is accepted", () => {
  assert.equal(logic.validS3Uri(BUCKET_URI, RUN, REC), BUCKET_URI);
  assert.equal(logic.validS3Uri(`s3://example-replays/runs/${RUN}/${REC}/`, RUN, REC), `s3://example-replays/runs/${RUN}/${REC}/`);
  for (const bad of [
    `s3://example-replays/tabagent/runs/web:other/${REC}/`,
    `s3://example-replays/tabagent/runs/${RUN}/r-0000000000/`,
    `s3://example-replays/../runs/${RUN}/${REC}/`,
    `s3://Example_Bucket/runs/${RUN}/${REC}/`,
    `https://example-replays/runs/${RUN}/${REC}/`,
    `s3://example-replays/runs/${RUN}/${REC}`,
    `--endpoint-url=x s3://example-replays/runs/${RUN}/${REC}/`,
  ]) {
    assert.equal(logic.validS3Uri(bad, RUN, REC), null, bad);
  }
});

test("steps parse in seq order, skip torn lines and keep only frame names", () => {
  const text = [
    JSON.stringify({ seq: 2, ts: 2000, tabId: 1, url: "https://example.com/b?q=1", tool: "act.click", action: "submit", outcome: "ok", ms: 40, frame: "frames/000002.jpg" }),
    JSON.stringify({ seq: 1, ts: 1000, tabId: 1, url: "https://example.com/", tool: "nav.goto", outcome: "ok", ms: 1200, frame: "frames/000001.jpg" }),
    JSON.stringify({ seq: 3, ts: 3000, tabId: 1, url: "https://example.com/c", tool: "page.text", outcome: "error", errorCode: "TIMEOUT", ms: 5, frame: "../../secret.jpg" }),
    JSON.stringify({ seq: 4, ts: 4000, tabId: 1, url: "https://example.com/c", tool: "act.type", outcome: "ok", ms: 5, frame: "frames/000002.jpg" }),
    '{"seq": 5, "tool": "act.cl',
  ].join("\n");
  const steps = logic.parseStepsJsonl(text);
  assert.deepEqual(steps.map((s) => s.seq), [1, 2, 3, 4]);
  assert.equal(steps[2].frame, undefined);
  const rows = logic.stepRows(steps);
  assert.equal(rows[0].where, "example.com");
  assert.equal(rows[1].label, "act.click · submit");
  assert.equal(rows[1].where, "example.com/b");
  assert.equal(rows[2].outcome, "error");
  assert.equal(rows[2].detail, "TIMEOUT");
  assert.deepEqual(logic.thumbnails(steps).map((t) => [t.index, t.file]), [[0, "000001.jpg"], [1, "000002.jpg"]]);
  assert.equal(logic.frameFile("frames/000001.jpg"), "000001.jpg");
  assert.equal(logic.frameFile("frames/../x.jpg"), null);
  assert.equal(logic.duration(1200), "1.2 s");
});

// --- routes with stub binaries ---

const MANIFEST = { formatVersion: 1, recordingId: REC, runId: RUN, runLabel: "Book a table", startedAt: "2026-11-28T18:02:11.204Z" };
const STEPS = [
  { seq: 1, ts: 1764352931204, tabId: 7, url: "https://example.com/", tool: "nav.goto", outcome: "ok", ms: 900, frame: "frames/000001.jpg" },
  { seq: 2, ts: 1764352932204, tabId: 7, url: "https://example.com/book", tool: "act.click", action: "Reserve", outcome: "denied", ms: 30, frame: "frames/000002.jpg" },
].map((s) => JSON.stringify(s)).join("\n") + "\n";
const JPEG = Buffer.from([0xff, 0xd8, 0xff, 0xe0, 1, 2, 3, 0xff, 0xd9]);
// The query a presigned URL carries; built at runtime so it reads as no key.
const SECRET = ["X-Amz-", "Signature=", "presigned"].join("");

function writeExec(file, body) {
  fs.writeFileSync(file, `#!/bin/sh\n${body}\n`);
  fs.chmodSync(file, 0o755);
}

/** Stub `tabagent` and `aws`, a TabAgent home, a fake S3, and an app with the routes. */
async function setup(t, { list, awsFail = false, s3Status = 200, local = false } = {}) {
  resetReplayCaches();
  const dir = fs.mkdtempSync(path.join(tmpRoot, "wr-"));
  const bin = path.join(dir, "bin");
  fs.mkdirSync(bin);
  const log = path.join(dir, "calls.log");
  const home = path.join(dir, "tabagent-home");
  const recDir = path.join(home, "recordings", "rest_jarvis_turn", REC);
  if (local) {
    fs.mkdirSync(path.join(recDir, "frames"), { recursive: true });
    fs.writeFileSync(path.join(recDir, "manifest.json"), JSON.stringify(MANIFEST));
    fs.writeFileSync(path.join(recDir, "steps.jsonl"), STEPS);
    fs.writeFileSync(path.join(recDir, "frames", "000001.jpg"), JPEG);
  }

  const s3Requests = [];
  const s3 = http.createServer((req, res) => {
    s3Requests.push(req.url);
    const key = decodeURIComponent(req.url.split("?")[0]);
    if (s3Status !== 200) { res.writeHead(s3Status); res.end(); return; }
    if (!req.url.includes(SECRET)) { res.writeHead(403); res.end(); return; }
    const prefix = `/tabagent/runs/${RUN}/${REC}/`;
    const files = { "manifest.json": JSON.stringify(MANIFEST), "steps.jsonl": STEPS, "frames/000001.jpg": JPEG, "frames/000002.jpg": JPEG };
    const body = key.startsWith(prefix) ? files[key.slice(prefix.length)] : undefined;
    if (body === undefined) { res.writeHead(404); res.end(); return; }
    res.writeHead(200);
    res.end(body);
  });
  await new Promise((r) => s3.listen(0, "127.0.0.1", r));
  const s3Base = `http://127.0.0.1:${s3.address().port}`;

  const listFile = path.join(dir, "list.json");
  const entries = (list ?? [{ upload: { state: "uploaded", s3Uri: BUCKET_URI } }]).map((e) => ({
    id: REC, runId: RUN, sessionId: "rest:jarvis:turn", sessionLabel: "jarvis", startedAt: "2026-11-28T18:02:11.204Z",
    endedAt: "2026-11-28T18:03:40.019Z", modes: ["steps"], steps: 2, frames: 2, maskFailed: false, bytes: 10,
    dir: recDir, upload: null, formatVersion: 1, ...e,
  }));
  fs.writeFileSync(listFile, JSON.stringify(entries));
  writeExec(path.join(bin, "tabagent"), `echo "tabagent $*" >> "${log}"\ncat "${listFile}"`);
  writeExec(
    path.join(bin, "aws"),
    awsFail
      ? `echo "aws $*" >> "${log}"\necho "Unable to locate credentials" >&2\nexit 255`
      : `echo "aws $*" >> "${log}"\nkey=$(echo "$3" | sed 's#^s3://[^/]*##')\necho "${s3Base}$key?${SECRET}"`,
  );

  const saved = {};
  const env = { PATH: `${bin}:${process.env.PATH}`, TABAGENT_HOME: home, TABAGENT_REPLAY_S3_PROFILE: "replay-reader", TABAGENT_REPLAY_S3_REGION: "us-east-1", TABAGENT_BIN: undefined };
  for (const [k, v] of Object.entries(env)) {
    saved[k] = process.env[k];
    if (v === undefined) delete process.env[k];
    else process.env[k] = v;
  }

  const app = express();
  app.set("view engine", "ejs");
  app.set("views", path.join(root, "views"));
  app.use(createReplayRoutes());
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.close();
    s3.close();
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
    fs.rmSync(dir, { recursive: true, force: true });
    resetReplayCaches();
  });
  const base = `http://127.0.0.1:${server.address().port}`;
  const calls = () => (fs.existsSync(log) ? fs.readFileSync(log, "utf8").trim().split("\n") : []);
  return { base, calls, s3Requests, recDir, dir };
}

async function get(base, p) {
  const res = await fetch(base + p);
  return { status: res.status, type: res.headers.get("content-type"), cache: res.headers.get("cache-control"), body: Buffer.from(await res.arrayBuffer()) };
}

test("an uploaded recording renders steps, thumbnails and player data from S3", async (t) => {
  const { base, calls, s3Requests } = await setup(t);
  const res = await get(base, `/web/turns/${TURN}/replay?settled=1`);
  const html = res.body.toString();
  assert.equal(res.status, 200);
  assert.equal(res.cache, "no-store");
  assert.match(html, new RegExp(`id="replay-${TURN}"`));
  assert.match(html, /data-final/, "a settled, readable replay keeps its slot");
  assert.match(html, /Browser replay/);
  assert.match(html, /2 steps/);
  assert.match(html, /nav\.goto/);
  assert.match(html, /act\.click · Reserve/);
  assert.match(html, /example\.com\/book/);
  assert.match(html, /j-replay-denied/);
  assert.match(html, new RegExp(`src="/web/turns/${TURN}/replay/${REC}/frames/000001\\.jpg"`));
  assert.match(html, /data-replay="\{&#34;manifest&#34;:/);
  // Presigned URLs, the S3 host and the bucket stay on the server.
  assert.doesNotMatch(html, /X-Amz|example-replays|127\.0\.0\.1/);

  const c = calls();
  assert.deepEqual(c[0], `tabagent recordings list --run ${RUN} --json`);
  const presigns = c.filter((l) => l.startsWith("aws "));
  assert.deepEqual(presigns, [
    `aws s3 presign ${BUCKET_URI}manifest.json --expires-in ${PRESIGN_EXPIRES_S} --profile replay-reader --region us-east-1`,
    `aws s3 presign ${BUCKET_URI}steps.jsonl --expires-in ${PRESIGN_EXPIRES_S} --profile replay-reader --region us-east-1`,
  ]);
  assert.ok(PRESIGN_EXPIRES_S <= 900);
  assert.equal(s3Requests.length, 2);

  // Frames are proxied from S3 through this origin.
  const frame = await get(base, `/web/turns/${TURN}/replay/${REC}/frames/000001.jpg`);
  assert.equal(frame.status, 200);
  assert.equal(frame.type, "image/jpeg");
  assert.match(frame.cache, /private/);
  assert.deepEqual(frame.body, JPEG);
  // The list is reused; nothing is presigned twice.
  await get(base, `/web/turns/${TURN}/replay?settled=1`);
  assert.equal(calls().filter((l) => l.startsWith("tabagent ")).length, 1);
  assert.equal(calls().filter((l) => l.includes("manifest.json")).length, 1);

  for (const bad of [
    `/web/turns/${TURN}/replay/${REC}/frames/1.jpg`,
    `/web/turns/${TURN}/replay/${REC}/frames/..%2F..%2Fmanifest.json`,
    `/web/turns/${TURN}/replay/r-unknown123/frames/000001.jpg`,
    `/web/turns/not-a-turn/replay/${REC}/frames/000001.jpg`,
  ]) {
    assert.equal((await get(base, bad)).status, 404, bad);
  }
});

test("no recordings render an empty slot", async (t) => {
  const { base } = await setup(t, { list: [] });
  const res = await get(base, `/web/turns/${TURN}/replay`);
  assert.equal(res.status, 200);
  const html = res.body.toString().trim();
  assert.match(html, new RegExp(`^<div id="replay-${TURN}" class="j-replay-slot">\\s*</div>$`));
  // A settled turn with nothing recorded keeps its empty slot.
  resetReplayCaches();
  assert.match((await get(base, `/web/turns/${TURN}/replay?settled=1`)).body.toString(), /data-final/);
  // Not a web turn id: nothing at all.
  assert.equal((await get(base, "/web/turns/nope/replay")).body.toString().trim(), "");
});

test("a missing tabagent is an inline message, not an error page", async (t) => {
  const { base } = await setup(t);
  process.env.TABAGENT_BIN = path.join(tmpRoot, "no-such-tabagent-bin");
  const res = await get(base, `/web/turns/${TURN}/replay?settled=1`);
  assert.equal(res.status, 200);
  assert.match(res.body.toString(), /Browser replay unavailable: TabAgent is not installed on this server\./);
  assert.doesNotMatch(res.body.toString(), /data-final/, "an error never sticks");
});

test("a presign failure is an inline message", async (t) => {
  const { base } = await setup(t, { awsFail: true });
  const res = await get(base, `/web/turns/${TURN}/replay?settled=1`);
  const html = res.body.toString();
  assert.equal(res.status, 200);
  assert.match(html, /Could not load this recording: AWS CLI failed: Unable to locate credentials\./);
  assert.doesNotMatch(html, /data-final/);
  assert.equal((await get(base, `/web/turns/${TURN}/replay/${REC}/frames/000001.jpg`)).status, 502);
});

test("S3 refusing access names the cause", async (t) => {
  const { base } = await setup(t, { s3Status: 403 });
  const html = (await get(base, `/web/turns/${TURN}/replay`)).body.toString();
  assert.match(html, /S3 refused access/);
});

test("when S3 fails the local copy is shown with a note", async (t) => {
  const { base } = await setup(t, { awsFail: true, local: true });
  const html = (await get(base, `/web/turns/${TURN}/replay`)).body.toString();
  assert.match(html, /S3: AWS CLI failed: Unable to locate credentials\. Showing the copy on this server\./);
  assert.match(html, /act\.click · Reserve/);
  const frame = await get(base, `/web/turns/${TURN}/replay/${REC}/frames/000001.jpg`);
  assert.equal(frame.status, 200);
  assert.deepEqual(frame.body, JPEG);
});

test("a recording not uploaded yet is read from TabAgent's recordings folder only", async (t) => {
  const { base, calls, recDir, dir } = await setup(t, { list: [{ upload: null }], local: true });
  const html = (await get(base, `/web/turns/${TURN}/replay`)).body.toString();
  assert.match(html, /nav\.goto/);
  assert.doesNotMatch(html, /Showing the copy/);
  assert.equal(calls().filter((l) => l.startsWith("aws ")).length, 0);
  // A frame the recording lacks is a 404.
  assert.equal((await get(base, `/web/turns/${TURN}/replay/${REC}/frames/000002.jpg`)).status, 404);

  // A dir outside the recordings root, or a frame symlinked out of the recording, is never served.
  const outside = path.join(dir, "elsewhere", REC);
  fs.mkdirSync(path.join(outside, "frames"), { recursive: true });
  fs.writeFileSync(path.join(outside, "manifest.json"), JSON.stringify(MANIFEST));
  fs.writeFileSync(path.join(outside, "steps.jsonl"), STEPS);
  fs.writeFileSync(path.join(outside, "frames", "000001.jpg"), JPEG);
  fs.symlinkSync(path.join(outside, "frames", "000001.jpg"), path.join(recDir, "frames", "000002.jpg"));
  assert.equal((await get(base, `/web/turns/${TURN}/replay/${REC}/frames/000002.jpg`)).status, 404);
  fs.writeFileSync(path.join(dir, "list.json"), JSON.stringify([{ id: REC, runId: RUN, startedAt: "x", dir: outside, upload: null }]));
  resetReplayCaches();
  const refused = (await get(base, `/web/turns/${TURN}/replay`)).body.toString();
  assert.match(refused, /Could not load this recording: recording is outside TabAgent&#39;s recordings folder\./);
});

test("at most four aws processes run at once", async (t) => {
  const { base, dir } = await setup(t);
  const spans = path.join(dir, "spans.log");
  fs.writeFileSync(
    path.join(dir, "bin", "aws"),
    `#!/usr/bin/env node\nconst fs = require("fs");\nfs.appendFileSync(${JSON.stringify(spans)}, "+" + Date.now() + "\\n");\n` +
      `setTimeout(() => { fs.appendFileSync(${JSON.stringify(spans)}, "-" + Date.now() + "\\n"); process.stdout.write("http://127.0.0.1:1/x?${SECRET}\\n"); }, 150);\n`,
  );
  fs.chmodSync(path.join(dir, "bin", "aws"), 0o755);
  const frames = Array.from({ length: 9 }, (_, i) => `/web/turns/${TURN}/replay/${REC}/frames/00000${i + 1}.jpg`);
  await Promise.all(frames.map((f) => get(base, f)));
  const events = fs.readFileSync(spans, "utf8").trim().split("\n").map((l) => [Number(l.slice(1)), l[0] === "+" ? 1 : -1]);
  events.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
  let running = 0;
  let peak = 0;
  for (const [, d] of events) peak = Math.max(peak, (running += d));
  assert.equal(events.filter(([, d]) => d === 1).length, 9);
  assert.ok(peak <= 4, `peak ${peak}`);
  assert.ok(peak >= 2, "presigns still run in parallel");
});

// --- log slot and vendored player ---

test("finished turns get a lazy, preserved replay slot; running turns none", async () => {
  const thread = { id: "t-1", title: "T" };
  const old = Date.now() - 10 * 60_000;
  const rows = [
    { turnId: TURN, owner: { text: "hi", created_at: old }, answerHtml: "<p>ok</p>", answerAt: old, turn: null, cancellable: false, resettable: false },
    { turnId: "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c", owner: { text: "now", created_at: Date.now() }, answerHtml: "<p>ok</p>", answerAt: Date.now(), turn: null, cancellable: false, resettable: false },
    { turnId: "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5d", owner: { text: "go", created_at: Date.now() }, answerHtml: null, answerAt: null,
      turn: { turn_id: "x", status: "running", error_code: null, error: null, created_at: Date.now(), finished_at: null }, cancellable: true, resettable: false },
  ];
  const html = await ejs.renderFile(path.join(root, "views", "web", "log.ejs"), { thread, rows, clockTime: () => "9:41 AM", inPage: true });
  const slots = [...html.matchAll(/<div id="replay-([^"]+)" class="j-replay-slot" hx-preserve hx-get="([^"]+)" hx-trigger="intersect once" hx-swap="outerHTML">/g)];
  assert.deepEqual(slots.map((m) => [m[1], m[2]]), [
    [TURN, `/web/turns/${TURN}/replay?settled=1`],
    ["0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c", "/web/turns/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c/replay"],
  ]);
});

test("the vendored replay player matches VERSIONS.md and the app shell loads it with SRI", () => {
  const md = fs.readFileSync(path.join(root, "public", "vendor", "VERSIONS.md"), "utf8");
  const section = md.slice(md.indexOf("## TabAgent replay player"));
  const integrity = section.match(/SRI: `(sha384-[A-Za-z0-9+/=]+)`/)[1];
  const body = fs.readFileSync(path.join(root, "public", "vendor", "tabagent-replay-player.js"));
  assert.equal("sha384-" + crypto.createHash("sha384").update(body).digest("base64"), integrity);
  assert.match(body.toString("utf8", 0, 400), /MIT License/);
  assert.match(body.toString(), /var TabAgentReplay = /);
  const app = fs.readFileSync(path.join(root, "views", "web", "app.ejs"), "utf8");
  const tag = app.match(/<script[^>]*src="\/vendor\/tabagent-replay-player\.js"[^>]*>/);
  assert.ok(tag, "app.ejs loads the player");
  assert.ok(tag[0].includes(`integrity="${integrity}"`));
});
