// #2797 — Jarvis Dashboard People / CRM view and relationship stats.
// Pure logic (frontmatter parse + write-back, effective tags, drifting,
// filters, stats) and the routes behind the real requireAuth. All people,
// handles and messages here are synthetic.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const Database = require("better-sqlite3");

process.env.AUGMENTAGENT_API_KEY = "synthetic-people-key";
delete process.env.MODE;

const { initDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { requireAuth } = require("../dist/security");
const logic = require("../dist/web/people.logic");
const { createPeopleRoutes } = require("../dist/web/people");

const DAY = 86_400_000;
const WEEK = 7 * DAY;
// Fixed clock: Saturday 2026-06-20T12:00:00Z (weeks start Monday).
const NOW = Date.UTC(2026, 5, 20, 12);

// ---------------------------------------------------------------------------
// Frontmatter parsing
// ---------------------------------------------------------------------------

test("parseFrontmatter reads the schema's YAML subset: block maps, flow lists/maps, block lists of maps", () => {
  const raw = [
    "---",
    "kind: person",
    "key: avery-stone",
    "name: \"Avery Stone\"",
    "sources: [m-1, 'm-2']",
    "identities:",
    "  email: [avery@example.com, a.stone@example.org]",
    "  phone: [\"+15550100001\"]",
    "  discord: \"100000000000000001\"  # quoted snowflake",
    "  twitter: averys",
    "strength:",
    "  score: 72.5",
    "  computed: 2026-06-10",
    "  msgs_365d: 410",
    "  days_since_their_last: 3",
    "  channels: [imessage, gmail]",
    "tags: [friend, coworker]",
    "tag_evidence: {friend: [m-1, m-2], coworker: [m-3]}",
    "close: true",
    "trust: 4",
    "events:",
    "  - date: 2026-03-15",
    "    kind: birthday",
    "    source_message_id: m-9",
    "  - date: 2025-11-04",
    "    kind: new_job",
    "topics:",
    "  - climbing",
    "  - ai-agents",
    "ship_lead: {offering: fleet, fit: 0.8, why: \"Runs ops, a: b\", computed: 2026-06-01}",
    "---",
    "",
    "# Avery Stone",
    "",
    "Body text.",
  ].join("\n");
  const fm = logic.parseFrontmatter(raw);
  assert.ok(fm);
  const d = fm.data;
  assert.equal(d.kind, "person");
  assert.equal(d.name, "Avery Stone");
  assert.deepEqual(d.sources, ["m-1", "m-2"]);
  assert.deepEqual(d.identities.email, ["avery@example.com", "a.stone@example.org"]);
  assert.deepEqual(d.identities.phone, ["+15550100001"]);
  assert.equal(d.identities.discord, "100000000000000001");
  assert.equal(d.identities.twitter, "averys");
  assert.equal(d.strength.score, 72.5);
  assert.equal(d.strength.computed, "2026-06-10");
  assert.deepEqual(d.strength.channels, ["imessage", "gmail"]);
  assert.deepEqual(d.tags, ["friend", "coworker"]);
  assert.deepEqual(d.tag_evidence, { friend: ["m-1", "m-2"], coworker: ["m-3"] });
  assert.equal(d.close, true);
  assert.equal(d.trust, 4);
  assert.deepEqual(d.events, [
    { date: "2026-03-15", kind: "birthday", source_message_id: "m-9" },
    { date: "2025-11-04", kind: "new_job" },
  ]);
  assert.deepEqual(d.topics, ["climbing", "ai-agents"]);
  assert.deepEqual(d.ship_lead, { offering: "fleet", fit: 0.8, why: "Runs ops, a: b", computed: "2026-06-01" });
  assert.match(fm.body, /# Avery Stone/);
});

test("parseFrontmatter returns null without a frontmatter block and tolerates junk lines", () => {
  assert.equal(logic.parseFrontmatter("no frontmatter here"), null);
  const fm = logic.parseFrontmatter("---\nkind: person\n: weird\n  stray indented\ntags: [friend\n---\n");
  assert.equal(fm.data.kind, "person");
});

// ---------------------------------------------------------------------------
// Frontmatter write-back
// ---------------------------------------------------------------------------

const PAGE = [
  "---",
  "kind: person",
  "key: blake-rivers",
  "updated: 2026-06-01T10:00:00-07:00",
  "identities:",
  "  email: [blake@example.com]",
  "tags_user:",
  "  - friend",
  "  - investor",
  "cadence: monthly",
  "strength:",
  "  score: 41",
  "  computed: 2026-06-10",
  "---",
  "",
  "**Blake Rivers**",
  "",
  "## Relationship",
  "",
  "Met at a synthetic meetup.",
  "",
].join("\n");

test("setFrontmatterField replaces a block-list key in place and keeps everything else byte-for-byte", () => {
  const out = logic.setFrontmatterField(PAGE, "tags_user", ["coworker", "romantic"]);
  assert.ok(out.includes("tags_user: [coworker, romantic]\ncadence: monthly\n"));
  assert.ok(!out.includes("  - investor"));
  // Untouched: every other line, in order, plus the body.
  const strip = (s) => s.split("\n").filter((l) => !l.startsWith("tags_user") && !/^ {2}- /.test(l)).join("\n");
  assert.equal(strip(out), strip(PAGE));
  assert.ok(out.endsWith("## Relationship\n\nMet at a synthetic meetup.\n"));
});

test("setFrontmatterField appends a missing key, updates a scalar, and removes a key with undefined", () => {
  const added = logic.setFrontmatterField(PAGE, "close", true);
  assert.match(added, /\n {2}computed: 2026-06-10\nclose: true\n---\n/);
  const cad = logic.setFrontmatterField(PAGE, "cadence", "weekly");
  assert.ok(cad.includes("\ncadence: weekly\n"));
  assert.ok(!cad.includes("monthly"));
  const removed = logic.setFrontmatterField(PAGE, "tags_user", undefined);
  assert.ok(!removed.includes("tags_user"));
  assert.ok(!removed.includes("  - friend"));
  assert.ok(removed.includes("  email: [blake@example.com]\ncadence: monthly\n"));
  // An explicit empty list is kept (owner said "no tags"), distinct from absent.
  assert.ok(logic.setFrontmatterField(PAGE, "tags_user", []).includes("\ntags_user: []\n"));
  // A nested key with the same name is not mistaken for the top-level one.
  const nested = "---\nkind: person\nstrength:\n  cadence: x\n---\n";
  assert.equal(logic.setFrontmatterField(nested, "cadence", "weekly"), "---\nkind: person\nstrength:\n  cadence: x\ncadence: weekly\n---\n");
});

// ---------------------------------------------------------------------------
// Effective tags, drifting, bands, filters
// ---------------------------------------------------------------------------

function person(over = {}) {
  return logic.toPerson("p", { kind: "person", ...over }, "", NOW);
}

test("drifting only flags strong or cadenced relationships with known activity", () => {
  const s = (score, days) => ({ score, days_since_their_last: days, computed: "2026-06-20" });
  assert.equal(person({ strength: s(49, 60) }).drifting, false, "weak contacts are not drifting");
  assert.equal(person({ strength: s(49, 60), cadence: "monthly" }).drifting, true, "an owner cadence counts at any strength");
  assert.equal(person({ strength: s(80, 9999) }).drifting, false, "never heard from them is unknown, not quiet");
  assert.equal(person({ strength: s(80, 60), crm_exclude: "bot" }).drifting, false, "excluded pages never drift");
  assert.equal(person({ strength: s(80, 60) }).drifting, true);
});

test("effective tags: tags_user wins when present (even empty), else classifier tags; unknown tags dropped", () => {
  assert.deepEqual(person({ tags: ["friend"], tags_user: ["investor"] }).tags, ["investor"]);
  assert.deepEqual(person({ tags: ["friend"], tags_user: [] }).tags, []);
  assert.deepEqual(person({ tags: ["friend", "not-a-tag"] }).tags, ["friend"]);
  assert.deepEqual(person({}).tags, []);
  assert.equal(person({ tags_user: ["friend"] }).tagsSource, "user");
  assert.equal(person({ tags: ["friend"] }).tagsSource, "classifier");
});

test("drifting: past the cadence's days, else past 30 days; ad-hoc never drifts; age is counted from computed", () => {
  const s = (days, computed = "2026-06-20") => ({ score: 50, days_since_their_last: days, computed });
  assert.equal(person({ strength: s(8), cadence: "weekly" }).drifting, true);
  assert.equal(person({ strength: s(6), cadence: "weekly" }).drifting, false);
  assert.equal(person({ strength: s(15), cadence: "bi-weekly" }).drifting, true);
  assert.equal(person({ strength: s(31) }).drifting, true);
  assert.equal(person({ strength: s(30) }).drifting, false);
  assert.equal(person({ strength: s(80), cadence: "quarterly" }).drifting, false);
  assert.equal(person({ strength: s(91), cadence: "quarterly" }).drifting, true);
  assert.equal(person({ strength: s(400), cadence: "ad-hoc" }).drifting, false);
  // 25 days at compute time, computed 10 days before NOW → 35 days now.
  const aged = person({ strength: s(25, "2026-06-10") });
  assert.equal(aged.daysSinceLast, 35);
  assert.equal(aged.drifting, true);
  // No strength data → unknown, not drifting.
  assert.equal(person({}).drifting, false);
  assert.equal(person({}).daysSinceLast, null);
  assert.equal(logic.driftThresholdDays("monthly"), 30);
  assert.equal(logic.driftThresholdDays(undefined), 30);
  assert.equal(logic.driftThresholdDays("ad-hoc"), null);
});

test("live message_index contact overrides an older frontmatter days_since_their_last", () => {
  const p = logic.toPerson("p", { kind: "person", strength: { score: 50, days_since_their_last: 40, computed: "2026-06-20" } }, "", NOW, {
    theirLastMs: NOW - 2 * DAY,
  });
  assert.equal(p.daysSinceLast, 2);
  assert.equal(p.drifting, false);
});

test("legacy days_since_last is still read; responsiveness and unanswered_days map to the person", () => {
  const legacy = person({ strength: { score: 50, days_since_last: 40, computed: "2026-06-20" } });
  assert.equal(legacy.daysSinceLast, 40);
  const p = person({ strength: { score: 50, days_since_their_last: 3, computed: "2026-06-20", responsiveness: 0.4, unanswered_days: 6, dm: 10, email: 2, group_msgs: 5, shared_groups: 1 } });
  assert.equal(p.responsiveness, 0.4);
  assert.equal(p.awaitingReplyDays, 6);
  assert.deepEqual(p.breakdown, { dm: 10, email: 2, groupMsgs: 5, sharedGroups: 1 });
  assert.equal(person({ strength: { score: 50, unanswered_days: 0 } }).awaitingReplyDays, null);
});

test("strength bands", () => {
  assert.equal(logic.strengthBand(80), "strong");
  assert.equal(logic.strengthBand(60), "strong");
  assert.equal(logic.strengthBand(59.9), "medium");
  assert.equal(logic.strengthBand(30), "medium");
  assert.equal(logic.strengthBand(2), "weak");
  assert.equal(logic.strengthBand(null), "unscored");
});

test("filterPeople: tag, band, drifting, text query; sortPeople by score/name/last", () => {
  const ps = [
    logic.toPerson("a", { name: "Avery", tags: ["friend"], strength: { score: 80, days_since_their_last: 2, computed: "2026-06-20" } }, "", NOW),
    logic.toPerson("b", { name: "Blake", tags_user: ["investor"], strength: { score: 40, days_since_their_last: 45, computed: "2026-06-20" } }, "", NOW),
    logic.toPerson("c", { name: "Casey", tags: ["friend", "coworker"], cadence: "weekly", strength: { score: 10, days_since_their_last: 9, computed: "2026-06-20" } }, "", NOW),
    logic.toPerson("d", { name: "Devon" }, "", NOW),
  ];
  const slugs = (xs) => xs.map((p) => p.slug);
  assert.deepEqual(slugs(logic.filterPeople(ps, { tag: "friend" })), ["a", "c"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { tag: "untagged" })), ["d"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { band: "medium" })), ["b"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { band: "unscored" })), ["d"]);
  // b is quiet but weak (40, no cadence), so only c counts as drifting.
  assert.deepEqual(slugs(logic.filterPeople(ps, { drifting: true })), ["c"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { q: "cas" })), ["c"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { tag: "friend", drifting: true })), ["c"]);
  assert.deepEqual(slugs(logic.sortPeople(ps, "score", "desc")), ["a", "b", "c", "d"]);
  assert.deepEqual(slugs(logic.sortPeople(ps, "name", "desc")), ["d", "c", "b", "a"]);
  // Last contact ascending = most recent first; unknown last.
  assert.deepEqual(slugs(logic.sortPeople(ps, "last", "asc")), ["a", "c", "b", "d"]);
  const parsed = logic.parseFilters({ tag: "friend", band: "bogus", drifting: "1", sort: "name", dir: "asc", q: " av " });
  assert.deepEqual(parsed, { tag: "friend", role: undefined, band: undefined, drifting: true, q: "av", sort: "name", dir: "asc" });
});

