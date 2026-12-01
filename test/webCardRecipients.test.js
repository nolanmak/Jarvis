// #2824 — the approval card's "To" line names who the draft goes to: the
// envelope (toEmails/ccEmails/bccEmails) on composed drafts, else the
// recipient override, else the sender being replied to. Data is synthetic.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const { initDb, getDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { createFragmentRoutes } = require("../dist/web/fragments");
const { cardRecipients } = require("../dist/web/cardRecipients.logic");

test("cardRecipients prefers the envelope, then the override, then the sender", () => {
  assert.equal(cardRecipients({ fromEmail: "Riley <riley@example.com>" }), "To Riley <riley@example.com>");
  assert.equal(
    cardRecipients({ fromEmail: "Riley <riley@example.com>", recipientEmail: "ops@vendor.example" }),
    "To ops@vendor.example",
  );
  assert.equal(
    cardRecipients({
      fromEmail: "owner@example.com",
      recipientEmail: "ops@vendor.example",
      toEmails: "chris@example.com",
      ccEmails: "sam@example.com, kim@example.com",
      bccEmails: "archive@example.com",
    }),
    "To chris@example.com · Cc sam@example.com, kim@example.com · Bcc archive@example.com",
  );
  // Blank envelope fields are ignored; cc alone still keeps the reply recipient.
  assert.equal(
    cardRecipients({ fromEmail: "Riley <riley@example.com>", toEmails: "  ", ccEmails: "sam@example.com" }),
    "To Riley <riley@example.com> · Cc sam@example.com",
  );
});

test("the rail renders the envelope recipients, not the owner's sending account", async (t) => {
  const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
  const dir = fs.mkdtempSync(path.join(tmpRoot, "wcr-"));
  const dbPath = path.join(dir, "data.db");
  initDb(dbPath);
  const db = getDb();
  // The daemon's store adds the #473 envelope columns; the Node schema does not.
  for (const col of ["toEmails", "ccEmails", "bccEmails"]) db.exec(`ALTER TABLE actions ADD COLUMN ${col} TEXT`);
  const now = Date.now();
  db.prepare("INSERT INTO emails(messageId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?)")
    .run("compose:1", "owner@example.com", "Intro", now, "gmail", "dm");
  db.prepare("INSERT INTO emails(messageId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?)")
    .run("m-reply", "Riley <riley@example.com>", "Renewal", now, "gmail", "dm");
  const action = db.prepare(
    `INSERT INTO actions(id,messageId,fromEmail,recipientEmail,subject,draftBody,status,createdAt,updatedAt,toEmails,ccEmails)
     VALUES (?,?,?,?,?,?,?,?,?,?,?)`,
  );
  action.run("a-compose", "compose:1", "owner@example.com", null, "Intro", "Hi Chris", "pending", now, now,
    "chris@example.com", "sam@example.com");
  action.run("a-reply", "m-reply", "Riley <riley@example.com>", null, "Re: Renewal", "Works", "pending", now - 1, now - 1, null, null);
  action.run("a-override", "m-reply", "Riley <riley@example.com>", "ops@vendor.example", "Re: Renewal", "Works", "pending", now - 2, now - 2, null, null);

  const readDb = new ReadDb(dbPath);
  const app = express();
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.close();
    readDb.close();
    fs.rmSync(dir, { recursive: true, force: true });
  });
  const html = await (await fetch(`http://127.0.0.1:${server.address().port}/web/approvals`)).text();
  const to = (id) => {
    const card = html.slice(html.indexOf(`data-action-id="${id}"`));
    return card.match(/<span class="j-card-to"[^>]*>([^<]*)<\/span>/)[1];
  };
  assert.equal(to("a-compose"), "To chris@example.com · Cc sam@example.com");
  assert.equal(to("a-reply"), "To Riley &lt;riley@example.com&gt;");
  assert.equal(to("a-override"), "To ops@vendor.example");
});
