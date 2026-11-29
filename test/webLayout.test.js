// #2846 — Jarvis Dashboard mid-width layout. Between 768 and 1199 px the
// approvals rail is an overlay drawer (closed by default, opened by the header
// toggle, closed by Esc or the backdrop) so the chat column keeps its width.
// scripts/web-layout-check.js measures the real layout in headless Chrome.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const { initDb, getDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { createFragmentRoutes } = require("../dist/web/fragments");

const css = fs.readFileSync(path.join(__dirname, "..", "tailwind.input.css"), "utf8");
const webJs = fs.readFileSync(path.join(__dirname, "..", "public", "web.js"), "utf8");

// The body of the first `@media <query> { ... }` block, braces balanced.
function mediaBlock(query) {
  const start = css.indexOf(`@media ${query}`);
  assert.ok(start >= 0, `missing @media ${query}`);
  let depth = 0;
  for (let i = css.indexOf("{", start); i < css.length; i++) {
    if (css[i] === "{") depth++;
    else if (css[i] === "}" && --depth === 0) return css.slice(css.indexOf("{", start) + 1, i);
  }
  throw new Error("unbalanced media block");
}
// Declarations of the rule whose selector list is exactly `selector`.
function rule(block, selector) {
  const esc = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const m = block.match(new RegExp(`(?:^|[}\\s])${esc}\\s*\\{([^}]*)\\}`));
  assert.ok(m, `missing rule ${selector}`);
  return m[1];
}

test("between 768 and 1199 px the rail is a fixed overlay drawer, closed unless open", () => {
  const mid = mediaBlock("(min-width: 768px) and (max-width: 1199px)");
  const rail = rule(mid, ".j-rail");
  assert.match(rail, /position:\s*fixed/);
  assert.match(rail, /display:\s*none/);
  assert.match(rule(mid, '[data-rail="open"] .j-rail'), /display:\s*flex/);
  assert.match(rule(mid, '[data-rail="open"] .j-rail-backdrop'), /display:\s*block/);
});

test("between 768 and 1199 px the sidebar narrows and the rail leaves the grid", () => {
  const mid = mediaBlock("(min-width: 768px) and (max-width: 1199px)");
  const cols = rule(mid, ".j-app").match(/grid-template-columns:\s*([^;]+);/);
  assert.ok(cols, "mid-width grid columns");
  assert.match(cols[1], /^clamp\(\s*\d+px,\s*[\d.]+vw,\s*280px\s*\)\s+minmax\(0,\s*1fr\)$/);
  // At 768 px the sidebar's minimum leaves at least 480 px for the chat.
  const min = Number(cols[1].match(/clamp\(\s*(\d+)px/)[1]);
  assert.ok(768 - min >= 480, `sidebar minimum ${min}px leaves under 480px of chat`);
});

test("the backdrop is hidden outside the drawer widths", () => {
  assert.match(css, /\.j-rail-backdrop\s*\{[^}]*display:\s*none/);
});

test("web.js closes the drawer on Esc and the backdrop, and keeps the saved rail state to desktop widths", () => {
  assert.match(webJs, /\(min-width: 1200px\)/);
  assert.match(webJs, /e\.key === "Escape"/);
  assert.match(webJs, /case "close-rail":/);
  assert.match(webJs, /aria-expanded/);
});

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "wl-"));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));
{
  const db = getDb();
  const now = Date.now();
  db.prepare("INSERT INTO emails(messageId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?)")
    .run("m1", "Riley <riley@example.com>", "Renewal terms", now, "gmail", "dm");
  db.prepare(`INSERT INTO actions(id,messageId,fromEmail,recipientEmail,subject,draftBody,status,createdAt,updatedAt)
    VALUES (?,?,?,?,?,?,?,?,?)`).run("a1", "m1", "Riley <riley@example.com>", "riley@vendor.example", "Re: Renewal terms", "Sounds good.", "pending", now, now);
}

test("the app shell renders the drawer backdrop and a counted header toggle wired to the rail", async (t) => {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => { server.close(); readDb.close(); });
  const html = await (await fetch(`http://127.0.0.1:${server.address().port}/`)).text();

  assert.match(html, /<aside id="approvals-rail" class="j-pane j-rail"/);
  assert.match(html, /<div class="j-rail-backdrop" data-action="close-rail"[^>]*><\/div>/);
  const header = html.slice(html.indexOf('id="thread-header"'), html.indexOf("</header>", html.indexOf('id="thread-header"')));
  const toggle = header.match(/<button[^>]*data-action="toggle-rail"[^>]*>[\s\S]*?<\/button>/);
  assert.ok(toggle, "header toggle");
  assert.match(toggle[0], /aria-controls="approvals-rail"/);
  assert.match(toggle[0], /aria-expanded="false"/);
  assert.match(toggle[0], /class="j-badge j-toggle-badge"/);
});