test("kanban groups by effective tag (a person in each of their tags) and ship-lead by stage", () => {
  const ps = [
    logic.toPerson("a", { tags: ["friend", "ship-lead"], ship_lead: { stage: "contacted", fit: 0.9 } }, "", NOW),
    logic.toPerson("b", { tags: ["ship-lead"], ship_lead: { fit: 0.5 } }, "", NOW),
    logic.toPerson("c", {}, "", NOW),
  ];
  const cols = logic.kanbanByTag(ps);
  const col = (k) => cols.find((c) => c.key === k).people.map((p) => p.slug);
  assert.deepEqual(col("friend"), ["a"]);
  assert.deepEqual(col("ship-lead"), ["a", "b"]);
  assert.deepEqual(col("untagged"), ["c"]);
  const stages = logic.kanbanByStage(ps);
  assert.deepEqual(stages.map((c) => [c.key, c.people.map((p) => p.slug)]), [["contacted", ["a"]], ["unstaged", ["b"]]]);
});

test("family and tech-friend are known tags: kept, filterable, kanban columns, stats rows; a person can be friend and tech-friend", () => {
  assert.deepEqual(logic.TAG_VOCABULARY.slice(0, 3), ["friend", "family", "tech-friend"]);
  assert.deepEqual(person({ tags: ["friend", "tech-friend", "cousin"] }).tags, ["friend", "tech-friend"]);
  assert.deepEqual(person({ tags_user: ["family", "stepdad"] }).tags, ["family"]);
  const ps = [
    logic.toPerson("a", { tags: ["friend", "tech-friend"] }, "", NOW),
    logic.toPerson("b", { tags_user: ["family"] }, "", NOW),
    logic.toPerson("c", { tags: ["friend"] }, "", NOW),
  ];
  const slugs = (xs) => xs.map((p) => p.slug);
  assert.deepEqual(slugs(logic.filterPeople(ps, { tag: "tech-friend" })), ["a"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { tag: "family" })), ["b"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { tag: "friend" })), ["a", "c"]);
  assert.equal(logic.parseFilters({ tag: "tech-friend" }).tag, "tech-friend");
  assert.equal(logic.parseFilters({ tag: "family" }).tag, "family");
  const cols = logic.kanbanByTag(ps);
  const col = (k) => cols.find((c) => c.key === k).people.map((p) => p.slug);
  assert.deepEqual(cols.slice(0, 3).map((c) => c.key), ["friend", "family", "tech-friend"]);
  assert.deepEqual(col("tech-friend"), ["a"]);
  assert.deepEqual(col("family"), ["b"]);
  assert.deepEqual(col("friend"), ["a", "c"]);
});

