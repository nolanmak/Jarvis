// The notifications inbox (#2873): every owner notification the daemon sends
// to Discord, newest first, with its alert / autonomy buttons. Reads come from
// the read-only ReadDb; mark read and act are daemon socket ops. The JSON and
// HTML fragment routes share the handlers below.

import { Router, type Request, type Response } from "express";
import * as daemon from "./daemonClient";
import { DaemonError } from "./errors";
import { renderPlainText } from "./markdown.logic";
import { MAX_NOTIFICATION_LIMIT, type ReadDb, type WebNotification } from "./readDb";

const VERB_RE = /^[a-z][a-z0-9_-]{0,31}(:[A-Za-z0-9._-]{1,128})?$/;
// Only these schemes are linked from a notification ("Open in Discord").
const SAFE_LINK = /^https:\/\//i;

const KINDS: Readonly<Record<string, string>> = {
  owner_alert: "Owner alert",
  autonomy: "Autonomy",
  trust: "Trusted contacts",
  flag: "Flag",
  digest: "Digest",
  research: "Research",
  reminder: "Reminder",
  audit: "Tool audit",
  health: "Health",
  review: "Review",
  autoship: "Autoship",
  phone: "Phone",
};

/** Owner-facing label for a notification kind; unknown kinds are capitalized. */
export function kindLabel(kind: string): string {
  return KINDS[kind] ?? (kind.charAt(0).toUpperCase() + kind.slice(1)).replace(/_/g, " ");
}

function badRequest(message: string): DaemonError {
  return new DaemonError("bad_request", message);
}

function positiveInt(raw: unknown, key: string): number {
  const n = typeof raw === "number" ? raw : typeof raw === "string" && /^\d+$/.test(raw) ? Number(raw) : NaN;
  if (!Number.isSafeInteger(n) || n < 1) throw badRequest(`${key} must be a positive integer`);
  return n;
}

function optionalInt(raw: unknown, key: string, min: number): number | undefined {
  if (raw === undefined || raw === "") return undefined;
  const n = typeof raw === "string" && /^\d+$/.test(raw) ? Number(raw) : NaN;
  if (!Number.isSafeInteger(n) || n < min) throw badRequest(`${key} must be an integer of at least ${min}`);
  return n;
}

// --- handlers ---

export function listNotifications(
  db: ReadDb,
  query: { limit?: unknown; offset?: unknown } = {},
): { notifications: WebNotification[]; unread: number } {
  const limit = optionalInt(query.limit, "limit", 1);
  const offset = optionalInt(query.offset, "offset", 0);
  return {
    notifications: db.listNotifications({ limit: limit && Math.min(limit, MAX_NOTIFICATION_LIMIT), offset }),
    unread: db.unreadNotifications(),
  };
}

/** `{ids: [..]}` (numbers or a comma-separated string from a form) or `{all: true}`. */
export function markRead(body: unknown): Promise<daemon.MarkReadResult> {
  const b = body && typeof body === "object" ? (body as Record<string, unknown>) : {};
  if (b.all === true || b.all === "true") return daemon.notificationsMarkRead({ all: true });
  const raw = typeof b.ids === "string" ? b.ids.split(",") : b.ids;
  if (!Array.isArray(raw) || !raw.length) throw badRequest("Pass ids or all");
  return daemon.notificationsMarkRead({ ids: raw.map((id) => positiveInt(typeof id === "string" ? id.trim() : id, "id")) });
}

export function act(id: unknown, body: unknown): Promise<daemon.NotificationActResult> {
  const notificationId = positiveInt(id, "id");
  const verb = body && typeof body === "object" ? (body as Record<string, unknown>).verb : undefined;
  if (typeof verb !== "string" || !VERB_RE.test(verb)) throw badRequest("verb is required");
  return daemon.notificationsAct({ id: notificationId, verb });
}

// --- routes ---

function sendError(res: Response, err: unknown): void {
  if (err instanceof DaemonError) {
    res.status(err.status).json({ code: err.code, error: err.message });
    return;
  }
  console.error("[web] inbox route failed:", err);
  res.status(500).json({ code: "internal", error: "Internal error" });
}

/** JSON routes; mounted by createWebRoutes. */
export function createInboxRoutes(db: () => ReadDb): Router {
  const router = Router();
  const json = (fn: (req: Request) => unknown) => async (req: Request, res: Response) => {
    try {
      res.status(200).json(await fn(req));
    } catch (err) {
      sendError(res, err);
    }
  };
  router.get("/api/web/notifications", json((req) => listNotifications(db(), req.query as { limit?: unknown; offset?: unknown })));
  router.post("/api/web/notifications/read", json((req) => markRead(req.body)));
  router.post("/api/web/notifications/:id/act", json((req) => act(req.params.id, req.body)));
  return router;
}

/** Locals for views/web/inbox*.ejs. */
export function inboxLocals(db: ReadDb, shortTime: (ms: number, now?: number) => string) {
  const { notifications, unread } = listNotifications(db);
  return {
    notifications,
    unread,
    kindLabel,
    renderPlainText,
    shortTime,
    now: Date.now(),
    safeLink: (link: string | null) => (link && SAFE_LINK.test(link) ? link : null),
  };
}

/** HTML fragment routes; mounted by createFragmentRoutes with its error renderer. */
export function createInboxFragments(
  db: () => ReadDb,
  shortTime: (ms: number, now?: number) => string,
  handle: (fn: (req: Request, res: Response) => unknown) => (req: Request, res: Response) => Promise<void>,
): Router {
  const router = Router();
  const render = (res: Response) => res.render("web/inbox", { ...inboxLocals(db(), shortTime), oob: true });
  router.get("/web/inbox", handle((_req, res) => render(res)));
  router.post("/web/inbox/read", handle(async (req, res) => {
    await markRead(req.body);
    render(res);
  }));
  router.post("/web/inbox/:id/act", handle(async (req, res) => {
    await act(req.params.id, req.body);
    render(res);
  }));
  return router;
}
