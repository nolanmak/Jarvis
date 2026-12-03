// #3097 — the Brain view (epic #3100): the page behind requireAuth, the app shell
// and palette entries, and the browser helpers in public/js/brain-page.js (run
// under node:vm). Every page, person and actor here is synthetic.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const crypto = require("node:crypto");
const express = require("express");
const Database = require("better-sqlite3");

process.env.AUGMENTAGENT_API_KEY = "synthetic-brain-key";
delete process.env.MODE;

const { initDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { requireAuth } = require("../dist/security");
const { createBrainRoutes, brainPageConfig } = require("../dist/web/brainPage");
const { createFragmentRoutes } = require("../dist/web/fragments");
const { palettePeople } = require("../dist/web/people");
const { toBrainData } = require("../dist/web/brain.logic");
const fixture = require("./fixtures/brain-graph.json");

const root = path.join(__dirname, "..");
const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "brain-"));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
{
  const w = new Database(dbPath);
  w.exec(`CREATE TABLE web_threads(id TEXT PRIMARY KEY, title TEXT NOT NULL,
    title_set INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL, changed_at INTEGER NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0);`);
  w.close();
}
const wikiDir = path.join(dir, "wiki");
fs.mkdirSync(path.join(wikiDir, "people"), { recursive: true });
const page = (slug, front) => fs.writeFileSync(path.join(wikiDir, "people", `${slug}.md`), `---\nkind: person\n${front}\n---\n\nBody.\n`);
page("avery-stone", 'name: "Avery Stone"');
page("blake-rivers", 'name: "Blake Rivers"\nstatus: deprecated');
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

async function listen(t, app) {
  app.set("view engine", "ejs");
  app.set("views", path.join(root, "views"));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => server.close());
  const base = `http://127.0.0.1:${server.address().port}`;
  return async (url, headers = {}) => {
    const res = await fetch(base + url, { headers, redirect: "manual" });
    return { status: res.status, html: await res.text() };
  };
}

const AUTH = { authorization: "Bearer synthetic-brain-key" };
async function brainApp(t) {
  const app = express();
  app.use(requireAuth);
  app.use(createBrainRoutes());
  return listen(t, app);
}

async function shellApp(t) {
  const readDb = new ReadDb(dbPath);
  t.after(() => readDb.close());
  const app = express();
  app.use(createFragmentRoutes({ readDb: () => readDb, people: () => palettePeople(wikiDir) }));
  return listen(t, app);
}

// --- The page ---

test("GET /brain is behind requireAuth", async (t) => {
  const get = await brainApp(t);
  assert.equal((await get("/brain")).status, 401);
  const nav = await get("/brain", { accept: "text/html", "sec-fetch-mode": "navigate", "sec-fetch-dest": "document" });
  assert.ok([401, 302].includes(nav.status), `navigation without auth: ${nav.status}`);
  assert.doesNotMatch(nav.html, /graph-wrap/);
});

test("dashboard.ts mounts the Brain routes after the auth middleware", () => {
  const src = fs.readFileSync(path.join(root, "src", "dashboard.ts"), "utf8");
  const auth = src.indexOf("requireAuth(req, res, next);");
  const mount = src.indexOf("router.use(createBrainRoutes())");
  assert.ok(auth > 0 && mount > auth, "createBrainRoutes mounted after requireAuth");
  assert.match(src, /createFragmentRoutes\(\{ people: \(\) => palettePeople\(\) \}\)/);
});