test("roles are a separate facet: parsed (unknown dropped), filterable, a kanban board and a stats row", () => {
  assert.equal(logic.ROLE_VOCABULARY.length, 13);
  const a = logic.toPerson("a", { tags: ["friend", "tech-friend"], roles: ["Engineer", "founder", "ninja", "engineer"] }, "", NOW);
  assert.deepEqual(a.roles, ["engineer", "founder"]);
  assert.deepEqual(a.tags, ["friend", "tech-friend"], "roles never leak into tags");
  assert.deepEqual(person({ roles: "designer" }).roles, ["designer"]);
  assert.deepEqual(person({}).roles, []);
  const ps = [a, logic.toPerson("b", { roles: ["investor"], tags: ["investor"] }, "", NOW), logic.toPerson("c", {}, "", NOW)];
  const slugs = (xs) => xs.map((p) => p.slug);
  assert.deepEqual(slugs(logic.filterPeople(ps, { role: "founder" })), ["a"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { role: "none" })), ["c"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { role: "investor", tag: "investor" })), ["b"]);
  assert.deepEqual(slugs(logic.filterPeople(ps, { q: "founder" })), ["a"]);
  assert.equal(logic.parseFilters({ role: "sales-gtm" }).role, "sales-gtm");
  assert.equal(logic.parseFilters({ role: "none" }).role, "none");
  assert.equal(logic.parseFilters({ role: "ninja" }).role, undefined);
  const cols = logic.kanbanByRole(ps);
  assert.deepEqual(cols.map((c) => c.key), [...logic.ROLE_VOCABULARY, "none"]);
  const col = (k) => cols.find((c) => c.key === k).people.map((p) => p.slug);
  assert.deepEqual(col("engineer"), ["a"]);
  assert.deepEqual(col("founder"), ["a"]);
  assert.deepEqual(col("none"), ["c"]);
  const stats = logic.computeStats(ps, new Map(), NOW);
  assert.deepEqual(stats.perRole.find((r) => r.role === "founder"), { role: "founder", count: 1 });
  assert.deepEqual(stats.perRole.find((r) => r.role === "none"), { role: "none", count: 1 });
  assert.deepEqual(logic.sanitizeForExport(a).roles, ["engineer", "founder"]);
  assert.match(logic.peopleCsv([logic.sanitizeForExport(a)]), /^slug,name,tags,roles,/);
  assert.match(logic.peopleCsv([logic.sanitizeForExport(a)]), /\na,A,friend;tech-friend,engineer;founder,/);
});

