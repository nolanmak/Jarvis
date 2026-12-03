// #3232 — web push for the app's Inbox thread. The daemon mirrors owner-facing
// notices (flags, alerts, autonomy/trust notices) into the Inbox; this module
// turns each new Inbox row into a push notification on every subscribed device.

export const INBOX_THREAD_ID = "00000000-0000-7000-8000-000000000001";

const BODY_MAX = 180;

export interface PushPayload {
  title: string;
  body: string;
  url: string;
  tag?: string;
}

export interface PushSubscriptionLike {
  endpoint: string;
  keys: { p256dh: string; auth: string };
}

function plain(line: string): string {
  return line
    .replace(/\[([^\]]+)\]\(([^)]+)\)/g, "$1")
    .replace(/`([^`]*)`/g, "$1")
    .replace(/\*\*([^*]+)\*\*/g, "$1")
    .replace(/__([^_]+)__/g, "$1")
    .replace(/\*([^*]+)\*/g, "$1")
    .replace(/~~([^~]+)~~/g, "$1")
    .replace(/^\s*(?:#{1,6}\s+|>\s?|[-*+]\s+)/, "")
    .replace(/\s+/g, " ")
    .trim();
}

export function inboxPayload(text: string, tag?: string): PushPayload {
  let body = text.split(/\r?\n/).map(plain).filter(Boolean).join(" · ");
  if (body.length > BODY_MAX) body = body.slice(0, BODY_MAX - 1).trimEnd() + "…";
  const payload: PushPayload = { title: "Jarvis", body, url: `/?thread=${INBOX_THREAD_ID}` };
  if (tag) payload.tag = tag;
  return payload;
}

export interface PushDeps {
  subscriptions(): PushSubscriptionLike[];
  remove(endpoint: string): void;
  send(sub: PushSubscriptionLike, payload: string): Promise<unknown>;
}

export async function pushToAll(deps: PushDeps, payload: PushPayload) {
  const json = JSON.stringify(payload);
  const result = { sent: 0, removed: 0, failed: 0 };
  for (const sub of deps.subscriptions()) {
    try {
      await deps.send(sub, json);
      result.sent++;
    } catch (err) {
      const status = (err as { statusCode?: number }).statusCode;
      if (status === 404 || status === 410) {
        deps.remove(sub.endpoint);
        result.removed++;
      } else {
        result.failed++;
      }
    }
  }
  return result;
}

export interface InboxRow {
  seq: number;
  text: string;
}

export interface PollerDeps {
  maxSeq(): number;
  after(seq: number): InboxRow[];
  notify(payload: PushPayload): Promise<unknown>;
}

// The first tick only records where the Inbox stands, so a dashboard restart
// never re-sends the backlog. Each later tick pushes rows past the cursor in
// order and advances the cursor per row, so a failing push is not retried in
// a loop and a crash mid-batch resumes after the last row sent.
export function createInboxPoller(deps: PollerDeps) {
  let cursor: number | null = null;
  let running = false;
  return {
    async tick(): Promise<void> {
      if (running) return;
      running = true;
      try {
        if (cursor === null) {
          cursor = deps.maxSeq();
          return;
        }
        for (const row of deps.after(cursor)) {
          cursor = row.seq;
          try {
            await deps.notify(inboxPayload(row.text, `inbox-${row.seq}`));
          } catch (err) {
            console.warn("[inbox-push] notify failed:", (err as Error).message);
          }
        }
      } finally {
        running = false;
      }
    },
  };
}

export interface VapidConfig {
  publicKey: string;
  privateKey: string;
  subject: string;
}

export function vapidFromEnv(env: NodeJS.ProcessEnv | Record<string, string | undefined>): VapidConfig | null {
  const publicKey = env.VAPID_PUBLIC_KEY?.trim();
  const privateKey = env.VAPID_PRIVATE_KEY?.trim();
  if (!publicKey || !privateKey) return null;
  return { publicKey, privateKey, subject: env.VAPID_SUBJECT?.trim() || "https://jarvis.local" };
}

export interface WebPushLike {
  setVapidDetails(subject: string, publicKey: string, privateKey: string): void;
  sendNotification(sub: PushSubscriptionLike, payload: string, options?: { TTL?: number }): Promise<unknown>;
}

export interface StartDeps {
  env: NodeJS.ProcessEnv | Record<string, string | undefined>;
  webpush: WebPushLike;
  readDb: { inboxMaxSeq(): number; inboxNoticesAfter(seq: number): InboxRow[] };
  subscriptions(): PushSubscriptionLike[];
  remove(endpoint: string): void;
  /** Poll period; 0 means no timer (tests drive tick()). */
  intervalMs?: number;
}

const POLL_MS = 5_000;
// A notice older than a day is stale; the push service may drop it after that.
const PUSH_TTL_SECONDS = 24 * 60 * 60;

/** Starts pushing new Inbox notices; null (and nothing started) without VAPID keys. */
export function startInboxPush(deps: StartDeps): { tick(): Promise<void>; stop(): void } | null {
  const vapid = vapidFromEnv(deps.env);
  if (!vapid) return null;
  deps.webpush.setVapidDetails(vapid.subject, vapid.publicKey, vapid.privateKey);
  const poller = createInboxPoller({
    maxSeq: () => deps.readDb.inboxMaxSeq(),
    after: (seq) => deps.readDb.inboxNoticesAfter(seq),
    notify: async (payload) => {
      const r = await pushToAll(
        {
          subscriptions: deps.subscriptions,
          remove: deps.remove,
          send: (sub, json) => deps.webpush.sendNotification(sub, json, { TTL: PUSH_TTL_SECONDS }),
        },
        payload,
      );
      if (r.failed) console.warn(`[inbox-push] ${r.failed} device(s) failed; ${r.sent} sent`);
    },
  });
  const tick = () =>
    poller.tick().catch((err) => console.warn("[inbox-push] poll failed:", (err as Error).message));
  const period = deps.intervalMs ?? POLL_MS;
  const timer = period > 0 ? setInterval(tick, period) : null;
  timer?.unref();
  void tick();
  return {
    tick,
    stop: () => {
      if (timer) clearInterval(timer);
    },
  };
}
