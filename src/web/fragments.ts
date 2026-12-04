// The Jarvis Dashboard app shell and its HTML fragment routes (spec §5.3, §5.4).
// Every fragment calls the same handler functions as the JSON routes in
// routes.ts and renders HTML instead of JSON. Errors render inline with the
// HTTP status from errors.ts.

import { inboxSeenSeq, markInboxSeen } from "../db";
import { INBOX_THREAD_ID } from "./inboxPush";
import { Router, type Request, type Response } from "express";
import type { WebThread } from "./daemonClient";
import { DaemonError } from "./errors";
import { renderPlainText, stripDraftAnnotations } from "./markdown.logic";
import { fillApproval } from "./fillAsk";
import { answersFromForm, askLabel, parseNeedsInput } from "./needsInput.logic";
import { cardRecipients } from "./cardRecipients.logic";
import { rankPalette, type PaletteAction, type PalettePerson } from "./palette.logic";
import type { ReadDb } from "./readDb";
import { clockTime, logRows } from "./logView";
import { REFINE_PRESETS } from "./refinePresets";
import { alertDue, alertHeading, alertSourceHref } from "./alerts.logic";
import { formatSendTime, ownerZone, sendsIn, WEB_SCHEDULE_PRESETS, zoneAbbreviation } from "./sendTime.logic";
import {
  cancelTurn,
  controlAlert,
  createThread,
  readConversation,
  listApprovals,
  listThreads,
  resolveApproval,
  resolveLoopReminder,
  resetSession,
  submitTurn,
  threadLog,
  updateThread,
  webReadDb,
} from "./routes";

/** Legacy pages, kept at their URLs and reached from "More" and the palette. */
export const LEGACY_PAGES: readonly PaletteAction[] = [
  { id: "dashboard", label: "Dashboard", href: "/dashboard" },
  { id: "queue", label: "Queue", href: "/queue" },
  { id: "history", label: "History", href: "/history" },
  { id: "subscriptions", label: "Subscriptions", href: "/subscriptions" },
  { id: "relationships", label: "Relationships", href: "/relationships" },
  { id: "repos", label: "Repos", href: "/repos" },
  { id: "sessions", label: "Sessions", href: "/sessions" },
  { id: "audit", label: "Activity", href: "/audit" },
  { id: "resume", label: "Resume", href: "/resume" },
  { id: "settings", label: "Settings", href: "/settings" },
  { id: "people", label: "People", href: "/people" },
  { id: "people-stats", label: "Relationship stats", href: "/people/stats" },
  { id: "brain", label: "Brain", href: "/brain" },
];

const PALETTE_ACTIONS: readonly PaletteAction[] = [
  { id: "new-thread", label: "New thread", href: "/" },
  { id: "approvals", label: "Open approvals", href: "/?pane=approvals" },
  ...LEGACY_PAGES,
];

const HUMAN_ERRORS: Readonly<Record<string, string>> = {
  thread_not_found: "Thread not found.",
  turn_not_found: "That message no longer exists.",
  alert_not_found: "That alert no longer exists.",
  action_not_found: "That action no longer exists.",
  thread_archived: "This thread is archived. Unarchive it to send.",
  turn_conflict: "That message was already sent with different text.",
  already_resolved: "Already resolved elsewhere.",
  text_too_large: "Message is over 32 KiB.",
  file_too_large: "That file is over 20 MB.",
  upload_not_found: "That file is no longer available.",
  thread_busy: "Jarvis is still working on this thread. Try again in a moment.",
  jarvis_offline: "Jarvis is offline right now.",
  web_disabled: "Jarvis web chat is not enabled on this server.",
  jarvis_timeout: "Jarvis took too long to respond.",
};

