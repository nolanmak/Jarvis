// #2818 — Jarvis Dashboard approval cards show a draft's open needs-input
// asks, warn on Approve while any are open, and send the owner's answers as
// the action.resolve verb fill_ask. Fixture data is synthetic.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const { initDb, getDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { createFragmentRoutes } = require("../dist/web/fragments");
const { createWebRoutes } = require("../dist/web/routes");
const { parseNeedsInput, answersFromForm } = require("../dist/web/needsInput.logic");

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "wa-"));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

const ASKS_DRAFT =
  "Happy to help, Riley.\n\n<!--aa:needs-input\nshare_doc|the Q4 board <deck>\nintro|Sam Example\n-->";

{
  const db = getDb();
  const now = Date.now();
  db.prepare("INSERT INTO emails(messageId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?)")
    .run("m-ask", "Riley <riley@example.com>", "Q4 deck", now, "gmail", "dm");
  const action = db.prepare(
    `INSERT INTO actions(id,messageId,fromEmail,recipientEmail,subject,draftBody,status,createdAt,updatedAt)
     VALUES (?,?,?,?,?,?,?,?,?)`,
  );
  action.run("a-ask", "m-ask", "Riley <riley@example.com>", null, "Re: Q4 deck", ASKS_DRAFT, "pending", now, now);
  action.run("a-plain", "m-ask", "Riley <riley@example.com>", null, "Re: Q4 deck", "Sounds good.", "pending", now - 1, now - 1);
}

test("parseNeedsInput mirrors the daemon's split_needs_input", () => {
  assert.deepEqual(parseNeedsInput(ASKS_DRAFT), [
    { kind: "share_doc", text: "the Q4 board <deck>" },
    { kind: "intro", text: "Sam Example" },
  ]);
  assert.deepEqual(parseNeedsInput("No marker here."), []);
  assert.deepEqual(parseNeedsInput(""), []);
  assert.deepEqual(parseNeedsInput(undefined), []);
  // Unterminated fences and malformed or blank lines carry no asks.
  assert.deepEqual(parseNeedsInput("Body\n<!--aa:needs-input\nshare_doc|cut off"), []);
  assert.deepEqual(parseNeedsInput("B\n<!--aa:needs-input\nno pipe\n|no kind\nkind|\n\n-->"), []);
  // Only the last fence counts, and the text may hold further pipes.
  assert.deepEqual(
    parseNeedsInput("<!--aa:needs-input\nold|stale\n-->\nB\n<!--aa:needs-input\n intro | a|b \n-->"),
    [{ kind: "intro", text: "a|b" }],
  );
});

test("answersFromForm reads answer_<n> fields in ask order", () => {
  assert.deepEqual(answersFromForm({ answer_1: "Sam", answer_0: "https://docs.example.com/q4", note: "" }), [
    "https://docs.example.com/q4",
    "Sam",
  ]);
  assert.deepEqual(answersFromForm({ answer_0: ["x"], answer_1: "y", answer_3: "gap" }), ["", "y"]);
  assert.deepEqual(answersFromForm(undefined), []);
});

async function fakeDaemon(t, reply) {
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "wd-"));
  const socketPath = path.join(sockDir, "web.sock");
  const requests = [];
  const server = net.createServer((conn) => {
    let buf = "";
    conn.on("data", (chunk) => {
      buf += chunk;
      const nl = buf.indexOf("\n");
      if (nl < 0) return;
      const req = JSON.parse(buf.slice(0, nl));
      requests.push(req);
      conn.end(JSON.stringify(reply(req)) + "\n");
    });
  });
  await new Promise((r) => server.listen(socketPath, r));
  fs.chmodSync(socketPath, 0o600);
  process.env.AUGMENTAGENT_WEB_SOCKET = socketPath;
  t.after(() => {
    delete process.env.AUGMENTAGENT_WEB_SOCKET;
    server.close();
    fs.rmSync(sockDir, { recursive: true, force: true });
  });
  return requests;
}