test("sanitizeForExport strips romantic from every tag field and the evidence map", () => {
  const p = logic.toPerson("a", {
    tags: ["friend", "romantic"],
    tags_user: ["romantic", "coworker"],
    tags_suggested: ["romantic"],
    tag_evidence: { romantic: ["m-1"], coworker: ["m-2"] },
  }, "", NOW);
  const out = logic.sanitizeForExport(p);
  assert.ok(!JSON.stringify(out).includes("romantic"));
  assert.deepEqual(out.tags, ["coworker"]);
  assert.deepEqual(out.tagEvidence, { coworker: ["m-2"] });
});

test("weeklyTimeline buckets per-week counts by channel, newest week last, zero-filled", () => {
  const rows = [
    { platform: "imessage", wk: logic.weekIndex(NOW - 1 * DAY), n: 3 },
    { platform: "gmail", wk: logic.weekIndex(NOW - 1 * DAY), n: 1 },
    { platform: "imessage", wk: logic.weekIndex(NOW - 3 * WEEK), n: 2 },
  ];
  const tl = logic.weeklyTimeline(rows, NOW, 4);
  assert.equal(tl.weeks.length, 4);
  assert.deepEqual(tl.channels, ["imessage", "gmail"]);
  assert.deepEqual(tl.weeks.map((w) => w.counts.imessage || 0), [2, 0, 0, 3]);
  assert.deepEqual(tl.weeks.map((w) => w.total), [2, 0, 0, 4]);
  assert.match(tl.weeks[0].start, /^\d{4}-\d{2}-\d{2}$/);
});

test("handle normalisation matches score.py: emails lowercased, phones by last 10 digits, WhatsApp JIDs as phones", () => {
  assert.equal(logic.normHandle("Avery@Example.com"), "avery@example.com");
  assert.equal(logic.normHandle("+1 (555) 010-0001"), "5550100001");
  assert.equal(logic.normHandle("15550100001@s.whatsapp.net"), "5550100001");
  assert.equal(logic.normHandle("@averys"), "averys");
  assert.deepEqual(
    [...logic.personHandles({ email: ["A@Example.com"], phone: ["+15550100001"], twitter: "@averys", discord: "1000" })].sort(),
    ["1000", "5550100001", "a@example.com", "averys"],
  );
});

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "wp-"));
const wikiDir = path.join(dir, "wiki");
const peopleDir = path.join(wikiDir, "people");
fs.mkdirSync(peopleDir, { recursive: true });
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

function writePage(slug, lines, body = `\n**${slug}**\n`) {
  fs.writeFileSync(path.join(peopleDir, `${slug}.md`), `---\n${lines.join("\n")}\n---\n${body}`);
}

writePage("avery-stone", [
  "kind: person",
  "key: avery-stone",
  "name: Avery Stone",
  "identities:",
  "  email: [avery@example.com]",
  "  phone: [\"+15550100001\"]",
  "  instagram: averys",
  "strength:",
  "  score: 82",
  "  computed: 2026-06-20",
  "  msgs_365d: 600",
  "  days_since_their_last: 1",
  "  dm: 520",
  "  email: 30",
  "  group_msgs: 50",
  "  shared_groups: 2",
  "  responsiveness: 0.83",
  "  unanswered_days: 0",
  "  channels: [imessage, email, group]",
  "tags: [friend, romantic]",
  "tag_evidence: {friend: [m-a1], romantic: [m-a2]}",
  "events:",
  "  - date: 2026-03-15",
  "    kind: birthday",
  "    source_message_id: m-a3",
], "\n# Avery Stone\n\nSecret body line.\n");
writePage("blake-rivers", [
  "kind: person",
  "key: blake-rivers",
  "identities:",
  "  email: [blake@example.com]",
  "strength:",
  "  score: 35",
  "  computed: 2026-06-20",
  "  msgs_365d: 40",
  "  days_since_their_last: 50",
  "  responsiveness: 0.25",
  "  unanswered_days: 12",
  "  channels: [email]",
  "tags: [investor]",
  "tags_user:",
  "  - investor",
  "  - romantic",
  "cadence: monthly",
  "topics: [fundraising]",
], "\n**Blake Rivers**\n\nKeep this body.\n");
writePage("casey-old", [
  "kind: person",
  "key: casey-old",
  "status: deprecated",
  "redirect: avery-stone",
]);
writePage("devon-quinn", [
  "kind: person",
  "key: devon-quinn",
  "tags: [coworker, ship-lead]",
  "ship_lead: {offering: fleet, fit: 0.7, stage: qualified}",
]);
fs.writeFileSync(path.join(peopleDir, "README.txt"), "not a page");

