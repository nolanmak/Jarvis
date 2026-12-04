// test/webAnswerFiles.test.js: downloads of files Jarvis attaches to answers.
// Files Jarvis attaches to an answer (`ATTACH: <path>` lines, #440) download
// from the app instead of reading "Attachment, available in Discord". The link
// names a turn and the file's position in that answer, never the path, and the
// route re-reads the stored answer, so only files Jarvis actually attached can
// be fetched, and only from inside the wiki (the same rule as Discord's
// attachments.rs: canonical path under the canonical wiki root, a regular file,
// under a size cap).

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const { renderMarkdown, attachmentPaths } = require("../dist/web/markdown.logic");
const { createAttachmentRoutes, MAX_WEB_ATTACHMENT_BYTES } = require("../dist/web/attachments");

const href = (turn) => (n) => `/web/turns/${turn}/attachments/${n}`;

test("ATTACH lines become download links that name the file, never the path", () => {
  assert.equal(
    renderMarkdown("Report:\nATTACH: deliverables/nyc trip.pdf", { attachmentHref: href("t1") }),
    '<p>Report:</p>\n<p class="attachment"><a href="/web/turns/t1/attachments/0" download>nyc trip.pdf</a></p>',
  );
  const two = renderMarkdown("ATTACH: a/one.pdf\nATTACH: /abs/two.png", { attachmentHref: href("t2") });
  assert.match(two, /attachments\/0" download>one\.pdf</);
  assert.match(two, /attachments\/1" download>two\.png</);
  assert.ok(!two.includes("/abs/") && !two.includes("a/one"), two);
  // Markup in a file name is escaped like everything else.
  assert.match(
    renderMarkdown("ATTACH: x/<b>.pdf", { attachmentHref: href("t3") }),
    /download>&lt;b&gt;\.pdf<\/a>/,
  );
});

test("attachmentPaths lists the ATTACH paths in link order, ignoring fenced code", () => {
  assert.deepEqual(
    attachmentPaths("ATTACH: a.pdf\n```\nATTACH: not-me.pdf\n```\nATTACH:  b/c.png "),
    ["a.pdf", "b/c.png"],
  );
});

async function serve(answers, wikiDir) {
  const app = express();
  app.use(createAttachmentRoutes({ answer: (turnId) => answers[turnId] ?? null, wikiDir: () => wikiDir }));
  const server = http.createServer(app);
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const base = `http://127.0.0.1:${server.address().port}`;
  return { server, get: (p) => fetch(base + p) };
}

test("the route serves an attached wiki file as a download and refuses anything else", async (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "web-attach-"));
  const wiki = path.join(tmp, "wiki");
  fs.mkdirSync(path.join(wiki, "deliverables"), { recursive: true });
  fs.writeFileSync(path.join(wiki, "deliverables", "report.pdf"), "%PDF-1.4 fixture");
  fs.writeFileSync(path.join(tmp, "secret.env"), "TOKEN=outside");
  fs.symlinkSync(path.join(tmp, "secret.env"), path.join(wiki, "deliverables", "link.pdf"));
  fs.writeFileSync(path.join(wiki, "big.bin"), Buffer.alloc(MAX_WEB_ATTACHMENT_BYTES + 1));
  const answers = {
    good: "Here:\nATTACH: deliverables/report.pdf",
    evil: [
      "ATTACH: ../secret.env",
      `ATTACH: ${path.join(tmp, "secret.env")}`,
      "ATTACH: deliverables/link.pdf",
      "ATTACH: deliverables",
      "ATTACH: big.bin",
      "ATTACH: missing.pdf",
    ].join("\n"),
  };
  const { server, get } = await serve(answers, wiki);
  t.after(() => server.close());

  const ok = await get("/web/turns/good/attachments/0");
  assert.equal(ok.status, 200);
  assert.equal(await ok.text(), "%PDF-1.4 fixture");
  assert.match(ok.headers.get("content-disposition"), /^attachment; filename\*=UTF-8''report\.pdf$/);
  assert.equal(ok.headers.get("x-content-type-options"), "nosniff");
  assert.equal(ok.headers.get("content-type"), "application/pdf");

  for (let n = 0; n < 6; n++) {
    const res = await get(`/web/turns/evil/attachments/${n}`);
    assert.equal(res.status, 404, `evil attachment ${n}`);
    assert.ok(!(await res.text()).includes("TOKEN"), `evil attachment ${n} leaked`);
  }
  for (const p of ["/web/turns/good/attachments/1", "/web/turns/nope/attachments/0", "/web/turns/good/attachments/x"]) {
    assert.equal((await get(p)).status, 404, p);
  }
});

test("the log links a Jarvis answer's attachments to that turn's download route", () => {
  const { logRows } = require("../dist/web/logView");
  const rows = logRows({
    messages: [
      { seq: 1, turn_id: "01a2-turn", role: "owner", text: "make the report", created_at: 1 },
      { seq: 2, turn_id: "01a2-turn", role: "jarvis", text: "Done.\nATTACH: deliverables/report.pdf", created_at: 2 },
    ],
    turns: [],
  });
  assert.match(rows[0].answerHtml, /<a href="\/web\/turns\/01a2-turn\/attachments\/0" download>report\.pdf<\/a>/);
});

test("the dashboard mounts the attachment route behind requireAuth", () => {
  const src = fs.readFileSync(path.join(__dirname, "..", "src", "dashboard.ts"), "utf8");
  const auth = src.indexOf("requireAuth(req, res, next);");
  const mount = src.indexOf("router.use(createAttachmentRoutes(");
  assert.ok(auth > 0 && mount > auth, "createAttachmentRoutes is mounted after the auth middleware");
});
