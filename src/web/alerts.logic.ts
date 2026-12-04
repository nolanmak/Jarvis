// #3233 — owner alerts in the app: the same status line, due label and source
// link the Discord card shows (crates/augmentagent-approval-discord/src/owner_alerts.rs).

export interface OwnerAlertRow {
  id: string;
  source_url: string;
  sender: string;
  action: string;
  reason: string;
  urgency: "routine" | "high" | "critical";
  due_at_ms: number | null;
  timezone: string;
  state: "open" | "acknowledged" | "resolved";
  snoozed_until_ms: number | null;
}

function zoneOrUtc(zone: string): string {
  try {
    new Intl.DateTimeFormat("en-US", { timeZone: zone });
    return zone;
  } catch {
    return "UTC";
  }
}

function clock(ms: number, zone: string): string {
  return new Intl.DateTimeFormat("en-US", { timeZone: zoneOrUtc(zone), hour: "numeric", minute: "2-digit" }).format(ms);
}

/** The Discord card's heading, word for word (minus Discord's timestamp markup). */
export function alertHeading(
  a: Pick<OwnerAlertRow, "state" | "urgency" | "snoozed_until_ms"> & { timezone?: string },
  now: number,
): string {
  if (a.state === "resolved") return "✅ Done — reminders stopped";
  if (a.snoozed_until_ms && a.snoozed_until_ms > now) {
    return `💤 Snoozed until ${clock(a.snoozed_until_ms, a.timezone ?? "UTC")} — still open`;
  }
  if (a.state === "acknowledged") return "👀 Seen — still open; preparation reminders remain";
  return a.urgency === "critical" ? "🚨 CRITICAL — action required" : "⚠️ Action required";
}

/** "Fri Dec 5, 9:00 AM EST", or the Discord card's unknown-deadline line. */
export function alertDue(a: Pick<OwnerAlertRow, "due_at_ms" | "timezone">): string {
  if (!a.due_at_ms) return "Unknown — confirm the deadline";
  return new Intl.DateTimeFormat("en-US", {
    timeZone: zoneOrUtc(a.timezone),
    weekday: "short",
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
    timeZoneName: "short",
  }).format(a.due_at_ms);
}

/** The source link, only when it is http(s). */
export function alertSourceHref(url: string): string | null {
  return /^https?:\/\//i.test(url) ? url : null;
}
