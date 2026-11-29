#!/usr/bin/env node
// #2846 — Headless width check for the Jarvis Dashboard three-pane layout.
//
// Serves the app shell from a seeded temp database, loads it in headless
// Chrome inside an iframe of each width (Chrome will not lay a window out
// narrower than ~500 px, so a wider window hosts the iframe), and asserts:
//   - no horizontal overflow: scrollWidth <= innerWidth at every width;
//   - the chat column is at least 480 px wide from 768 px up;
//   - the composer is not covered: elementFromPoint at the textbox centre
//     returns the textbox (except when the drawer was deliberately opened);
//   - between 768 and 1199 px the approvals rail is an overlay drawer: closed
//     on load (even if it was left open at a desktop width), and when opened
//     it covers the chat behind a backdrop instead of squeezing it.
//
// Usage: npm run build && node scripts/web-layout-check.js [--shots DIR] [--chrome PATH]
// Exits 1 when any check fails.

const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const root = path.join(__dirname, "..");
const args = process.argv.slice(2);
const flag = (name) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : "";
};
const shotsDir = flag("--shots");
const chrome = flag("--chrome") || process.env.CHROME_BIN || [
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
  "/usr/bin/chromium-browser",
].find((p) => fs.existsSync(p));
if (!chrome) {
  console.error("No Chrome found; pass --chrome PATH or set CHROME_BIN.");
  process.exit(2);
}

const WIDTHS = [320, 390, 768, 820, 1024, 1180, 1199, 1200, 1440, 1920];
const SHOT_WIDTHS = new Set([390, 820, 1024, 1180, 1440]);
const HEIGHT = 900;

const express = require("express");
const Database = require("better-sqlite3");
const { initDb, getDb } = require(path.join(root, "dist/db"));
const { ReadDb } = require(path.join(root, "dist/web/readDb"));
const { createFragmentRoutes } = require(path.join(root, "dist/web/fragments"));

function seed(dbPath) {
  initDb(dbPath);
  const db = getDb();
  const now = Date.now();
  const email = db.prepare("INSERT INTO emails(messageId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?)");
  const action = db.prepare(
    `INSERT INTO actions(id,messageId,fromEmail,recipientEmail,subject,draftBody,status,createdAt,updatedAt)
     VALUES (?,?,?,?,?,?,?,?,?)`,
  );
  email.run("m1", "Riley <riley@example.com>", "Renewal terms", now, "gmail", "dm");
  email.run("m2", "casey#1234", "Lunch Friday?", now, "discord", "dm");
  action.run("a1", "m1", "Riley <riley@example.com>", "riley@vendor.example", "Re: Renewal terms",
    "Hi Riley,\nWe can accept the price if priority support stays in the renewal.", "pending", now - 6e4, now - 6e4);
  action.run("a2", "m2", "casey#1234", null, "Lunch Friday?", "Friday works, see you at noon.", "pending", now, now);

  const w = new Database(dbPath);
  w.exec(`
    CREATE TABLE IF NOT EXISTS web_threads(id TEXT PRIMARY KEY, title TEXT NOT NULL,
      title_set INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
      updated_at INTEGER NOT NULL, changed_at INTEGER NOT NULL,
      pinned INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS web_chat_messages(seq INTEGER PRIMARY KEY AUTOINCREMENT,
      thread_id TEXT NOT NULL, turn_id TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
      created_at INTEGER NOT NULL, UNIQUE(turn_id, role));
    CREATE TABLE IF NOT EXISTS web_turns(turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, text_sha256 TEXT NOT NULL,
      status TEXT NOT NULL, error_code TEXT NULL, error TEXT NULL, created_at INTEGER NOT NULL,
      updated_at INTEGER NOT NULL, finished_at INTEGER NULL);`);
  const thread = w.prepare("INSERT INTO web_threads(id,title,created_at,updated_at,changed_at) VALUES (?,?,?,?,?)");
  thread.run("t1", "Weekly planning with a fairly long thread title", now, now, now);
  thread.run("t2", "Travel checklist", now - 9e7, now - 9e7, now - 9e7);
  const turn = w.prepare("INSERT INTO web_turns(turn_id,thread_id,text_sha256,status,created_at,updated_at) VALUES (?,'t1','x','done',?,?)");
  const msg = w.prepare("INSERT INTO web_chat_messages(thread_id,turn_id,role,text,created_at) VALUES ('t1',?,?,?,?)");
  const rows = [
    ["What is on my plate this week?", "You have **three** reviews and a renewal call. Want me to file a GitHub issue for the flaky deploy check so it does not get lost?"],
    ["Show me the failing command", "```\nnpm run build && node scripts/web-layout-check.js --shots ./shots/2846 --chrome /usr/bin/chromium\n```\nSee https://example.com/a/really/long/path/that/should/wrap/instead/of/overflowing/the/chat/column/at/all"],
  ];
  rows.forEach(([owner, jarvis], i) => {
    const id = `0193a000-0000-7000-8000-${String(i + 1).padStart(12, "0")}`;
    turn.run(id, now + i, now + i);
    msg.run(id, "owner", owner, now + i);
    msg.run(id, "jarvis", jarvis, now + i);
  });
  w.close();
}

