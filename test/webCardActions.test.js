// #2875 — approval card QuickRefine presets, Recompose and calendar Decline.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const logic = require("../dist/web/cardActions.logic");

test("the Refine menu presets match Discord's presets.rs exactly, in order", () => {
  const rs = fs.readFileSync(
    path.join(__dirname, "..", "crates", "augmentagent-approval-discord", "src", "presets.rs"),
    "utf8",
  );
  const table = rs.slice(rs.indexOf("pub const PRESETS"), rs.indexOf("];", rs.indexOf("pub const PRESETS")));
  const discord = [...table.matchAll(/id:\s*"([^"]+)",\s*label:\s*"([^"]+)"/g)].map(([, id, label]) => ({ id, label }));
  assert.ok(discord.length >= 9, "parsed the Discord table");
  assert.deepEqual(logic.REFINE_PRESETS.map((p) => ({ ...p })), discord);
  const cap = rs.match(/MAX_REDRAFT_ITERATIONS: i64 = (\d+);/);
  assert.equal(logic.MAX_REDRAFT_ITERATIONS, Number(cap[1]));
});

test("refine, recompose and decline are offered only where the daemon accepts them", () => {
  const base = { status: "pending", platform: "gmail", kind: "dm", draftBody: "Hi" };
  assert.equal(logic.canRefine(base), true);
  assert.equal(logic.canRefine({ ...base, redraftCount: 5 }), false);
  assert.equal(logic.canRefine({ ...base, platform: "gcal" }), false);
  assert.equal(logic.canRefine({ ...base, status: "sent" }), false);

  const sup = { ...base, status: "superseded", errorMessage: "superseded: stale" };
  assert.equal(logic.canRecompose(sup), true);
  assert.equal(logic.canRecompose({ ...sup, errorMessage: "superseded: no draft to approve (empty draft body)" }), false);
  assert.equal(logic.canRecompose({ ...sup, errorMessage: undefined }), false);
  assert.equal(logic.canRecompose(base), false);

  const auto = { status: "sent", platform: "gcal", kind: "rsvp_auto", draftBody: "Accepted Synthetic sync" };
  assert.equal(logic.canDecline(auto), true);
  assert.equal(logic.canDecline({ ...auto, draftBody: "Accepted\ndeclined via Discord at 2026-11-28T00:00:00Z" }), false);
  assert.equal(logic.canDecline({ ...auto, kind: "invite" }), false);
  assert.equal(logic.canDecline({ ...auto, status: "pending" }), false);
});