async function startApp(t) {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.use(express.json());
  app.use(express.urlencoded({ extended: true }));
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createWebRoutes({ readDb: () => readDb }));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.close();
    readDb.close();
  });
  const base = `http://127.0.0.1:${server.address().port}`;
  return async (method, url, body, type = "form") => {
    const res = await fetch(base + url, {
      method,
      headers: body ? { "content-type": type === "json" ? "application/json" : "application/x-www-form-urlencoded" } : {},
      body: body ? (type === "json" ? JSON.stringify(body) : new URLSearchParams(body).toString()) : undefined,
    });
    return { status: res.status, headers: res.headers, text: await res.text() };
  };
}

function card(html, id) {
  const start = html.indexOf(`data-action-id="${id}"`);
  const end = html.indexOf("</form>", start);
  return html.slice(start, end);
}

test("a card with open asks lists them, warns on Approve and offers Provide info", async (t) => {
  const call = await startApp(t);
  const html = (await call("GET", "/web/approvals")).text;
  const asks = card(html, "a-ask");
  assert.match(asks, /Needs your input/);
  assert.match(asks, /the Q4 board &lt;deck&gt;/, "ask text is escaped");
  assert.match(asks, /Sam Example/);
  assert.match(asks, /Document link/, "kind is labelled like the Discord card");
  assert.match(asks, /Introduction/);
  assert.match(asks, /class="j-ask-warn"[^>]*>[^<]*2 questions are still open/);
  assert.match(asks, /<input[^>]*name="answer_0"/);
  assert.match(asks, /<input[^>]*name="answer_1"/);
  assert.match(asks, /hx-post="\/web\/approvals\/a-ask\/fill"/);
  assert.match(asks, />Provide info</);
  // The preview still hides the raw marker.
  assert.ok(!asks.includes("aa:needs-input"));
  assert.ok(!asks.includes("share_doc|"));

  const plain = card(html, "a-plain");
  assert.ok(!plain.includes("Needs your input"));
  assert.ok(!plain.includes("j-ask-warn"));
  assert.ok(!plain.includes("/fill"));
});

test("Provide info sends fill_ask with the answers in ask order", async (t) => {
  const requests = await fakeDaemon(t, () => ({
    ok: true,
    outcome: { kind: "revised", summary: "Revised: a new draft is waiting for approval." },
  }));
  const call = await startApp(t);
  const res = await call("POST", "/web/approvals/a-ask/fill", {
    answer_0: "https://docs.example.com/q4",
    answer_1: "",
    note: "",
  });
  assert.equal(res.status, 200);
  assert.match(res.text, /^<div id="approvals"/);
  assert.match(res.text, /j-outcome-revised/);
  assert.deepEqual(requests.at(-1), {
    v: 1,
    op: "action.resolve",
    action_id: "a-ask",
    verb: "fill_ask",
    answers: ["https://docs.example.com/q4", ""],
  });

  const json = await call("POST", "/api/web/approvals/a-ask/fill", { answers: ["", "Sam"] }, "json");
  assert.equal(json.status, 200);
  assert.equal(JSON.parse(json.text).outcome.kind, "revised");
  assert.deepEqual(requests.at(-1).answers, ["", "Sam"]);
});

test("blank or malformed answers are refused before the daemon", async (t) => {
  const requests = await fakeDaemon(t, () => ({ ok: true, outcome: { kind: "revised", summary: "x" } }));
  const call = await startApp(t);
  const blank = await call("POST", "/web/approvals/a-ask/fill", { answer_0: " ", answer_1: "" });
  assert.equal(blank.status, 400);
  assert.equal(blank.headers.get("hx-retarget"), "#j-toast");
  assert.match(blank.text, /Answer at least one question/);
  const bad = await call("POST", "/api/web/approvals/a-ask/fill", { answers: "nope" }, "json");
  assert.equal(bad.status, 400);
  const tooMany = await call("POST", "/api/web/approvals/a-ask/fill", { answers: Array(21).fill("x") }, "json");
  assert.equal(tooMany.status, 400);
  assert.equal(requests.length, 0);
});
