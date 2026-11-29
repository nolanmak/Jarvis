// #2816 — send times as the owner reads them: the daemon's zone source
// (AUGMENTAGENT_TIMEZONE, then an IANA TZ, then the host) and its format.

const test = require("node:test");
const assert = require("node:assert/strict");
const { ownerZone, formatSendTime, sendsIn } = require("../dist/web/sendTime.logic");

test("the owner zone follows the daemon: AUGMENTAGENT_TIMEZONE, then an IANA TZ, then the host", () => {
  assert.equal(ownerZone({ AUGMENTAGENT_TIMEZONE: "America/Chicago", TZ: "Europe/Paris" }), "America/Chicago");
  assert.equal(ownerZone({ AUGMENTAGENT_TIMEZONE: "Not/AZone", TZ: ":Europe/Paris" }), "Europe/Paris");
  assert.equal(ownerZone({}), Intl.DateTimeFormat().resolvedOptions().timeZone);
});

test("send times read like the daemon's notices, in the owner's zone", () => {
  const at = Date.UTC(2030, 0, 7, 14, 0);
  assert.equal(formatSendTime(at, "America/New_York"), "Mon Jan 7, 9:00 AM EST");
  assert.equal(formatSendTime(Date.UTC(2030, 6, 1, 1, 5), "America/New_York"), "Sun Jun 30, 9:05 PM EDT");
  assert.equal(formatSendTime(at, "Asia/Tokyo"), "Mon Jan 7, 11:00 PM GMT+9");
});

test("sendsIn is a short countdown", () => {
  const now = 1_000_000_000;
  assert.equal(sendsIn(now + 30_000, now), "in under a minute");
  assert.equal(sendsIn(now + 25 * 60_000, now), "in 25m");
  assert.equal(sendsIn(now + 3 * 3_600_000 + 60_000, now), "in 3h");
  assert.equal(sendsIn(now + 50 * 3_600_000, now), "in 2d");
  assert.equal(sendsIn(now - 1, now), "due now");
});