{
  const w = new Database(dbPath);
  // DDL copied from crates/augmentagent-store/src/store.rs (#1103), the source of truth.
  w.exec(`CREATE TABLE IF NOT EXISTS message_index (
    message_id TEXT PRIMARY KEY, platform TEXT NOT NULL, conv_kind TEXT NOT NULL,
    conversation_id TEXT NOT NULL, conversation_title TEXT, container TEXT,
    sender_handle TEXT NOT NULL, sender_label TEXT, counterpart_handle TEXT,
    from_me INTEGER NOT NULL, ts_ms INTEGER NOT NULL, ts_fallback INTEGER NOT NULL DEFAULT 0,
    has_attachment INTEGER NOT NULL, extractor_version INTEGER NOT NULL);`);
  const add = w.prepare(`INSERT INTO message_index(message_id, platform, conv_kind, conversation_id, sender_handle,
    counterpart_handle, from_me, ts_ms, has_attachment, extractor_version) VALUES (?,?,?,?,?,?,?,?,0,1)`);
  let i = 0;
  const msg = (platform, kind, sender, counterpart, fromMe, ts) =>
    add.run(`m${i++}`, platform, kind, `c-${platform}-${counterpart || sender}`, sender, counterpart, fromMe, ts);
  // Avery: iMessage by phone (in both directions) and email.
  msg("imessage", "dm", "+15550100001", "+15550100001", 0, NOW - 1 * DAY);
  msg("imessage", "dm", "me", "+15550100001", 1, NOW - 1 * DAY);
  msg("imessage", "dm", "me", "+1 555 010 0001", 1, NOW - 2 * WEEK);
  msg("gmail", "dm", "Avery@Example.com", "Avery@Example.com", 0, NOW - 3 * DAY);
  // Avery in a group (from her) counts as a group message on that platform.
  msg("whatsapp", "group", "15550100001@s.whatsapp.net", null, 0, NOW - 4 * DAY);
  // Blake: an old email, outside the 365-day window, and one inside.
  msg("gmail", "dm", "blake@example.com", "blake@example.com", 0, NOW - 400 * DAY);
  msg("gmail", "dm", "blake@example.com", "blake@example.com", 0, NOW - 50 * DAY);
  // Unknown handle: not attributed to anyone.
  msg("sms", "dm", "+15559999999", "+15559999999", 0, NOW - DAY);
  w.close();
}

async function startApp(t, opts = {}) {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.use(express.json());
  app.use(express.urlencoded({ extended: true }));
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(requireAuth);
  app.use(createPeopleRoutes({ readDb: () => readDb, wikiDir: () => wikiDir, now: () => NOW, pollMs: 30, heartbeatMs: 1000, ...opts }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.closeAllConnections();
    server.close();
    readDb.close();
  });
  const base = `http://127.0.0.1:${server.address().port}`;
  const call = async (method, url, { json, form, auth = true } = {}) => {
    const headers = {};
    if (auth) headers.authorization = "Bearer synthetic-people-key";
    let body;
    if (json !== undefined) {
      headers["content-type"] = "application/json";
      body = JSON.stringify(json);
    } else if (form) {
      headers["content-type"] = "application/x-www-form-urlencoded";
      body = new URLSearchParams(form).toString();
    }
    const res = await fetch(base + url, { method, headers, body, redirect: "manual" });
    const text = await res.text();
    let parsed;
    try { parsed = JSON.parse(text); } catch { parsed = undefined; }
    return { status: res.status, headers: res.headers, text, json: parsed };
  };
  return { call, base };
}

const ROUTES = [
  ["GET", "/people"],
  ["GET", "/people/stats"],
  ["GET", "/relationships"],
  ["GET", "/people/avery-stone"],
  ["POST", "/people/avery-stone"],
  ["GET", "/api/people"],
  ["GET", "/api/people/stats"],
  ["GET", "/api/people/export"],
  ["GET", "/api/people/events"],
  ["GET", "/api/people/avery-stone"],
  ["PATCH", "/api/people/avery-stone"],
];

test("every People route is behind requireAuth", async (t) => {
  const { call } = await startApp(t);
  for (const [method, url] of ROUTES) {
    const res = await call(method, url, { auth: false });
    assert.equal(res.status, 401, `${method} ${url}`);
  }
});

test("dashboard.ts mounts the People routes after the auth middleware", () => {
  const src = fs.readFileSync(path.join(__dirname, "..", "src", "dashboard.ts"), "utf8");
  const auth = src.indexOf("requireAuth(req, res, next);");
  const mount = src.indexOf("router.use(createPeopleRoutes())");
  assert.ok(auth > 0 && mount > auth, "createPeopleRoutes mounted after requireAuth");
});

test("GET /api/people lists live pages with filters and sort, skipping deprecated pages and non-markdown", async (t) => {
  const { call } = await startApp(t);
  const all = await call("GET", "/api/people");
  assert.equal(all.status, 200);
  assert.deepEqual(all.json.people.map((p) => p.slug), ["avery-stone", "blake-rivers", "devon-quinn"]);
  const avery = all.json.people[0];
  assert.equal(avery.name, "Avery Stone");
  assert.equal(avery.score, 82);
  assert.equal(avery.band, "strong");
  assert.equal(avery.msgs365d, 600);
  assert.equal(avery.daysSinceLast, 1);
  assert.equal(avery.responsiveness, 0.83);
  assert.equal(all.json.people[1].awaitingReplyDays, 12);
  // Blake's name comes from the bold body line.
  assert.equal(all.json.people[1].name, "Blake Rivers");
  assert.deepEqual((await call("GET", "/api/people?drifting=1")).json.people.map((p) => p.slug), ["blake-rivers"]);
  assert.deepEqual((await call("GET", "/api/people?tag=coworker")).json.people.map((p) => p.slug), ["devon-quinn"]);
  assert.deepEqual((await call("GET", "/api/people?band=medium")).json.people.map((p) => p.slug), ["blake-rivers"]);
  assert.deepEqual((await call("GET", "/api/people?sort=name&dir=desc")).json.people.map((p) => p.slug), ["devon-quinn", "blake-rivers", "avery-stone"]);
});

test("romantic never appears in any JSON or export payload, and filtering by it returns nobody", async (t) => {
  const { call } = await startApp(t);
  const urls = [
    "/api/people",
    "/api/people?tag=romantic",
    "/api/people/stats",
    "/api/people/export",
    "/api/people/export?format=csv",
    "/api/people/avery-stone",
    "/api/people/blake-rivers",
  ];
  for (const url of urls) {
    const res = await call("GET", url);
    assert.equal(res.status, 200, url);
    assert.ok(!/romantic/i.test(res.text), `romantic leaked in ${url}`);
  }
  assert.deepEqual((await call("GET", "/api/people?tag=romantic")).json.people, []);
  const csv = await call("GET", "/api/people/export?format=csv");
  assert.match(csv.headers.get("content-type"), /text\/csv/);
  assert.match(csv.headers.get("content-disposition"), /attachment/);
  assert.match(csv.text, /^slug,name,tags,/);
  assert.match(csv.text, /avery-stone,Avery Stone,friend,/);
  const exp = await call("GET", "/api/people/export");
  assert.match(exp.headers.get("content-disposition"), /attachment/);
  assert.deepEqual(exp.json.people.find((p) => p.slug === "blake-rivers").tags, ["investor"]);
});

