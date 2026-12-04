// #3095 — GET /api/web/brain/graph: cached `wiki graph --json`, keyed on the
// wiki's git HEAD plus the newest page mtime, single-flight, behind requireAuth.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { execFileSync } = require("node:child_process");
const express = require("express");

process.env.AUGMENTAGENT_API_KEY = "synthetic-brain-key";

const { initDb, getDb } = require("../dist/db");
const { requireAuth } = require("../dist/security");
const { ReadDb } = require("../dist/web/readDb");
const { ChangeWatcher } = require("../dist/web/changeWatcher");
const { createWebRoutes } = require("../dist/web/routes");
const { BrainGraphCache, wikiCacheKey, runGraphCli } = require("../dist/web/brainGraph");

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "brain-"));
initDb(path.join(dir, "data.db"));
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

const GRAPH = {
  nodes: [{ id: "people/ada.md", title: "Ada", group: "people", kind: "page", degree: 0, freshness: "fresh", as_of_ms: 1, tags: [] }],
  edges: [],
  groups: ["people"],
  generated_at_ms: 1,
};

/** A source whose key the test moves and whose builds the test releases. */
function fakeSource() {
  const src = { k: "a", builds: 0, pending: [] };
  src.key = async () => src.k;
  src.build = () => {
    src.builds++;
    return new Promise((resolve) => src.pending.push(resolve));
  };
  src.release = (value) => src.pending.splice(0).forEach((r) => r(value));
  return src;
}

async function startApp(t, cache) {
  const readDb = new ReadDb(getDb().name);
  const watcher = new ChangeWatcher(readDb);
  const app = express();
  app.use(requireAuth);
  app.use(createWebRoutes({ readDb: () => readDb, watcher: () => watcher, brainGraph: () => cache }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.closeAllConnections();
    server.close();
    readDb.close();
  });
  const base = `http://127.0.0.1:${server.address().port}`;
  return async (url, { auth = true } = {}) => {
    const res = await fetch(base + url, { headers: auth ? { authorization: "Bearer synthetic-brain-key" } : {} });
    return { status: res.status, body: await res.json() };
  };
}

test("cache hit: a second request with the same key does not rebuild", async () => {
  const src = fakeSource();
  const cache = new BrainGraphCache(src);
  const first = cache.get();
  await new Promise((r) => setImmediate(r));
  src.release(GRAPH);
  assert.deepEqual(await first, GRAPH);
  assert.deepEqual(await cache.get(), GRAPH);
  assert.equal(src.builds, 1);
});

test("rebuilds when the key moves", async () => {
  const src = fakeSource();
  const cache = new BrainGraphCache(src);
  const first = cache.get();
  await new Promise((r) => setImmediate(r));
  src.release(GRAPH);
  await first;
  src.k = "b";
  const second = cache.get();
  await new Promise((r) => setImmediate(r));
  const next = { ...GRAPH, generated_at_ms: 2 };
  src.release(next);
  assert.deepEqual(await second, next);
  assert.equal(src.builds, 2);
});

test("single-flight: concurrent requests share one build", async () => {
  const src = fakeSource();
  const cache = new BrainGraphCache(src);
  const all = Promise.all([cache.get(), cache.get(), cache.get()]);
  await new Promise((r) => setImmediate(r));
  assert.equal(src.builds, 1);
  src.release(GRAPH);
  assert.deepEqual(await all, [GRAPH, GRAPH, GRAPH]);
});

test("a failed build is not cached", async () => {
  let builds = 0;
  const cache = new BrainGraphCache({
    key: async () => "a",
    build: async () => {
      if (++builds === 1) throw new Error("boom");
      return GRAPH;
    },
  });
  await assert.rejects(cache.get(), /boom/);
  assert.deepEqual(await cache.get(), GRAPH);
});

test("GET /api/web/brain/graph serves the graph JSON unchanged, and 401s without auth", async (t) => {
  const cache = new BrainGraphCache({ key: async () => "a", build: async () => GRAPH });
  const call = await startApp(t, cache);
  const ok = await call("/api/web/brain/graph");
  assert.equal(ok.status, 200);
  assert.deepEqual(ok.body, GRAPH);
  const denied = await call("/api/web/brain/graph", { auth: false });
  assert.equal(denied.status, 401);
});

test("GET /api/web/brain/graph is a JSON 500 when the build fails", async (t) => {
  const cache = new BrainGraphCache({ key: async () => "a", build: async () => { throw new Error("cli gone"); } });
  const call = await startApp(t, cache);
  const res = await call("/api/web/brain/graph");
  assert.equal(res.status, 500);
  assert.equal(res.body.code, "internal");
});

test("wikiCacheKey moves on a new commit and on a page edit", async () => {
  const wiki = fs.mkdtempSync(path.join(tmpRoot, "brain-wiki-"));
  try {
    const git = (...args) => execFileSync("git", ["-C", wiki, ...args], { stdio: "ignore" });
    git("init", "-q");
    fs.mkdirSync(path.join(wiki, "people"));
    const page = path.join(wiki, "people", "ada.md");
    fs.writeFileSync(page, "# Ada\n");
    fs.utimesSync(page, 1000, 1000);
    fs.utimesSync(path.dirname(page), 1000, 1000); // only the page is newer later
    git("add", ".");
    git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "one");
    const k1 = await wikiCacheKey(wiki);
    assert.equal(await wikiCacheKey(wiki), k1, "stable while nothing changes");
    fs.utimesSync(page, 2000, 2000);
    const k2 = await wikiCacheKey(wiki);
    assert.notEqual(k2, k1, "page mtime moves the key");
    git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "two", "--allow-empty");
    assert.notEqual(await wikiCacheKey(wiki), k2, "HEAD moves the key");
  } finally {
    fs.rmSync(wiki, { recursive: true, force: true });
  }
});

test("wikiCacheKey works on a wiki that is not a git repo", async () => {
  const wiki = fs.mkdtempSync(path.join(tmpRoot, "brain-nogit-"));
  try {
    fs.mkdirSync(path.join(wiki, "orgs"));
    fs.writeFileSync(path.join(wiki, "orgs", "x.md"), "x");
    assert.equal(typeof (await wikiCacheKey(wiki)), "string");
  } finally {
    fs.rmSync(wiki, { recursive: true, force: true });
  }
});

test("runGraphCli runs `--wiki-dir <wiki> wiki graph --json --include-memory` and parses stdout", async (t) => {
  const bin = path.join(dir, "fake-augmentagent");
  fs.writeFileSync(bin, `#!/bin/sh\nprintf '%s' '${JSON.stringify({ argv: "ARGS" })}' | sed "s|ARGS|$*|"\n`, { mode: 0o755 });
  const prev = process.env.AUGMENTAGENT_BIN;
  process.env.AUGMENTAGENT_BIN = bin;
  t.after(() => {
    if (prev === undefined) delete process.env.AUGMENTAGENT_BIN;
    else process.env.AUGMENTAGENT_BIN = prev;
  });
  assert.deepEqual(await runGraphCli("/w"), { argv: "--wiki-dir /w wiki graph --json --include-memory" });
});
