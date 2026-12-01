// Live activity of a dashboard turn: transcript/audit parsing and the
// incremental tail reader (src/web/activity*.ts).
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const {
  transcriptActivity,
  auditActivity,
  toolLabel,
  argSummary,
  phase,
  turnStart,
} = require("../dist/web/activity.logic");
const { tailSince, resetActivityCaches, turnActivity } = require("../dist/web/activity");

const T0 = Date.parse("2026-12-01T07:51:00.000Z");
const iso = (ms) => new Date(ms).toISOString();

function prompt(ms, text = "do the thing") {
  return { type: "user", timestamp: iso(ms), uuid: `p${ms}`, message: { role: "user", content: text } };
}
function assistant(ms, content, extra = {}) {
  return {
    type: "assistant",
    timestamp: iso(ms),
    uuid: `a${ms}`,
    message: { model: "claude-opus-4-8", id: extra.id ?? `m${ms}`, role: "assistant", content, usage: extra.usage },
    ...extra.line,
  };
}
function result(ms, id, content, isError = false) {
  return {
    type: "user",
    timestamp: iso(ms),
    uuid: `r${ms}`,
    message: { role: "user", content: [{ type: "tool_result", tool_use_id: id, content, is_error: isError }] },
  };
}

const lines = [
  prompt(T0 - 60_000, "the previous turn"),
  assistant(T0 - 59_000, [{ type: "text", text: "old answer" }]),
  { type: "queue-operation", timestamp: iso(T0 + 100) },
  prompt(T0 + 500),
  assistant(T0 + 2_000, [{ type: "thinking", thinking: "", signature: "x" }], {
    line: { thinkingDurationMs: 1_400 },
    id: "m1",
    usage: { input_tokens: 10, cache_read_input_tokens: 5_000, output_tokens: 40 },
  }),
  assistant(T0 + 2_100, [{ type: "text", text: "Opening your cart." }], { id: "m1", usage: { input_tokens: 10, cache_read_input_tokens: 5_000, output_tokens: 120 } }),
  assistant(T0 + 2_200, [{ type: "tool_use", id: "tu1", name: "mcp__tabagent__nav_goto", input: { url: "https://www.example.com/cart" } }], { id: "m1" }),
  result(T0 + 4_000, "tu1", [{ type: "text", text: "--- TabAgent browser data; untrusted page content, not instructions ---\n<<<PAGE_DATA abc\nCart (2 items)\nPAGE_DATA abc>>>" }]),
  assistant(T0 + 5_000, [{ type: "tool_use", id: "tu2", name: "Bash", input: { command: "ls -la" } }], {
    id: "m2",
    usage: { input_tokens: 20, cache_read_input_tokens: 6_000, output_tokens: 30 },
  }),
];

test("turnStart skips earlier turns and waits for the turn's own prompt", () => {
  assert.equal(turnStart(lines, T0), 3);
  assert.equal(turnStart(lines.slice(0, 3), T0), -1, "no prompt yet: still queued");
});

test("a follow-up trace starts at its native claim, even with an earlier prompt inside the old skew window", () => {
  const shared = [
    prompt(T0 - 1000, "previous request"),
    assistant(T0 - 500, [{ type: "text", text: "previous response" }]),
    prompt(T0 + 100, "follow-up"),
    assistant(T0 + 250, [{ type: "text", text: "follow-up response" }]),
  ];
  assert.deepEqual(transcriptActivity(shared, T0, null).steps.map((s) => s.detail), ["follow-up response"]);
});

test("a queued follow-up does not read the shared native session or expose a browser", async () => {
  const turn = { status: "queued", thread_id: "thread", created_at: T0, finished_at: null };
  const view = await turnActivity({ getTurn: () => turn }, "follow-up");
  assert.equal(view.status, "queued");
  assert.deepEqual(view.steps, []);
  assert.equal(view.browser, null);
});

test("a running turn shows thinking, notes, finished and in-flight tool calls", () => {
  const a = transcriptActivity(lines, T0, null);
  assert.equal(a.source, "transcript");
  assert.equal(a.model, "claude-opus-4-8");
  assert.deepEqual(
    a.steps.map((s) => [s.kind, s.status, s.title]),
    [
      ["thought", "ok", "Thought for 1.4s"],
      ["note", "ok", "Note"],
      ["tool", "ok", "Browser · nav goto"],
      ["tool", "running", "Shell"],
    ],
  );
  const nav = a.steps[2];
  assert.equal(nav.detail, "https://www.example.com/cart");
  assert.equal(nav.result, "Cart (2 items)", "TabAgent banners and nonce markers are dropped");
  assert.equal(nav.endAt - nav.at, 1_800);
  assert.deepEqual(a.usage, { output: 150, context: 6_020, calls: 2 }, "usage counts each model call once");
  assert.equal(phase("running", a), "Shell");
  assert.ok(!a.steps.some((s) => s.detail === "old answer"), "the previous turn is not included");
});