// Visible text only: drop <title>/<script>/<style> elements, then every tag
// (attributes such as title=, aria-label=, value=, data-*, href go with it).
const visibleText = (html) =>
  html
    .replace(/<(title|script|style)\b[^>]*>[\s\S]*?<\/\1>/gi, " ")
    .replace(/<[^>]*>/g, " ");

test("romantic renders as a red dot, never the visible word, on every owner HTML view", async (t) => {
  const { call } = await startApp(t);
  const views = {
    table: "/people",
    filtered: "/people?tag=romantic",
    board: "/people?view=kanban",
    roleBoard: "/people?view=kanban&group=role",
    person: "/people/avery-stone",
    stats: "/people/stats",
  };
  for (const [name, url] of Object.entries(views)) {
    const res = await call("GET", url);
    assert.equal(res.status, 200, name);
    assert.ok(!/romantic/i.test(visibleText(res.text)), `${name}: visible "romantic" text`);
  }
  const dot = /<span class="j-tag-dot" role="img" aria-label="romantic" title="romantic" style="[^"]*background:#ef4444/;
  const table = (await call("GET", "/people")).text;
  assert.match(table, dot, "table chip");
  assert.match(table, /<option value="romantic"[^>]*title="romantic"[^>]*aria-label="romantic"[^>]*>●<\/option>/, "filter option");
  const board = (await call("GET", "/people?view=kanban")).text;
  assert.match(board, /data-column="romantic"[\s\S]*?<h2[^>]*title="romantic"[^>]*><span class="j-tag-dot"/, "board heading");
  const page = (await call("GET", "/people/avery-stone")).text;
  assert.match(page, dot, "person header");
  assert.match(page, /name="tags_user" value="romantic"[^>]*aria-label="romantic"[^>]*> <span class="j-tag-dot"/, "edit checkbox");
  const stats = (await call("GET", "/people/stats")).text;
  assert.match(stats, /<circle [^>]*style="fill:#ef4444" role="img" aria-label="romantic">/, "stats row label");
  // Other tags keep their words.
  assert.match(visibleText(table), /\bfriend\b/);
});

test("the owner-authenticated HTML views do show romantic", async (t) => {
  const { call } = await startApp(t);
  const list = await call("GET", "/people");
  assert.equal(list.status, 200);
  assert.match(list.headers.get("content-type"), /text\/html/);
  assert.match(list.text, /romantic/);
  assert.match(list.text, /href="\/people\/avery-stone"/);
  assert.match(list.text, /href="\/api\/people\/export\?format=csv"/);
  assert.match((await call("GET", "/people?tag=romantic")).text, /Avery Stone/);
  const page = (await call("GET", "/people/avery-stone")).text;
  assert.match(page, /romantic/);
  assert.match(page, /Responsiveness/);
  assert.match(page, /83%/);
  for (const label of ["DMs", "Email", "Group messages", "Shared groups"]) assert.ok(page.includes(label), label);
  assert.match((await call("GET", "/people/blake-rivers")).text, /awaiting reply 12 d/);
});

test("GET /people supports the table and kanban views", async (t) => {
  const { call } = await startApp(t);
  const table = (await call("GET", "/people?drifting=1")).text;
  assert.match(table, /<table/);
  assert.match(table, /Blake Rivers/);
  assert.match(table, /awaiting reply 12 d/);
  assert.ok(!table.includes("Avery Stone</a>"), "filtered out");
  const kanban = (await call("GET", "/people?view=kanban")).text;
  assert.match(kanban, /data-column="friend"/);
  assert.match(kanban, /data-column="ship-lead"/);
  assert.match(kanban, /data-column="family"/);
  assert.match(kanban, /data-column="tech-friend"/);
  const filter = (await call("GET", "/people")).text;
  assert.match(filter, /<option value="family"/);
  assert.match(filter, /<option value="tech-friend"/);
  const stages = (await call("GET", "/people?view=kanban&tag=ship-lead")).text;
  assert.match(stages, /data-column="qualified"/);
});

test("GET /api/people/:slug returns identities, breakdown, weekly timeline by channel, events and evidence ids — no bodies", async (t) => {
  const { call } = await startApp(t);
  const res = await call("GET", "/api/people/avery-stone");
  assert.equal(res.status, 200);
  const p = res.json.person;
  assert.deepEqual(p.identities.email, ["avery@example.com"]);
  assert.equal(p.identities.instagram, "averys");
  assert.deepEqual(p.events, [{ date: "2026-03-15", kind: "birthday", source_message_id: "m-a3" }]);
  assert.deepEqual(p.tagEvidence, { friend: ["m-a1"] });
  const tl = res.json.timeline;
  assert.equal(tl.weeks.length, 52);
  const last = tl.weeks[tl.weeks.length - 1];
  const total = tl.weeks.reduce((s, w) => s + w.total, 0);
  assert.equal(total, 5);
  assert.ok(tl.channels.includes("imessage") && tl.channels.includes("gmail") && tl.channels.includes("whatsapp"));
  assert.ok(last.total >= 1);
  const b = res.json.activity;
  assert.equal(b.sent, 2);
  assert.equal(b.received, 3);
  assert.equal(b.dmMessages, 4);
  assert.equal(b.groupMessages, 1);
  assert.deepEqual(b.channels.sort(), ["gmail", "imessage", "whatsapp"]);
  assert.ok(!res.text.includes("Secret body line"));
  // Blake: the 400-day-old email is outside the window.
  const blake = (await call("GET", "/api/people/blake-rivers")).json;
  assert.equal(blake.timeline.weeks.reduce((s, w) => s + w.total, 0), 1);
});

test("unknown, deprecated and path-escaping slugs", async (t) => {
  const { call } = await startApp(t);
  assert.equal((await call("GET", "/api/people/nobody")).status, 404);
  assert.equal((await call("GET", "/api/people/..%2F..%2Fdata")).status, 404);
  assert.equal((await call("GET", "/people/nobody")).status, 404);
  const dep = await call("GET", "/people/casey-old");
  assert.equal(dep.status, 302);
  assert.equal(dep.headers.get("location"), "/people/avery-stone");
});