// The harness page: one iframe of the given width, then measurements as JSON.
function harness(width, src) {
  return `<!DOCTYPE html><html><head><meta charset="utf-8"><style>
  html,body{margin:0;background:#888}iframe{display:block;border:0;width:${width}px;height:${HEIGHT}px;background:#fff}
  </style></head><body><iframe id="f" src="${src}"></iframe><pre id="result">pending</pre><script>
  const f = document.getElementById("f");
  // Poll rather than wait for the iframe load event, which can fire before this runs.
  const wait = setInterval(() => {
    const d = f.contentDocument;
    if (!d || d.readyState !== "complete" || !d.querySelector(".j-main") || !f.contentWindow.jarvis) return;
    clearInterval(wait);
    setTimeout(measure, 300);
  }, 50);
  function measure() {
    const w = f.contentWindow, d = f.contentDocument;
    const box = (sel) => { const el = d.querySelector(sel); if (!el) return null;
      const r = el.getBoundingClientRect(), cs = w.getComputedStyle(el);
      return { left: r.left, right: r.right, width: r.width, position: cs.position,
        visible: cs.display !== "none" && cs.visibility !== "hidden" && r.width > 0 }; };
    document.getElementById("result").textContent = JSON.stringify({
      innerWidth: w.innerWidth,
      scrollWidth: Math.max(d.documentElement.scrollWidth, d.body.scrollWidth),
      main: box(".j-main"), sidebar: box(".j-sidebar"), rail: box(".j-rail"), backdrop: box(".j-rail-backdrop"),
      composerHit: (() => { const ta = d.querySelector("#composer textarea"); if (!ta) return "missing";
        const r = ta.getBoundingClientRect(), hit = d.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
        return hit === ta ? "textarea" : hit ? (hit.closest(".j-card") ? "j-card" : hit.className || hit.tagName) : "none"; })(),
      toggleBadge: (d.querySelector("#thread-header .j-rail-toggle .j-badge") || {}).textContent || "",
    });
  }
  </script></body></html>`;
}

function check(width, state, m) {
  const fails = [];
  if (m.scrollWidth > m.innerWidth) fails.push(`horizontal overflow: scrollWidth ${m.scrollWidth} > innerWidth ${m.innerWidth}`);
  if (width >= 768) {
    if (!m.main || m.main.width < 480) fails.push(`chat column ${m.main && m.main.width}px < 480px`);
    if (m.sidebar && m.main && m.sidebar.right > m.main.left + 0.5) fails.push("sidebar overlaps the chat column");
    if (m.toggleBadge.trim() !== "2") fails.push(`toggle badge shows "${m.toggleBadge}", want "2"`);
  }
  // The composer must be clickable unless the drawer (or the phone approvals
  // pane) was deliberately opened over it.
  const covered = state === "open" && width < 1200;
  if (!covered && m.composerHit !== "textarea") fails.push(`composer is covered: elementFromPoint at the textbox hits ${m.composerHit}`);
  if (width >= 768 && width < 1200) {
    if (state !== "open" && m.rail.visible) fails.push(`rail drawer is open on load (${state})`);
    if (state === "open") {
      if (!m.rail.visible || m.rail.position !== "fixed") fails.push("rail does not open as a fixed overlay drawer");
      if (!m.backdrop || !m.backdrop.visible) fails.push("drawer has no backdrop");
    }
  }
  if (width >= 1200) {
    if (!m.rail.visible || m.rail.position === "fixed") fails.push("rail should sit inline at desktop widths");
    if (m.main && m.rail && m.main.right > m.rail.left + 0.5) fails.push("chat column runs under the rail");
  }
  return fails;
}