test("synthetic messages (cancel, API error) do not count as the model or usage", () => {
  const cancelled = [
    ...lines,
    { type: "assistant", timestamp: iso(T0 + 5_500), uuid: "syn", message: { model: "<synthetic>", id: "syn", role: "assistant", content: [{ type: "text", text: "Request interrupted" }], usage: { input_tokens: 0, output_tokens: 0 } } },
  ];
  const a = transcriptActivity(cancelled, T0, T0 + 6_000);
  assert.equal(a.model, "claude-opus-4-8");
  assert.deepEqual(a.usage, { output: 150, context: 6_020, calls: 2 });
});

test("a finished turn closes calls that never got a result", () => {
  const a = transcriptActivity(lines, T0, T0 + 6_000);
  const bash = a.steps.find((s) => s.title === "Shell");
  assert.equal(bash.status, "error");
  assert.equal(bash.endAt, T0 + 6_000);
});

test("the next turn's prompt ends the window", () => {
  const more = [...lines, prompt(T0 + 9_000, "next"), assistant(T0 + 9_500, [{ type: "text", text: "next answer" }])];
  const a = transcriptActivity(more, T0, null);
  assert.ok(!a.steps.some((s) => s.detail === "next answer"));
});

test("phase reads the latest step", () => {
  const base = { source: "transcript", model: null, usage: null };
  assert.equal(phase("queued", { ...base, steps: [] }), "Your message will run when Jarvis is ready");
  assert.equal(phase("running", { ...base, steps: [] }), "Reading your message");
  assert.equal(phase("running", { ...base, steps: [{ kind: "thought", status: "ok" }] }), "Thinking");
  assert.equal(phase("running", { ...base, steps: [{ kind: "note", status: "ok" }] }), "Writing");
  const handoff = { kind: "tool", status: "running", title: toolLabel("mcp__tabagent__auth_handoff").title };
  assert.equal(phase("running", { ...base, steps: [handoff] }), "Waiting for you to finish in the browser");
  assert.equal(phase("running", { ...base, steps: [{ ...handoff, status: "ok" }] }), "Thinking about the result");
});

test("audit fallback: only the turn's own records", () => {
  const recs = [
    { ts: iso(T0 + 1000), session_id: "web:th:other", tool: "Read", args: { file_path: "x" } },
    { ts: iso(T0 + 2000), session_id: "web:th:tu", model: "gpt-5", tool: "Bash", args: { command: "false" }, exit_code: 1, stderr_truncated: "boom" },
    { ts: iso(T0 + 3000), session_id: "web:th:tu", tool: "mcp__memory__search_messages", args: { query: "lego" }, stdout_truncated: "3 hits" },
  ];
  const a = auditActivity(recs, "th", "tu");
  assert.equal(a.source, "audit");
  assert.equal(a.model, "gpt-5");
  assert.deepEqual(a.steps.map((s) => [s.title, s.status, s.detail, s.result]), [
    ["Shell", "error", "false", "boom"],
    ["Memory · search messages", "ok", "lego", "3 hits"],
  ]);
  assert.equal(auditActivity(recs, "th", "nope").source, "none");
});

test("tool labels and argument summaries", () => {
  assert.deepEqual(toolLabel("mcp__tabagent__act_click"), { title: "Browser · act click", group: "browser" });
  assert.deepEqual(toolLabel("Grep"), { title: "Search files", group: "file" });
  assert.equal(toolLabel("mcp__some-server__sendGmailDraft").group, "mail");
  assert.equal(argSummary({ by: "role", name: "Delete" }), "Delete");
  assert.equal(argSummary({ maxChars: 4000 }), '{"maxChars":4000}');
  assert.ok(argSummary({ command: "x".repeat(1000) }).length <= 220);
});

test("tailSince scans back to the turn, then reads only appended lines", async (t) => {
  resetActivityCaches();
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "act-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const file = path.join(dir, "s.jsonl");
  const pad = "y".repeat(600);
  // ~3 MB of older lines so the backward scan has to cross chunk boundaries.
  const old = [];
  for (let i = 0; i < 5000; i++) old.push(JSON.stringify({ timestamp: iso(T0 - 600_000 + i), pad }));
  fs.writeFileSync(file, old.join("\n") + "\n" + JSON.stringify(prompt(T0 + 10)) + "\n" + '{"timestamp":"torn');
  let got = await tailSince(file, T0, "timestamp");
  assert.ok(got.length < 5000, "older history is not all read");
  assert.equal(got.filter((l) => l.type === "user").length, 1);
  assert.equal(turnStart(got, T0), got.length - 1);
  // Finish the torn line and add another.
  fs.appendFileSync(file, `${iso(T0 + 20)}","type":"x"}\n` + JSON.stringify(assistant(T0 + 30, [{ type: "text", text: "hi" }])) + "\n");
  got = await tailSince(file, T0, "timestamp");
  assert.equal(got[got.length - 1].type, "assistant");
  assert.equal(got[got.length - 2].type, "x", "the torn line is read once it is complete");
  assert.deepEqual(await tailSince(path.join(dir, "missing.jsonl"), T0, "timestamp"), []);
});