/** The owner-facing line for a daemon error code. */
export function humanError(err: DaemonError): string {
  if (err.code === "bad_request") return err.message;
  return HUMAN_ERRORS[err.code] ?? "Something went wrong.";
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/** Compact last-activity label for the sidebar: now, 5m, 3h, Wed, Sep 3, Jan 9, 2025. */
export function shortTime(ms: number, now: number = Date.now()): string {
  const age = now - ms;
  if (age < 60_000) return "now";
  if (age < 3_600_000) return `${Math.floor(age / 60_000)}m`;
  if (age < 86_400_000) return `${Math.floor(age / 3_600_000)}h`;
  const d = new Date(ms);
  if (age < 6 * 86_400_000) return DAYS[d.getDay()];
  const day = `${MONTHS[d.getMonth()]} ${d.getDate()}`;
  return d.getFullYear() === new Date(now).getFullYear() ? day : `${day}, ${d.getFullYear()}`;
}

const PLATFORMS: Readonly<Record<string, string>> = {
  gmail: "Gmail", email: "Email", discord: "Discord", slack: "Slack", imessage: "iMessage", sms: "SMS",
  whatsapp: "WhatsApp", telegram: "Telegram", linkedin: "LinkedIn", instagram: "Instagram", twitter: "X",
  reddit: "Reddit", gcal: "Calendar", calendar: "Calendar", calendly: "Calendly", luma: "Luma",
  partiful: "Partiful", meetup: "Meetup", notion: "Notion", linear: "Linear", github: "GitHub",
};

/** Product name for an action's platform id; unknown ids are capitalized, never shown raw. */
export function platformLabel(p?: string): string {
  const id = p || "gmail";
  return PLATFORMS[id] ?? id.charAt(0).toUpperCase() + id.slice(1);
}
// Schemes a manual-send link may use; anything else (javascript:, data:) is dropped.
const SAFE_LINK = /^(https?:|mailto:|sms:|tel:)/i;

/** The bold line on an approval card. Email shows its subject. Chat cards
 * show their conversation label ("iMessage: Charlotte"); a compose card's
 * subject is its first draft, which would sit above the revised text and
 * make a revision look like it did nothing, so it is not shown. */
export function cardSubject(a: { platform?: string; subject?: string | null }): string | null {
  const subject = (a.subject ?? "").trim();
  if (!subject) return null;
  const platform = a.platform || "gmail";
  if (platform === "gmail" || platform === "email" || platform === "outlook") return subject;
  return /^[A-Za-z][\w .-]{0,30}: /.test(subject) && subject.length <= 120 ? subject : null;
}

function approvalsLocals(freshId?: string) {
  const { actions, scheduled, autoRsvps } = listApprovals();
  const now = Date.now();
  const zone = ownerZone();
  return {
    actions,
    scheduled,
    refinePresets: REFINE_PRESETS,
    autoRsvps,
    shortTime,
    now,
    renderPlainText,
    stripDraftAnnotations,
    platformLabel,
    cardRecipients,
    cardSubject,
    // #2818 — open needs-input asks on the card.
    parseNeedsInput,
    askLabel,
    freshId,
    // #2816 — the Schedule picker and send times, in the owner's zone.
    schedulePresets: WEB_SCHEDULE_PRESETS,
    zoneLabel: zoneAbbreviation(zone, now),
    sendTime: (ms: number) => formatSendTime(ms, zone),
    sendsIn: (ms: number) => sendsIn(ms, now),
  };
}

/** Non-blank form text, else undefined. */
function formText(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() ? value : undefined;
}

/** htmx form posts send strings; the shared handlers want JSON booleans. */
function formBool(value: unknown): boolean | undefined {
  if (value === undefined) return undefined;
  if (value === "true" || value === true) return true;
  if (value === "false" || value === false) return false;
  throw new DaemonError("bad_request", "Expected true or false");
}

function sidebarLocals(db: ReadDb, archived: boolean, active: string) {
  const { threads } = listThreads(db, archived);
  // #3232: an open Inbox is a read Inbox, including on each sidebar refresh.
  if (active === INBOX_THREAD_ID) markInboxSeen(db.inboxMaxSeq());
  const inboxUnread = db.inboxUnread(inboxSeenSeq());
  return { threads, archived, active, shortTime, now: Date.now(), inboxId: INBOX_THREAD_ID, inboxUnread };
}

function alertsLocals(db: ReadDb, notice: string | null = null) {
  const now = Date.now();
  return { alerts: db.openOwnerAlerts(now), alertNow: now, alertHeading, alertDue, alertSourceHref, alertNotice: notice };
}

function logLocals(db: ReadDb, threadId: string) {
  const thread = db.getThread(threadId);
  const log = threadLog(db, threadId, {});
  const controls = db.loopControls([...new Set(log.messages.map((m) => m.turn_id))]);
  return { thread, rows: logRows(log, controls), clockTime };
}

/**
 * Errors land in the toast (or the composer) so a failed refetch never
 * replaces its container. X-Jarvis-Error carries the code for web.js (D12).
 */
function renderError(res: Response, err: unknown, target = "#j-toast"): void {
  const e = err instanceof DaemonError ? err : new DaemonError("internal");
  if (!(err instanceof DaemonError)) console.error("[web] fragment failed:", err);
  res.status(e.status).set({ "HX-Retarget": target, "HX-Reswap": "innerHTML", "X-Jarvis-Error": e.code });
  res.render("web/error", { message: humanError(e) });
}

export interface FragmentRoutesOptions {
  readDb?: () => ReadDb;
  /** Person pages for the palette (dashboard.ts passes palettePeople). */
  people?: () => readonly PalettePerson[];
}

/** `GET /` plus the `/web/*` fragments. Mount behind requireAuth. */
export function createFragmentRoutes(opts: FragmentRoutesOptions = {}): Router {
  const db = opts.readDb ?? webReadDb;
  const people = opts.people ?? (() => []);
  const router = Router();
  const handle = (fn: (req: Request, res: Response) => unknown) => async (req: Request, res: Response) => {
    try {
      await fn(req, res);
    } catch (err) {
      renderError(res, err);
    }
  };
  const query = (req: Request, key: string) => (typeof req.query[key] === "string" ? (req.query[key] as string) : "");

  router.get("/", handle((req, res) => {
    const requested = query(req, "thread");
    const thread = requested ? db().getThread(requested) : null;
    const pane = query(req, "pane") === "approvals" ? "approvals" : requested ? "chat" : "threads";
    res.render("web/app", {
      ...sidebarLocals(db(), false, thread?.id ?? ""),
      ...(thread ? logLocals(db(), thread.id) : { rows: [], clockTime }),
      ...approvalsLocals(),
      ...alertsLocals(db()),
      thread,
      missing: Boolean(requested && !thread),
      pane,
      legacyPages: LEGACY_PAGES,
      kbUrl: res.locals.kbUrl ?? "",
    });
  }));

  router.get("/web/threads", handle((req, res) => {
    res.render("web/threads", sidebarLocals(db(), query(req, "archived") === "1", query(req, "active")));
  }));

  router.post("/web/threads", handle(async (_req, res) => {
    const { thread } = await createThread({});
    res.set("HX-Push-Url", `/?thread=${encodeURIComponent(thread.id)}`);
    res.render("web/threads", sidebarLocals(db(), false, thread.id));
  }));

  const mutateThread = (body: (req: Request) => object) =>
    handle(async (req, res) => {
      const { thread } = await updateThread(String(req.params.id), body(req));
      res.render("web/threads", { ...sidebarLocals(db(), false, thread.id), oobThread: thread });
    });
  router.post("/web/threads/:id/rename", mutateThread((req) => ({ title: String(req.body?.title ?? "") })));
  router.post("/web/threads/:id/set", mutateThread((req) => ({
    pinned: formBool(req.body?.pinned),
    archived: formBool(req.body?.archived),
  })));

  router.get("/web/threads/:id/log", handle((req, res) => {
    res.render("web/log", logLocals(db(), String(req.params.id)));
  }));

  router.post("/web/threads/:id/turns", async (req, res) => {
    const threadId = String(req.params.id);
    try {
      await submitTurn(threadId, req.body);
    } catch (err) {
      renderError(res, err, "#composer-error");
      return;
    }
    handle((_req, r) => r.render("web/log", logLocals(db(), threadId)))(req, res);
  });

  router.post("/web/turns/:id/cancel", handle(async (req, res) => {
    await cancelTurn(String(req.params.id));
    res.render("web/log", logLocals(db(), String(req.body?.thread_id ?? "")));
  }));

  router.get("/web/alerts", handle((_req, res) => {
    res.render("web/alerts", alertsLocals(db()));
  }));

  router.post("/web/alerts/:id", handle(async (req, res) => {
    const { message } = await controlAlert(String(req.params.id), req.body);
    res.render("web/alerts", alertsLocals(db(), message));
  }));

  router.post("/web/turns/:id/loop", handle(async (req, res) => {
    await resolveLoopReminder(String(req.params.id), req.body);
    res.render("web/log", logLocals(db(), String(req.body?.thread_id ?? "")));
  }));

  router.post("/web/threads/:id/reset-session", handle(async (req, res) => {
    const { thread } = await resetSession(String(req.params.id));
    res.render("web/log", logLocals(db(), thread.id));
  }));

  router.post("/web/approvals/:id/fill", handle(async (req, res) => {
    const actionId = String(req.params.id);
    const { outcome } = await fillApproval(actionId, { answers: answersFromForm(req.body) });
    const freshId = outcome.kind === "revised" ? actionId : undefined;
    res.render("web/approvals", { ...approvalsLocals(freshId), oob: true, outcome: { ...outcome, actionId } });
  }));

  router.get("/web/approvals/:id/conversation", handle(async (req, res) => {
    const before = req.query.before;
    const c = await readConversation(String(req.params.id), before);
    const zone = ownerZone();
    const fmt = new Intl.DateTimeFormat("en-US", { timeZone: zone, month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
    res.render("web/conversation", {
      c,
      first: before === undefined,
      link: c.open_link && /^https?:\/\//i.test(c.open_link) ? c.open_link : null,
      platform: platformLabel(c.platform ?? ""),
      when: (ms: number) => fmt.format(ms),
      renderPlainText,
    });
  }));

  router.get("/web/approvals", handle((_req, res) => {
    res.render("web/approvals", { ...approvalsLocals(), oob: true });
  }));

  router.post("/web/approvals/:id", handle(async (req, res) => {
    // An empty revise note box rides along with every verb; drop it.
    const note = formText(req.body?.note);
    // #2816 — a preset chip posts `when`; the custom box posts `when_text`.
    const when = formText(req.body?.when) ?? formText(req.body?.when_text);
    const actionId = String(req.params.id);
    // #3234 — a quick-refine chip posts `preset`.
    const preset = formText(req.body?.preset);
    const { outcome } = await resolveApproval(actionId, { verb: req.body?.verb, note, when, preset });
    const link = outcome.link && SAFE_LINK.test(outcome.link) ? outcome.link : undefined;
    // A revised card stays in the list with new text: mark it so it is
    // highlighted and scrolled into view instead of looking unchanged.
    const freshId = outcome.kind === "revised" ? actionId : undefined;
    res.render("web/approvals", { ...approvalsLocals(freshId), oob: true, outcome: { ...outcome, link, actionId } });
  }));

  router.get("/web/palette", handle((req, res) => {
    const threads = db().listThreads(false).map((t: WebThread) => ({ id: t.id, title: t.title, updatedAt: t.updated_at }));
    const q = query(req, "q");
    const entries = rankPalette(q, { actions: PALETTE_ACTIONS, threads, people: q.trim() ? people() : [] }, { limit: 12 });
    res.render("web/palette", { entries });
  }));

  return router;
}