// Minimal Chrome DevTools Protocol client over Node's built-in WebSocket.
function withTimeout(promise, ms, what) {
  let timer;
  return Promise.race([promise, new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(`timed out: ${what}`)), ms); })])
    .finally(() => clearTimeout(timer));
}

async function launchChrome(profile) {
  const { spawn } = require("node:child_process");
  const proc = spawn(chrome, ["--headless=new", "--disable-gpu", "--no-first-run", "--hide-scrollbars",
    "--remote-debugging-port=0", `--user-data-dir=${profile}`, "--window-size=2000,1100", "about:blank"],
  { stdio: ["ignore", "ignore", "pipe"] });
  const wsUrl = await new Promise((resolve, reject) => {
    let buf = "";
    proc.stderr.on("data", (c) => {
      buf += c;
      const m = buf.match(/DevTools listening on (ws:\/\/\S+)/);
      if (m) resolve(m[1]);
    });
    proc.once("exit", () => reject(new Error("Chrome exited before DevTools was ready")));
  });
  const ws = new WebSocket(wsUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  let id = 0;
  const pending = new Map();
  const listeners = [];
  ws.onmessage = (e) => {
    const msg = JSON.parse(e.data);
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      msg.error ? reject(new Error(msg.error.message)) : resolve(msg.result);
    } else listeners.forEach((fn) => fn(msg));
  };
  const send = (method, params = {}, sessionId) => withTimeout(new Promise((resolve, reject) => {
    pending.set(++id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params, sessionId }));
  }), 10000, method);
  const { targetId } = await send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
  const page = (method, params) => send(method, params, sessionId);
  await page("Page.enable");
  await page("Runtime.enable");
  return {
    page,
    async goto(url) {
      const loaded = new Promise((r) => listeners.push(function on(msg) {
        if (msg.sessionId === sessionId && msg.method === "Page.loadEventFired") { listeners.splice(listeners.indexOf(on), 1); r(); }
      }));
      await page("Page.navigate", { url });
      await withTimeout(loaded, 10000, `load ${url}`);
    },
    async evaluate(expr) {
      const r = await page("Runtime.evaluate", { expression: expr, awaitPromise: true, returnByValue: true });
      if (r.exceptionDetails) throw new Error(r.exceptionDetails.text);
      return r.result.value;
    },
    close() {
      ws.close();
      const exited = new Promise((r) => proc.once("exit", r));
      proc.kill();
      return exited;
    },
  };
}

