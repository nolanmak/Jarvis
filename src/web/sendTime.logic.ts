// Scheduled-send times on the Jarvis Dashboard (#2816). The daemon resolves
// every send time; this module only names the owner's clock and prints
// times the way the daemon's notices do ("Mon Jan 7, 9:00 AM EST").

/**
 * The Schedule picker's one-tap presets: a phone-sized subset of the
 * daemon's `timeparse::SCHEDULE_PRESETS` (same tokens, same labels; a test
 * holds them in step). The daemon resolves the token at click time.
 */
export const WEB_SCHEDULE_PRESETS: readonly { token: string; label: string }[] = [
  { token: "in1h", label: "In 1 hour" },
  { token: "in3h", label: "In 3 hours" },
  { token: "next-0800", label: "Next 8am" },
  { token: "next-0900", label: "Next 9am" },
  { token: "next-1200", label: "Next noon" },
  { token: "next-1400", label: "Next 2pm" },
  { token: "next-1700", label: "Next 5pm" },
  { token: "next-monday-0900", label: "Next Monday 9am" }, // pii-ok: schedule preset id, not a secret
];

function isZone(name: string): boolean {
  try {
    new Intl.DateTimeFormat("en-US", { timeZone: name });
    return true;
  } catch {
    return false;
  }
}

function zoneName(raw: string | undefined): string | undefined {
  const name = raw?.trim().replace(/^:/, "").trim();
  return name && name.includes("/") && isZone(name) ? name : undefined;
}

/**
 * The owner's zone, from the same sources as the daemon's
 * `timeparse::owner_zone`: `AUGMENTAGENT_TIMEZONE`, else `TZ` when it names
 * an IANA zone, else the host zone.
 */
export function ownerZone(env: NodeJS.ProcessEnv = process.env): string {
  return (
    zoneName(env.AUGMENTAGENT_TIMEZONE) ??
    zoneName(env.TZ) ??
    Intl.DateTimeFormat().resolvedOptions().timeZone
  );
}

/** `Mon Jan 7, 9:00 AM EST` in `zone`. */
export function formatSendTime(ms: number, zone: string = ownerZone()): string {
  const parts = new Intl.DateTimeFormat("en-US", {
    timeZone: zone,
    weekday: "short",
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
    timeZoneName: "short",
  }).formatToParts(new Date(ms));
  const p = (type: Intl.DateTimeFormatPartTypes) => parts.find((x) => x.type === type)?.value ?? "";
  return `${p("weekday")} ${p("month")} ${p("day")}, ${p("hour")}:${p("minute")} ${p("dayPeriod")} ${p("timeZoneName")}`;
}

/** The zone's short name right now (`EST`), for the picker's label. */
export function zoneAbbreviation(zone: string = ownerZone(), now: number = Date.now()): string {
  const parts = new Intl.DateTimeFormat("en-US", { timeZone: zone, timeZoneName: "short" }).formatToParts(new Date(now));
  return parts.find((x) => x.type === "timeZoneName")?.value ?? zone;
}

/** A short countdown: `in 25m`, `in 3h`, `in 2d`. */
export function sendsIn(ms: number, now: number = Date.now()): string {
  const left = ms - now;
  if (left <= 0) return "due now";
  if (left < 60_000) return "in under a minute";
  if (left < 3_600_000) return `in ${Math.floor(left / 60_000)}m`;
  if (left < 48 * 3_600_000) return `in ${Math.floor(left / 3_600_000)}h`;
  return `in ${Math.floor(left / 86_400_000)}d`;
}