test("GET /brain renders the renderer markup, its scripts in order and the vendored SRI", async (t) => {
  const get = await brainApp(t);
  const res = await get("/brain", AUTH);
  assert.equal(res.status, 200);
  const html = res.html;
  for (const id of ["graph-wrap", "graph", "g-find", "g-names", "g-filter-btn", "g-fit", "g-sugg", "g-panel", "g-card", "g-status", "brain-now", "brain-detail"]) {
    assert.match(html, new RegExp(`id="${id}"`), id);
  }
  const order = ["/js/brain.js", "/vendor/brain-graph/graph.js", "/js/brain-page.js"].map((src) => html.indexOf(`<script src="${src}"`));
  assert.ok(order.every((i) => i > 0) && order[0] < order[1] && order[1] < order[2], "brain.js, graph.js, brain-page.js in order");
  const sri = (file) => "sha384-" + crypto.createHash("sha384").update(fs.readFileSync(path.join(root, "public", file))).digest("base64");
  assert.ok(html.includes(`<script src="/vendor/brain-graph/graph.js" integrity="${sri("vendor/brain-graph/graph.js")}" defer>`));
  assert.ok(html.includes(`href="/vendor/brain-graph/graph.css" integrity="${sri("vendor/brain-graph/graph.css")}"`));
  assert.match(html, /<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">/);
  assert.match(html, /href="\/manifest\.json"/);
  assert.match(html, /data-focus=""/);
  const cfg = JSON.parse(html.match(/data-config="([^"]*)"/)[1].replace(/&#34;/g, '"').replace(/&amp;/g, "&"));
  assert.deepEqual(cfg, JSON.parse(JSON.stringify(brainPageConfig())));
});

test("GET /brain?focus= is honoured and escaped", async (t) => {
  const get = await brainApp(t);
  assert.match((await get("/brain?focus=people%2Favery-stone.md", AUTH)).html, /data-focus="people\/avery-stone\.md"/);
  const xss = (await get(`/brain?focus=${encodeURIComponent('"><img src=x>')}`, AUTH)).html;
  assert.doesNotMatch(xss, /<img src=x>/);
  assert.match((await get(`/brain?focus=${"a".repeat(600)}`, AUTH)).html, new RegExp(`data-focus="a{300}"`));
});

// --- App shell and palette ---

test("the app shell's More menu links to the Brain", async (t) => {
  const get = await shellApp(t);
  const html = (await get("/")).html;
  assert.match(html, /<a role="menuitem" href="\/brain">Brain<\/a>/);
});

test("the palette has a Brain command and Open in Brain for people", async (t) => {
  const get = await shellApp(t);
  assert.match((await get("/web/palette?q=brain")).html, /href="\/brain"[\s\S]*?>Brain</);
  const avery = (await get("/web/palette?q=avery")).html;
  assert.match(avery, /href="\/people\/avery-stone"[\s\S]*?Avery Stone[\s\S]*?Person/);
  assert.match(avery, /href="\/brain\?focus=people%2Favery-stone\.md"[\s\S]*?Open Avery Stone in Brain/);
  // Deprecated pages are not offered; the empty palette lists no people.
  assert.doesNotMatch((await get("/web/palette?q=blake")).html, /Blake Rivers/);
  assert.doesNotMatch((await get("/web/palette?q=")).html, /Avery Stone/);
});

// --- Browser helpers (public/js/brain-page.js) ---

function helpers() {
  const context = { document: { getElementById: () => null }, console };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(fs.readFileSync(path.join(root, "public/js/brain-page.js"), "utf8"), context);
  // Values from the vm realm compare structurally once copied into this one.
  return Object.fromEntries(Object.entries(context.BrainPage).map(([k, fn]) => [k, (...a) => plain(fn(...a))]));
}
function plain(v) { return v === undefined ? v : JSON.parse(JSON.stringify(v)); }
const cfg = plain(brainPageConfig());

test("toRenderer matches the server's toBrainData on the fixture", () => {
  const B = helpers();
  assert.deepEqual(plain(B.toRenderer(fixture, cfg)), plain(toBrainData(fixture)));
});

test("filterGraph keeps stale pages only and drops switched-off edge kinds", () => {
  const B = helpers();
  const g = {
    nodes: [["people/a.md", "page", "stale"], ["people/b.md", "page", "fresh"], ["orgs/c.md", "page", "stale"], ["ghost/d", "ghost", "unknown"]]
      .map(([id, kind, freshness]) => ({ id, kind, freshness })),
    edges: [{ source: 0, target: 1, kind: "link" }, { source: "people/a.md", target: "orgs/c.md", kind: "org" },
      { source: 0, target: 2, kind: "cosource", weight: 2 }, { source: 0, target: 3, kind: "link" }],
    groups: ["people"],
  };
  const all = B.filterGraph(g, { staleOnly: false, off: [] });
  assert.equal(all.nodes.length, 4);
  assert.equal(all.edges.length, 4);
  const stale = B.filterGraph(g, { staleOnly: true, off: [] });
  assert.deepEqual(stale.nodes.map((n) => n.id), ["people/a.md", "orgs/c.md"]);
  assert.deepEqual(stale.edges.map((e) => [e.source, e.target, e.kind]), [["people/a.md", "orgs/c.md", "org"], ["people/a.md", "orgs/c.md", "cosource"]]);
  const noOrg = B.filterGraph(g, { staleOnly: false, off: ["org", "cosource"] });
  assert.deepEqual(noOrg.edges.map((e) => e.kind), ["link", "link"]);
  assert.deepEqual(g.edges[0], { source: 0, target: 1, kind: "link" }, "input untouched");
});

test("the Now ticker keeps the newest five as actor → title", () => {
  const B = helpers();
  let list = [];
  for (let i = 0; i < 7; i++) list = B.pushTouch(list, { path: `people/p${i}.md`, kind: "read", actor: `a${i}`, at_ms: i });
  assert.equal(list.length, 5);
  assert.deepEqual(list.map((x) => x.actor), ["a6", "a5", "a4", "a3", "a2"]);
  assert.equal(B.tickerLine({ actor: "ingest", path: "people/jane-doe.md" }, "Jane Doe"), "ingest → Jane Doe");
  assert.equal(B.tickerLine({ path: "people/jane-doe.md" }, ""), "agent → people/jane-doe");
});

test("resolveId accepts paths with or without .md", () => {
  const B = helpers();
  const ids = new Set(["people/jane-doe.md", "orgs/acme"]);
  const has = (id) => ids.has(id);
  assert.equal(B.resolveId("people/jane-doe", has), "people/jane-doe.md");
  assert.equal(B.resolveId("people/jane-doe.md", has), "people/jane-doe.md");
  assert.equal(B.resolveId("/orgs/acme.md", has), "orgs/acme");
  assert.equal(B.resolveId("nope", has), null);
});

test("cardRows formats group, freshness, public tags, degree and last touch", () => {
  const B = helpers();
  const now = Date.UTC(2026, 11, 2, 12);
  const node = { id: "people/jane.md", title: "Jane", group: "people", kind: "page", degree: 4, freshness: "stale", as_of_ms: Date.UTC(2026, 10, 3), tags: ["friend", "romantic", "investor"] };
  const rows = Object.fromEntries(B.cardRows(node, { kind: "write", actor: "ingest", at_ms: now - 120_000 }, now, cfg));
  assert.equal(rows.Group, "people");
  assert.match(rows.Freshness, /^Stale · as of Nov 3, 2026$/);
  assert.equal(rows.Tags, "friend, investor");
  assert.equal(rows.Links, "4");
  assert.equal(rows["Last touched"], "write by ingest · 2m ago");
  const bare = Object.fromEntries(B.cardRows({ ...node, tags: [], freshness: "unknown", as_of_ms: null }, null, now, cfg));
  assert.equal(bare.Freshness, "Unknown");
  assert.equal(bare.Tags, undefined);
  assert.equal(bare["Last touched"], "Not this session");
  const ghost = Object.fromEntries(B.cardRows({ id: "x", title: "x", kind: "ghost", degree: 1 }, null, now, cfg));
  assert.equal(ghost.Group, "Not created yet");
});
