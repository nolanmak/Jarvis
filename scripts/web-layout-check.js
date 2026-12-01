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
//   - #3107 the conversation drawer (opened by its deep link, answered by a
//     fake daemon socket) is a full-screen sheet below 768 px and a
//     full-height drawer at the right edge above, with no horizontal
//     overflow and Approve on screen; Esc closes it and focus returns to the
//     card's View conversation button.
//
// Usage: npm run build && node scripts/web-layout-check.js [--shots DIR] [--chrome PATH]
// Exits 1 when any check fails.

const fs = require("node:fs");
const net = require("node:net");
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
const { createReplayRoutes } = require(path.join(root, "dist/web/replay"));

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

// #3107 — a fake daemon on the web socket that answers conversation.read,
// so the drawer renders a realistic conversation.
function fakeDaemon(socketPath, dbPath) {
  const now = Date.now();
  const msg = (id, body, fromMe, ago, trigger = false) => ({
    message_id: id, sender: fromMe ? "owner@example.com" : "Riley <riley@example.com>", body,
    timestamp_ms: now - ago, from_me: fromMe, is_trigger: trigger });
  const conversation = (actionId) => ({
    action_id: actionId, status: "pending", platform: "gmail", counterpart: "Riley <riley@example.com>",
    subject: "Re: Renewal terms for the next contract year, with a subject long enough to wrap", compose: false,
    has_more: true, next_before: now - 9e6, partial: true, reason: "Gmail didn't answer; showing what Jarvis has stored",
    source: "stored", open_link: "https://mail.example.com/thread/1",
    draft_body: "Hi Riley,\nWe can accept the price if priority support stays in the renewal.",
    original_body: null,
    messages: [
      msg("m1", "Hi, checking in on the renewal. Can we talk numbers this week?", false, 8e6),
      msg("m2", "Sure. Send over the terms and I will take a look.", true, 7e6),
      msg("m3", "Terms attached. Details: https://example.com/a/really/long/path/that/should/wrap/instead/of/overflowing/the/drawer/at/all", false, 6e6, true),
    ],
  });
  const server = net.createServer((conn) => {
    let buf = "";
    conn.on("data", (chunk) => {
      buf += chunk;
      const nl = buf.indexOf("\n");
      if (nl < 0) return;
      const req = JSON.parse(buf.slice(0, nl));
      let res = { ok: false, code: "bad_request", error: "not in the layout check" };
      if (req.op === "conversation.read") res = { ok: true, conversation: conversation(req.action_id) };
      if (req.op === "action.resolve" && req.verb === "approve") {
        // Sent: the card leaves the rail on its next render.
        const w = new Database(dbPath);
        w.prepare("UPDATE actions SET status = 'sent' WHERE id = ?").run(req.action_id);
        w.close();
        res = { ok: true, outcome: { kind: "approved", summary: "Sent to riley@vendor.example" } };
      }
      conn.end(JSON.stringify(res) + "\n");
    });
    conn.on("error", () => {});
  });
  return new Promise((resolve) => server.listen(socketPath, () => {
    fs.chmodSync(socketPath, 0o600);
    resolve(server);
  }));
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
  const socketPath = path.join(tmp, "web.sock");
  const daemon = await fakeDaemon(socketPath, path.join(tmp, "data.db"));
  process.env.AUGMENTAGENT_WEB_SOCKET = socketPath;
  const readDb = new ReadDb(path.join(tmp, "data.db"));
  const app = express();
  app.set("view engine", "ejs");
  app.set("views", path.join(root, "views"));
  app.use(express.urlencoded({ extended: true }));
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
  // The log loads each turn's replay slot; unmounted, its 404 fills the toast
  // over the composer.
  app.use(createReplayRoutes());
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
    // #3107 — the conversation drawer, opened by its deep link.
    for (const width of [320, 390, 768, 1024, 1440]) {
      await browser.goto("about:blank");
      streams.forEach((res) => res.destroy());
      await browser.page("Storage.clearDataForOrigin", { origin: base, storageTypes: "local_storage" });
      await browser.page("Emulation.setDeviceMetricsOverride", { width: Math.max(width, 600), height: HEIGHT, deviceScaleFactor: 1, mobile: false });
      const src = "/web?thread=t1&pane=approvals&action=a1&view=conversation";
      await browser.goto(`${base}/__layout?w=${width}&src=${encodeURIComponent(src)}`);
      const frame = `const w = document.getElementById("f").contentWindow, d = w.document, dlg = d.getElementById("conversation-drawer");`;
      // Wait for the drawer's content (the pending reply) to load and settle.
      await browser.evaluate(`new Promise((resolve) => { const t = setInterval(() => {
        if (document.getElementById("result").textContent === "pending") return;
        ${frame}
        if (!dlg || !d.querySelector("#conversation-panel .j-convo-reply")) return;
        clearInterval(t);
        setTimeout(resolve, 300);
      }, 50); })`);
      if (shotsDir) {
        fs.mkdirSync(shotsDir, { recursive: true });
        const { data } = await browser.page("Page.captureScreenshot", { format: "png", clip: { x: 0, y: 0, width, height: HEIGHT, scale: 1 } });
        fs.writeFileSync(path.resolve(shotsDir, `${width}-conversation.png`), Buffer.from(data, "base64"));
      }
      const raw = await browser.evaluate(`(() => { ${frame}
        const r = dlg.getBoundingClientRect();
        const approve = dlg.querySelector('.j-convo-reply button[value="approve"]').getBoundingClientRect();
        const body = dlg.querySelector(".j-convo-body");
        return JSON.stringify({ innerWidth: w.innerWidth, innerHeight: w.innerHeight, open: dlg.open,
          left: r.left, right: r.right, top: r.top, bottom: r.bottom, width: r.width,
          overflow: Math.max(dlg.scrollWidth - dlg.clientWidth, body.scrollWidth - body.clientWidth),
          pageScroll: Math.max(d.documentElement.scrollWidth, d.body.scrollWidth),
          approveBottom: approve.bottom, approveRight: approve.right,
          messages: dlg.querySelectorAll(".j-msgc").length, trigger: !!dlg.querySelector(".j-msgc.is-trigger"),
          mine: !!dlg.querySelector(".j-msgc.is-me") }); })()`);
      // A real (trusted) Esc key, which is what closes a modal dialog.
      for (const type of ["keyDown", "keyUp"]) {
        await browser.page("Input.dispatchKeyEvent", { type, key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
      }
      const after = JSON.parse(await browser.evaluate(`new Promise((resolve) => setTimeout(() => { ${frame}
        const btn = d.querySelector('[data-action="view-conversation"][data-conversation-id="a1"]');
        resolve(JSON.stringify({ closed: !dlg.open, focusBack: d.activeElement === btn,
          urlCleared: !/view=conversation/.test(w.location.search) }));
      }, 100))`));
      const m = { ...JSON.parse(raw), ...after };
      const fails = [];
      if (!m.open) fails.push("drawer did not open from the deep link");
      if (m.pageScroll > m.innerWidth) fails.push(`page overflows: ${m.pageScroll} > ${m.innerWidth}`);
      if (m.overflow > 0) fails.push(`drawer content overflows sideways by ${m.overflow}px`);
      if (Math.abs(m.right - m.innerWidth) > 0.5 || m.top > 0.5 || Math.abs(m.bottom - m.innerHeight) > 0.5) fails.push("drawer is not full height at the right edge");
      if (width < 768 && (m.left > 0.5 || Math.abs(m.width - m.innerWidth) > 0.5)) fails.push(`phone sheet is not full screen (${m.width}px)`);
      if (width >= 768 && m.width >= m.innerWidth) fails.push("drawer covers the whole screen at a tablet/desktop width");
      if (m.approveBottom > m.innerHeight || m.approveRight > m.innerWidth) fails.push("Approve is off screen");
      if (m.messages !== 3 || !m.trigger || !m.mine) fails.push("messages, trigger or owner's message missing");
      if (!m.closed) fails.push("Esc does not close the drawer");
      if (!m.focusBack) fails.push("focus does not return to the card's button");
      if (!m.urlCleared) fails.push("the deep link stays in the URL after closing");
      console.log(`${fails.length ? "FAIL" : "ok  "} ${String(width).padStart(4)}px drawer width=${Math.round(m.width)}px${fails.length ? " — " + fails.join("; ") : ""}`);
      failed += fails.length ? 1 : 0;
    }
    // #3107 — Approve from inside the drawer sends, closes it, and the card leaves the rail.
    await browser.goto("about:blank");
    streams.forEach((res) => res.destroy());
    await browser.page("Emulation.setDeviceMetricsOverride", { width: 1440, height: HEIGHT, deviceScaleFactor: 1, mobile: false });
    await browser.goto(`${base}/__layout?w=1440&src=${encodeURIComponent("/?thread=t1")}`);
    const approved = await browser.evaluate(`new Promise((resolve, reject) => {
      const fail = setTimeout(() => reject(new Error("approve flow timed out")), 8000);
      const t = setInterval(() => {
        if (document.getElementById("result").textContent === "pending") return;
        clearInterval(t);
        const w = document.getElementById("f").contentWindow, d = w.document, dlg = d.getElementById("conversation-drawer");
        const out = [];
        d.querySelector('[data-action="view-conversation"][data-conversation-id="a1"]').click();
        out.push(["the card's button opens the drawer", dlg.open]);
        const ready = setInterval(() => {
          const approve = d.querySelector('#conversation-panel .j-convo-reply button[value="approve"]');
          if (!approve) return;
          clearInterval(ready);
          approve.click();
          const done = setInterval(() => {
            if (dlg.open || d.querySelector(".j-outcome-approved") === null) return;
            clearInterval(done);
            clearTimeout(fail);
            out.push(["Approve closes the drawer", !dlg.open]);
            out.push(["the card leaves the rail", !d.querySelector('#approvals [data-action-id="a1"]')]);
            out.push(["the outcome is shown", /Sent to riley/.test(d.querySelector(".j-outcome-approved").textContent)]);
            resolve(out);
          }, 50);
        }, 50);
      }, 50); })`);
    for (const [name, pass] of approved) {
      console.log(`${pass ? "ok  " : "FAIL"} 1440px conversation: ${name}`);
      failed += pass ? 0 : 1;
    }
  } finally {
    await browser.close();
    server.close();
    daemon.close();
    readDb.close();
    fs.rmSync(tmp, { recursive: true, force: true });
  }
  console.log(failed ? `${failed} width check(s) failed` : "all width checks passed");
  process.exit(failed ? 1 : 0);
}

main().catch((err) => { console.error(err); process.exit(1); });