async function main() {
  const tmp = fs.mkdtempSync(path.join(os.platform() === "darwin" ? "/tmp" : os.tmpdir(), "wlc-"));
  seed(path.join(tmp, "data.db"));
  const readDb = new ReadDb(path.join(tmp, "data.db"));
  const app = express();
  app.set("view engine", "ejs");
  app.set("views", path.join(root, "views"));
  app.use(express.static(path.join(root, "public")));
  // Keep the SSE stream open and quiet so the page does not reload itself, and
  // end the streams between loads so they do not use up Chrome's connections.
  const streams = new Set();
  app.get("/api/web/events", (req, res) => {
    res.set("content-type", "text/event-stream");
    res.flushHeaders();
    streams.add(res);
    req.on("close", () => streams.delete(res));
  });
  app.get("/__layout", (req, res) => res.type("html").send(harness(Number(req.query.w), String(req.query.src))));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  const base = `http://127.0.0.1:${server.address().port}`;
  const browser = await launchChrome(path.join(tmp, "chrome"));

  let failed = 0;
  try {
    // default: first visit. stored: the rail was left open at a desktop width
    // (saved in localStorage). open: the /?pane=approvals deep link.
    for (const state of ["default", "stored", "open"]) {
      const src = state === "open" ? "/?thread=t1&pane=approvals" : "/?thread=t1";
      for (const width of WIDTHS) {
        await browser.goto("about:blank");
        streams.forEach((res) => res.destroy());
        // Each load starts clean: the rail preference lives in localStorage.
        await browser.page("Storage.clearDataForOrigin", { origin: base, storageTypes: "local_storage" });
        if (state === "stored") {
          await browser.goto(`${base}/manifest.json`);
          await browser.evaluate(`localStorage.setItem("jarvis.rail", "open")`);
        }
        await browser.page("Emulation.setDeviceMetricsOverride", { width: Math.max(width, 600), height: HEIGHT, deviceScaleFactor: 1, mobile: false });
        await browser.goto(`${base}/__layout?w=${width}&src=${encodeURIComponent(src)}`);
        const raw = await browser.evaluate(`new Promise((resolve) => { const t = setInterval(() => {
          const r = document.getElementById("result").textContent; if (r !== "pending") { clearInterval(t); resolve(r); } }, 50); })`);
        const m = JSON.parse(raw);
        const fails = check(width, state, m);
        const chat = m.main ? Math.round(m.main.width) : 0;
        console.log(`${fails.length ? "FAIL" : "ok  "} ${String(width).padStart(4)}px ${state.padEnd(7)} chat=${chat}px scroll=${m.scrollWidth}/${m.innerWidth} rail=${m.rail.visible ? m.rail.position : "hidden"} composer=${m.composerHit}${fails.length ? " — " + fails.join("; ") : ""}`);
        failed += fails.length ? 1 : 0;
        if (shotsDir && SHOT_WIDTHS.has(width)) {
          fs.mkdirSync(shotsDir, { recursive: true });
          const { data } = await browser.page("Page.captureScreenshot", { format: "png", clip: { x: 0, y: 0, width, height: HEIGHT, scale: 1 } });
          fs.writeFileSync(path.resolve(shotsDir, `${width}-${state}.png`), Buffer.from(data, "base64"));
        }
      }
    }
    // Drawer interactions at 1024 px: the header toggle opens it, Esc and the backdrop close it.
    await browser.goto("about:blank");
    streams.forEach((res) => res.destroy());
    await browser.page("Storage.clearDataForOrigin", { origin: base, storageTypes: "local_storage" });
    await browser.page("Emulation.setDeviceMetricsOverride", { width: 1024, height: HEIGHT, deviceScaleFactor: 1, mobile: false });
    await browser.goto(`${base}/__layout?w=1024&src=${encodeURIComponent("/?thread=t1")}`);
    const steps = await browser.evaluate(`new Promise((resolve) => { const t = setInterval(() => {
      if (document.getElementById("result").textContent === "pending") return;
      clearInterval(t);
      const w = document.getElementById("f").contentWindow, d = w.document;
      const open = () => w.getComputedStyle(d.querySelector(".j-rail")).display !== "none";
      const toggle = d.querySelector("#thread-header .j-rail-toggle");
      const out = [];
      toggle.click();
      out.push(["toggle opens", open() && toggle.getAttribute("aria-expanded") === "true"]);
      out.push(["focus moves into the drawer", d.activeElement === d.querySelector(".j-rail .j-rail-toggle")]);
      d.dispatchEvent(new w.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      out.push(["Esc closes", !open() && toggle.getAttribute("aria-expanded") === "false"]);
      out.push(["focus returns to the toggle", d.activeElement === toggle]);
      toggle.click();
      d.querySelector(".j-rail-backdrop").click();
      out.push(["backdrop closes", !open()]);
      const ta = d.querySelector("#composer textarea"), r = ta.getBoundingClientRect();
      out.push(["composer is clickable after closing", d.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2) === ta]);
      out.push(["closing at drawer widths is not saved", w.localStorage.getItem("jarvis.rail") === null]);
      resolve(out);
    }, 50); })`);
    for (const [name, pass] of steps) {
      console.log(`${pass ? "ok  " : "FAIL"} 1024px drawer: ${name}`);
      failed += pass ? 0 : 1;
    }
  } finally {
    await browser.close();
    server.close();
    readDb.close();
    fs.rmSync(tmp, { recursive: true, force: true });
  }
  console.log(failed ? `${failed} width check(s) failed` : "all width checks passed");
  process.exit(failed ? 1 : 0);
}

main().catch((err) => { console.error(err); process.exit(1); });