test("PATCH /api/people/:slug writes owner fields, keeps other frontmatter and body, and preserves a hidden romantic tag", async (t) => {
  const { call } = await startApp(t);
  const file = path.join(peopleDir, "blake-rivers.md");
  const before = fs.readFileSync(file, "utf8");
  const res = await call("PATCH", "/api/people/blake-rivers", { json: { tags_user: ["investor", "entrepreneur"], cadence: "weekly", close: true } });
  assert.equal(res.status, 200);
  assert.ok(!res.text.includes("romantic"));
  assert.deepEqual(res.json.person.tags, ["investor", "entrepreneur"]);
  const after = fs.readFileSync(file, "utf8");
  // romantic was invisible to the JSON client, so it survives the round trip.
  assert.match(after, /\ntags_user: \[investor, entrepreneur, romantic\]\n/);
  assert.match(after, /\ncadence: weekly\n/);
  assert.match(after, /\nclose: true\n/);
  for (const keep of ["kind: person", "key: blake-rivers", "  email: [blake@example.com]", "  score: 35", "tags: [investor]", "topics: [fundraising]"]) {
    assert.ok(after.includes(keep), keep);
  }
  assert.ok(after.endsWith("\n**Blake Rivers**\n\nKeep this body.\n"));
  assert.ok(!after.includes("  - investor"));
  // Validation: unknown tag, bad cadence, romantic via JSON, non-boolean close.
  for (const body of [{ tags_user: ["nope"] }, { cadence: "daily" }, { tags_user: ["romantic"] }, { close: "yes" }, {}]) {
    assert.equal((await call("PATCH", "/api/people/blake-rivers", { json: body })).status, 400, JSON.stringify(body));
  }
  assert.equal((await call("PATCH", "/api/people/nobody", { json: { cadence: "weekly" } })).status, 404);
  fs.writeFileSync(file, before);
});

test("PATCH /api/people/:slug accepts family and tech-friend, which then filter and count", async (t) => {
  const { call } = await startApp(t);
  const file = path.join(peopleDir, "devon-quinn.md");
  const before = fs.readFileSync(file, "utf8");
  t.after(() => fs.writeFileSync(file, before));
  const res = await call("PATCH", "/api/people/devon-quinn", { json: { tags_user: ["friend", "tech-friend", "family"] } });
  assert.equal(res.status, 200);
  assert.deepEqual(res.json.person.tags, ["friend", "tech-friend", "family"]);
  assert.match(fs.readFileSync(file, "utf8"), /\ntags_user: \[friend, tech-friend, family\]\n/);
  for (const tag of ["family", "tech-friend"]) {
    const list = (await call("GET", `/api/people?tag=${tag}`)).json;
    assert.deepEqual(list.people.map((p) => p.slug), ["devon-quinn"], tag);
  }
  const s = (await call("GET", "/api/people/stats")).json;
  assert.deepEqual(s.perTag.find((r) => r.tag === "family"), { tag: "family", count: 1 });
  assert.deepEqual(s.perTag.find((r) => r.tag === "tech-friend"), { tag: "tech-friend", count: 1 });
  assert.equal((await call("PATCH", "/api/people/devon-quinn", { json: { tags_user: ["cousin"] } })).status, 400);
});

test("roles: PATCH writes them, they show as chips, filter /people, board by role and chart on stats", async (t) => {
  const { call } = await startApp(t);
  const file = path.join(peopleDir, "devon-quinn.md");
  const before = fs.readFileSync(file, "utf8");
  t.after(() => fs.writeFileSync(file, before));
  const res = await call("PATCH", "/api/people/devon-quinn", { json: { roles: ["engineer", "founder"] } });
  assert.equal(res.status, 200);
  assert.deepEqual(res.json.person.roles, ["engineer", "founder"]);
  assert.deepEqual(res.json.person.tags, ["coworker", "ship-lead"], "tags untouched");
  let after = fs.readFileSync(file, "utf8");
  assert.match(after, /\nroles: \[engineer, founder\]\n/);
  assert.match(after, /\ntags: \[coworker, ship-lead\]\n/);
  for (const body of [{ roles: ["ninja"] }, { roles: "engineer" }, { roles: ["friend"] }]) {
    assert.equal((await call("PATCH", "/api/people/devon-quinn", { json: body })).status, 400, JSON.stringify(body));
  }

  const list = (await call("GET", "/api/people?role=founder")).json;
  assert.deepEqual(list.people.map((p) => p.slug), ["devon-quinn"]);
  assert.deepEqual((await call("GET", "/api/people?role=none")).json.people.map((p) => p.slug), ["avery-stone", "blake-rivers"]);

  const table = (await call("GET", "/people")).text;
  assert.match(table, /data-role="engineer"/);
  assert.match(table, /<option value="sales-gtm"/);
  const filtered = (await call("GET", "/people?role=founder")).text;
  assert.match(filtered, /href="\/people\/devon-quinn"/);
  assert.ok(!filtered.includes("Avery Stone</a>"));
  const board = (await call("GET", "/people?view=kanban&group=role")).text;
  assert.match(board, /data-column="founder"/);
  assert.match(board, /data-column="none"/);
  assert.ok(!board.includes('data-column="friend"'), "the role board has no tag columns");
  assert.match(board, /name="group" value="role"/);
  assert.match((await call("GET", "/people/devon-quinn")).text, /data-role="founder"/);
  const statsHtml = (await call("GET", "/people/stats")).text;
  assert.ok(statsHtml.includes("People per role"));
  assert.match(statsHtml, /href="\/people\?role=founder"/);
  const s = (await call("GET", "/api/people/stats")).json;
  assert.deepEqual(s.perRole.find((r) => r.role === "founder"), { role: "founder", count: 1 });

  // The person form round-trips roles; unticking every role removes the key.
  let form = await call("POST", "/people/devon-quinn", { form: [["tags_mode", "classifier"], ["roles", "designer"], ["roles", "student"], ["cadence", ""]] });
  assert.equal(form.status, 303);
  after = fs.readFileSync(file, "utf8");
  assert.match(after, /\nroles: \[designer, student\]\n/);
  form = await call("POST", "/people/devon-quinn", { form: [["tags_mode", "classifier"], ["cadence", ""]] });
  assert.equal(form.status, 303);
  assert.ok(!fs.readFileSync(file, "utf8").includes("roles:"));
  assert.equal((await call("POST", "/people/devon-quinn", { form: [["roles", "ninja"]] })).status, 400);
});

