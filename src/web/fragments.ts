// The Jarvis Dashboard app shell and its HTML fragment routes (spec §5.3, §5.4).
// Every fragment calls the same handler functions as the JSON routes in
// routes.ts and renders HTML instead of JSON. Errors render inline with the
// HTTP status from errors.ts.

import { Router, type Request, type Response } from "express";
import type { ActionConversation, WebThread } from "./daemonClient";
import { DaemonError } from "./errors";
import { renderPlainText, stripDraftAnnotations } from "./markdown.logic";
import { cardRecipients } from "./cardRecipients.logic";
import { rankPalette, type PaletteAction } from "./palette.logic";
import type { ReadDb } from "./readDb";
import { clockTime, logRows } from "./logView";
import { formatSendTime, ownerZone, sendsIn, WEB_SCHEDULE_PRESETS, zoneAbbreviation } from "./sendTime.logic";
import {
  cancelTurn,
  createThread,
  listApprovals,
  listThreads,
  readConversation,
  resolveApproval,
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
];

const PALETTE_ACTIONS: readonly PaletteAction[] = [
  { id: "new-thread", label: "New thread", href: "/" },
  { id: "approvals", label: "Open approvals", href: "/?pane=approvals" },
  ...LEGACY_PAGES,
];

const HUMAN_ERRORS: Readonly<Record<string, string>> = {
  thread_not_found: "Thread not found.",
  turn_not_found: "That message no longer exists.",
  action_not_found: "That action no longer exists.",
  thread_archived: "This thread is archived. Unarchive it to send.",
  turn_conflict: "That message was already sent with different text.",
  already_resolved: "Already resolved elsewhere.",
  text_too_large: "Message is over 32 KiB.",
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
  const { actions, scheduled } = listApprovals();
  const now = Date.now();
  const zone = ownerZone();
  return {
    actions,
    scheduled,
    shortTime,
    now,
    renderPlainText,
    stripDraftAnnotations,
    platformLabel,
    cardRecipients,
    cardSubject,
    freshId,
    // #2816 — the Schedule picker and send times, in the owner's zone.
    schedulePresets: WEB_SCHEDULE_PRESETS,
    zoneLabel: zoneAbbreviation(zone, now),
    sendTime: (ms: number) => formatSendTime(ms, zone),
    sendsIn: (ms: number) => sendsIn(ms, now),
  };
}

/** Statuses whose reply still waits on the owner; anything else is already handled. */
const OPEN_STATUSES = new Set(["pending", "scheduled"]);

/** What the conversation drawer (#3107) renders for one page of `conversation.read`. */
export function conversationLocals(c: ActionConversation) {
  const zone = ownerZone();
  return {
    c,
    handled: !OPEN_STATUSES.has(c.status),
    scheduled: c.status === "scheduled",
    subject: cardSubject({ platform: c.platform ?? undefined, subject: c.subject }),
    openLink: c.open_link && SAFE_LINK.test(c.open_link) ? c.open_link : null,
    platformLabel,
    renderPlainText,
    stripDraftAnnotations,
    msgTime: (ms: number) => formatSendTime(ms, zone),
    schedulePresets: WEB_SCHEDULE_PRESETS,
    zoneLabel: zoneAbbreviation(zone),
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
  return { threads, archived, active, shortTime, now: Date.now() };
}

function logLocals(db: ReadDb, threadId: string) {
  const thread = db.getThread(threadId);
  return { thread, rows: logRows(threadLog(db, threadId, {})), clockTime };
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
}

/** `GET /` plus the `/web/*` fragments. Mount behind requireAuth. */
export function createFragmentRoutes(opts: FragmentRoutesOptions = {}): Router {
  const db = opts.readDb ?? webReadDb;
  const router = Router();
  const handle = (fn: (req: Request, res: Response) => unknown) => async (req: Request, res: Response) => {
    try {
      await fn(req, res);
    } catch (err) {
      renderError(res, err);
    }
  };
  const query = (req: Request, key: string) => (typeof req.query[key] === "string" ? (req.query[key] as string) : "");

  // `/web` is the same app shell, so the deep links in approval notices
  // (`/web?pane=approvals&action=<id>&view=conversation`) land here too.
  router.get(["/", "/web"], handle((req, res) => {
    const requested = query(req, "thread");
    const thread = requested ? db().getThread(requested) : null;
    // #3107 — open one approval's conversation drawer on load.
    const conversationId = query(req, "view") === "conversation" ? query(req, "action").trim() : "";
    const pane = query(req, "pane") === "approvals" || conversationId ? "approvals" : requested ? "chat" : "threads";
    res.render("web/app", {
      ...sidebarLocals(db(), false, thread?.id ?? ""),
      ...(thread ? logLocals(db(), thread.id) : { rows: [], clockTime }),
      ...approvalsLocals(),
      thread,
      missing: Boolean(requested && !thread),
      pane,
      conversationId,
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

  router.post("/web/threads/:id/reset-session", handle(async (req, res) => {
    const { thread } = await resetSession(String(req.params.id));
    res.render("web/log", logLocals(db(), thread.id));
  }));

  router.get("/web/approvals", handle((_req, res) => {
    res.render("web/approvals", { ...approvalsLocals(), oob: true });
  }));

  // #3107 — the conversation drawer. A `before` page renders only its
  // messages (and the next "Load earlier"), swapped in place of the button.
  router.get("/web/approvals/:id/conversation", async (req, res) => {
    const earlier = query(req, "before") !== "";
    try {
      const { conversation } = await readConversation(String(req.params.id), {
        before: req.query.before,
        limit: req.query.limit,
      });
      res.render("web/conversation", { ...conversationLocals(conversation), earlier });
    } catch (err) {
      // "Load earlier" keeps its button and reports in the toast.
      if (earlier) return renderError(res, err);
      // The drawer itself shows what went wrong, so it never sits on "Loading".
      const e = err instanceof DaemonError ? err : new DaemonError("internal");
      if (!(err instanceof DaemonError)) console.error("[web] conversation failed:", err);
      res.status(e.status).set("X-Jarvis-Error", e.code);
      if (e.code === "action_not_found") res.render("web/conversation", { gone: true });
      else res.render("web/conversation", { error: humanError(e) });
    }
  });

  router.post("/web/approvals/:id", handle(async (req, res) => {
    // An empty revise note box rides along with every verb; drop it.
    const note = formText(req.body?.note);
    // #2816 — a preset chip posts `when`; the custom box posts `when_text`.
    const when = formText(req.body?.when) ?? formText(req.body?.when_text);
    const actionId = String(req.params.id);
    const { outcome } = await resolveApproval(actionId, { verb: req.body?.verb, note, when });
    const link = outcome.link && SAFE_LINK.test(outcome.link) ? outcome.link : undefined;
    // A revised card stays in the list with new text: mark it so it is
    // highlighted and scrolled into view instead of looking unchanged.
    const freshId = outcome.kind === "revised" ? actionId : undefined;
    res.render("web/approvals", { ...approvalsLocals(freshId), oob: true, outcome: { ...outcome, link } });
  }));

  router.get("/web/palette", handle((req, res) => {
    const threads = db().listThreads(false).map((t: WebThread) => ({ id: t.id, title: t.title, updatedAt: t.updated_at }));
    const entries = rankPalette(query(req, "q"), { actions: PALETTE_ACTIONS, threads }, { limit: 12 });
    res.render("web/palette", { entries });
  }));

  return router;
}