test("POST /people/:slug form edits tags_user (including romantic), cadence and close, then redirects back", async (t) => {
  const { call } = await startApp(t);
  const file = path.join(peopleDir, "devon-quinn.md");
  const before = fs.readFileSync(file, "utf8");
  const res = await call("POST", "/people/devon-quinn", { form: [["tags_user", "coworker"], ["tags_user", "romantic"], ["cadence", "quarterly"], ["close", "on"]] });
  assert.equal(res.status, 303);
  assert.equal(res.headers.get("location"), "/people/devon-quinn?saved=1");
  let after = fs.readFileSync(file, "utf8");
  assert.match(after, /\ntags_user: \[coworker, romantic\]\n/);
  assert.match(after, /\ncadence: quarterly\n/);
  assert.match(after, /\nclose: true\n/);
  assert.match(after, /\nship_lead: \{offering: fleet, fit: 0.7, stage: qualified\}\n/);
  // Reset to classifier tags, clear cadence, untick close.
  await call("POST", "/people/devon-quinn", { form: [["tags_mode", "classifier"], ["cadence", ""]] });
  after = fs.readFileSync(file, "utf8");
  assert.ok(!after.includes("tags_user"));
  assert.ok(!after.includes("cadence:"));
  assert.match(after, /\nclose: false\n/);
  assert.equal((await call("POST", "/people/devon-quinn", { form: [["cadence", "hourly"]] })).status, 400);
  fs.writeFileSync(file, before);
});

test("GET /api/people/stats and /people/stats: histogram, per tag, per tier weekly, top 20, drifting, channel mix", async (t) => {
  const { call } = await startApp(t);
  const s = (await call("GET", "/api/people/stats")).json;
  assert.equal(s.total, 3);
  assert.equal(s.histogram.length, 10);
  assert.equal(s.histogram[8].count, 1); // 82 → 80–89
  assert.equal(s.histogram[3].count, 1); // 35 → 30–39
  assert.deepEqual(s.perTag.find((r) => r.tag === "friend"), { tag: "friend", count: 1 });
  assert.ok(!s.perTag.some((r) => r.tag === "romantic"));
  assert.deepEqual(s.top.map((p) => p.slug), ["avery-stone", "blake-rivers"]);
  assert.deepEqual(s.drifting.map((p) => p.slug), ["blake-rivers"]);
  assert.equal(s.weeklyByTier.weeks.length, 26);
  assert.ok(s.weeklyByTier.tiers.includes("strong"));
  const strongTotal = s.weeklyByTier.weeks.reduce((n, w) => n + (w.counts.strong || 0), 0);
  assert.equal(strongTotal, 5);
  assert.deepEqual(Object.fromEntries(s.channelMix.map((c) => [c.channel, c.count])), { imessage: 3, gmail: 2, whatsapp: 1 });
  const html = (await call("GET", "/people/stats")).text;
  assert.match(html, /<svg[^>]*role="img"/);
  for (const title of ["Strength distribution", "People per tag", "Messages per week by tier", "Top 20 by strength", "Drifting", "Channel mix"]) {
    assert.ok(html.includes(title), title);
  }
  assert.match(html, /romantic/); // owner view shows it in People per tag
});

test("the People pages tolerate a missing message_index table and an empty wiki", async (t) => {
  const emptyDir = fs.mkdtempSync(path.join(tmpRoot, "wpe-"));
  const emptyDb = path.join(emptyDir, "data.db");
  initDb(emptyDb);
  const readDb = new ReadDb(emptyDb);
  t.after(() => {
    readDb.close();
    fs.rmSync(emptyDir, { recursive: true, force: true });
  });
  const { call } = await startApp(t, { readDb: () => readDb });
  const detail = await call("GET", "/api/people/avery-stone");
  assert.equal(detail.status, 200);
  assert.equal(detail.json.timeline.weeks.reduce((s, w) => s + w.total, 0), 0);
  assert.equal((await call("GET", "/people/stats")).status, 200);
  const { call: callEmpty } = await startApp(t, { readDb: () => readDb, wikiDir: () => path.join(emptyDir, "nowiki") });
  assert.deepEqual((await callEmpty("GET", "/api/people")).json.people, []);
  assert.equal((await callEmpty("GET", "/people")).status, 200);
});

test("GET /api/people/events streams people_changed when a person page changes", async (t) => {
  const { base } = await startApp(t);
  const ac = new AbortController();
  t.after(() => ac.abort());
  const res = await fetch(base + "/api/people/events", { headers: { authorization: "Bearer synthetic-people-key" }, signal: ac.signal });
  assert.equal(res.status, 200);
  assert.match(res.headers.get("content-type"), /text\/event-stream/);
  const reader = res.body.getReader();
  const dec = new TextDecoder();
  let buf = "";
  const until = async (re) => {
    const deadline = Date.now() + 3000;
    while (!re.test(buf)) {
      if (Date.now() > deadline) throw new Error(`timed out waiting for ${re}: ${buf}`);
      const { value, done } = await reader.read();
      if (done) break;
      buf += dec.decode(value);
    }
  };
  await until(/: connected/);
  await new Promise((r) => setTimeout(r, 80));
  writePage("erin-park", ["kind: person", "key: erin-park"]);
  t.after(() => fs.rmSync(path.join(peopleDir, "erin-park.md"), { force: true }));
  await until(/event: people_changed/);
  assert.ok(!/romantic/.test(buf));
});
