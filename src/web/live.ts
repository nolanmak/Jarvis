// Live view of a running turn's TabAgent browser (#3090, TabAgent
// docs/specs/live-view.md LV8). `GET /web/turns/:id/live` is a server-sent
// event proxy: this server opens TabAgent's `GET /v1/live?run=web:<turn_id>`
// on the loopback bridge with the token `tabagent-tool` uses, and relays the
// stream. The browser only ever talks to this origin; the token and the
// bridge address never reach it, and frames are never logged or stored.
//
// Relayed events: `frame` (as TabAgent sent it), `step`, `status` and `end`
// (re-serialised with their documented fields only), and TabAgent's `: ping`
// and `: unchanged` comments. This proxy adds `note` (a short message the
// panel shows muted, never an error page) and ends the stream with
// `end {reason: "turn-finished"}` once the turn is no longer running.
//
// Env (same as the daemon's tabagent-tool): AUGMENTAGENT_TABAGENT_URL
// (default http://127.0.0.1:47615, loopback only) and
// AUGMENTAGENT_TABAGENT_TOKEN_FILE (default
// $XDG_CONFIG_HOME or ~/.config, then augmentagent/tabagent.token; an
// owner-only regular file).

import { promises as fs, constants as fsConstants } from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { Router, type Request, type Response } from "express";
import type { ReadDb } from "./readDb";
import { discordPrefix, listRecordings } from "./replay";
import { RUN_ID_RE, runIdForDiscord, runIdForTurn } from "./replay.logic";
import { TURN_ID_RE, webReadDb } from "./routes";

/** Frames per second the panel asks TabAgent for (it may send fewer). */
export const LIVE_FPS = 2;
const DEFAULT_URL = "http://127.0.0.1:47615";
const CONNECT_TIMEOUT_MS = 5_000;
const KEEPALIVE_MS = 15_000;
const TURN_POLL_MS = 2_000;
/** One SSE event from TabAgent; frames are at most 1.5 MB of base64. */
const MAX_EVENT_BYTES = 4 * 1024 * 1024;
const MAX_TOKEN_BYTES = 4096;

export interface Bridge {
  host: string;
  port: number;
  token: string;
}

/** Thrown when the bridge is not set up here; the message is shown as is. */
class BridgeUnavailable extends Error {}

/** `http://127.0.0.1:<port>` or `http://localhost:<port>`, nothing else. */
export function parseBridgeUrl(raw: string): { host: string; port: number } | null {
  let url: URL;
  try {
    url = new URL(raw.trim());
  } catch {
    return null;
  }
  const host = url.hostname;
  if (url.protocol !== "http:" || !(host === "127.0.0.1" || host === "localhost")) return null;
  if (!url.port || url.username || url.password || url.search || url.hash) return null;
  if (url.pathname !== "/" && url.pathname !== "") return null;
  return { host, port: Number(url.port) };
}

export function tokenFilePath(env: NodeJS.ProcessEnv = process.env): string {
  const explicit = env.AUGMENTAGENT_TABAGENT_TOKEN_FILE?.trim();
  if (explicit) return explicit;
  const xdg = env.XDG_CONFIG_HOME?.trim();
  const base = xdg && path.isAbsolute(xdg) ? xdg : path.join(env.HOME?.trim() || os.homedir(), ".config");
  return path.join(base, "augmentagent", "tabagent.token");
}

/** One token from an owner-owned, owner-only, regular, non-symlink file. */
async function readTokenFile(file: string): Promise<string> {
  let fh: fs.FileHandle;
  try {
    fh = await fs.open(file, fsConstants.O_RDONLY | fsConstants.O_NOFOLLOW);
  } catch {
    throw new BridgeUnavailable("TabAgent is not set up on this server");
  }
  try {
    const st = await fh.stat();
    const uid = typeof process.getuid === "function" ? process.getuid() : st.uid;
    if (!st.isFile() || st.uid !== uid || (st.mode & 0o077) !== 0 || st.size > MAX_TOKEN_BYTES) {
      throw new BridgeUnavailable("TabAgent's token file here is not private");
    }
    const token = (await fh.readFile("utf8")).trim();
    if (!token || /\s/.test(token)) throw new BridgeUnavailable("TabAgent's token file here is empty or malformed");
    return token;
  } finally {
    await fh.close();
  }
}

export async function resolveBridge(env: NodeJS.ProcessEnv = process.env): Promise<Bridge> {
  const raw = env.AUGMENTAGENT_TABAGENT_URL?.trim() || DEFAULT_URL;
  const addr = parseBridgeUrl(raw);
  if (!addr) throw new BridgeUnavailable("TabAgent's URL here is not a loopback address");
  return { ...addr, token: await readTokenFile(tokenFilePath(env)) };
}

// --- SSE parsing and relaying ---

export interface SseEvent {
  event: string;
  data: string;
}

/**
 * Incremental SSE parser. Feed it chunks; it calls `onEvent` per complete
 * event and `onComment` per comment line. Returns false when an event grew
 * past the size limit.
 */
export function sseParser(onEvent: (ev: SseEvent) => void, onComment: (text: string) => void) {
  let buf = "";
  let event = "";
  let data: string[] = [];
  let size = 0;
  return (chunk: string): boolean => {
    buf += chunk;
    let nl: number;
    while ((nl = buf.indexOf("\n")) >= 0) {
      let line = buf.slice(0, nl);
      buf = buf.slice(nl + 1);
      if (line.endsWith("\r")) line = line.slice(0, -1);
      if (line === "") {
        if (data.length) onEvent({ event: event || "message", data: data.join("\n") });
        event = "";
        data = [];
        size = 0;
        continue;
      }
      if (line.startsWith(":")) {
        onComment(line.slice(1).trim());
        continue;
      }
      const colon = line.indexOf(":");
      const field = colon < 0 ? line : line.slice(0, colon);
      let value = colon < 0 ? "" : line.slice(colon + 1);
      if (value.startsWith(" ")) value = value.slice(1);
      if (field === "event") event = value;
      else if (field === "data") {
        data.push(value);
        size += value.length;
      }
    }
    return size + buf.length <= MAX_EVENT_BYTES;
  };
}

function pick(obj: Record<string, unknown>, keys: string[]): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const k of keys) {
    const v = obj[k];
    if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") out[k] = v;
  }
  return out;
}

const RELAYED: Record<string, string[] | null> = {
  frame: null, // as is
  step: ["seq", "ts", "tool", "action", "outcome", "errorCode"],
  status: ["seq", "state", "reason"],
  end: ["seq", "reason"],
};

/** The SSE text to relay for one upstream event, or null to drop it. */
export function relayEvent(ev: SseEvent): string | null {
  const keys = RELAYED[ev.event];
  if (keys === undefined) return null;
  if (keys === null) {
    // A frame is relayed byte for byte; it must still be one JSON object.
    if (!ev.data.startsWith("{") || ev.data.includes("\n")) return null;
    return `event: frame\ndata: ${ev.data}\n\n`;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(ev.data);
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
  return `event: ${ev.event}\ndata: ${JSON.stringify(pick(parsed as Record<string, unknown>, keys))}\n\n`;
}

export interface LiveNote {
  code: string;
  text: string;
  /** The panel may try again later. */
  retry: boolean;
}

/** What the panel says for a refused upstream request. Never TabAgent's own text. */
export function noteForStatus(status: number): LiveNote {
  switch (status) {
    case 401:
      return { code: "unauthorized", text: "TabAgent refused Jarvis's token, so there is no live view.", retry: false };
    case 403:
      return { code: "disabled", text: "Live view is off in TabAgent (tabagent config live.enabled on).", retry: false };
    case 429:
      return { code: "busy", text: "Too many live viewers right now.", retry: true };
    case 501:
      return { code: "unsupported", text: "TabAgent's extension is too old for live view.", retry: false };
    default:
      return { code: "error", text: `TabAgent answered HTTP ${status}; no live view.`, retry: true };
  }
}

const OFFLINE: LiveNote = { code: "offline", text: "The browser is offline.", retry: true };

function noteText(note: LiveNote): string {
  return `event: note\ndata: ${JSON.stringify(note)}\n\n`;
}

export interface ProxyOptions {
  runId: string;
  /** True once the turn is over; polled while streaming. */
  finished?: () => boolean;
  pollMs?: number;
  keepaliveMs?: number;
  bridge?: () => Promise<Bridge>;
}

/** Stream the run's live view into `res` until it ends or the browser leaves. */
export async function proxyLive(_req: Request, res: Response, opts: ProxyOptions): Promise<void> {
  res.status(200).set({
    "Content-Type": "text/event-stream",
    "Cache-Control": "no-store, no-transform",
    Connection: "keep-alive",
    "X-Accel-Buffering": "no",
  });
  res.flushHeaders();
  // A dropped proxy stream is retried by the browser after this long.
  res.write("retry: 10000\n\n");

  let closed = false;
  let upstream: http.ClientRequest | null = null;
  const timers: NodeJS.Timeout[] = [];
  const finish = (tail?: string) => {
    if (closed) return;
    closed = true;
    for (const t of timers) clearInterval(t);
    if (upstream) upstream.destroy();
    if (tail) res.write(tail);
    res.end();
  };
  res.on("close", () => finish());

  if (opts.finished?.()) return finish(`event: end\ndata: ${JSON.stringify({ reason: "turn-finished" })}\n\n`);
  if (opts.finished) {
    timers.push(
      setInterval(() => {
        if (opts.finished!()) finish(`event: end\ndata: ${JSON.stringify({ reason: "turn-finished" })}\n\n`);
      }, opts.pollMs ?? TURN_POLL_MS),
    );
  }
  timers.push(setInterval(() => !closed && res.write(": ping\n\n"), opts.keepaliveMs ?? KEEPALIVE_MS));

  let bridge: Bridge;
  try {
    bridge = await (opts.bridge ?? resolveBridge)();
  } catch (err) {
    const text = err instanceof BridgeUnavailable ? err.message : "TabAgent is not set up on this server";
    return finish(noteText({ code: "unconfigured", text: `${text}.`, retry: false }));
  }
  if (closed) return;

  const query = new URLSearchParams({ run: opts.runId, fps: String(LIVE_FPS), format: "jpeg" });
  const up = http.request({
    host: bridge.host,
    port: bridge.port,
    method: "GET",
    path: `/v1/live?${query}`,
    headers: {
      Host: `${bridge.host}:${bridge.port}`,
      Authorization: `Bearer ${bridge.token}`,
      Accept: "text/event-stream",
      "x-tabagent-client": "jarvis-dashboard",
    },
    timeout: CONNECT_TIMEOUT_MS,
  });
  upstream = up;
  // Only the wait for the response may time out; the open stream has pings.
  up.on("timeout", () => up.destroy(new Error("timeout")));
  up.on("error", () => finish(noteText(OFFLINE)));
  up.on("response", (upRes) => {
    up.setTimeout(0);
    if (upRes.statusCode !== 200) {
      upRes.resume();
      return finish(noteText(noteForStatus(upRes.statusCode ?? 502)));
    }
    upRes.setEncoding("utf8");
    const feed = sseParser(
      (ev) => {
        const out = relayEvent(ev);
        if (!out || closed) return;
        if (ev.event === "end") return finish(out);
        res.write(out);
      },
      (comment) => {
        if (!closed && (comment === "ping" || comment === "unchanged")) res.write(`: ${comment}\n\n`);
      },
    );
    upRes.on("data", (chunk: string) => {
      if (!feed(chunk)) finish(noteText(OFFLINE));
    });
    // The bridge restarted or dropped us without an `end`.
    upRes.on("end", () => finish(noteText(OFFLINE)));
    upRes.on("error", () => finish(noteText(OFFLINE)));
  });
  up.end();
}

/** Mount behind requireAuth. */
export function createLiveRoutes(
  opts: { readDb?: () => ReadDb; bridge?: () => Promise<Bridge>; pollMs?: number; keepaliveMs?: number } = {},
): Router {
  const db = opts.readDb ?? webReadDb;
  const router = Router();
  router.get("/web/turns/:id/live", async (req: Request, res: Response) => {
    const turnId = String(req.params.id);
    const runId = TURN_ID_RE.test(turnId) ? runIdForTurn(turnId) : null;
    let turn: { status: string } | null = null;
    try {
      turn = runId ? db().getTurn(turnId) : null;
    } catch {
      turn = null;
    }
    if (!runId || !RUN_ID_RE.test(runId) || !turn) {
      res.status(404).type("text/plain").set("Cache-Control", "no-store").send("Not found");
      return;
    }
    const running = () => {
      try {
        const t = db().getTurn(turnId);
        return !!t && (t.status === "queued" || t.status === "running");
      } catch {
        return true; // a busy database is not the end of the turn
      }
    };
    await proxyLive(req, res, {
      runId,
      finished: () => !running(),
      pollMs: opts.pollMs,
      keepaliveMs: opts.keepaliveMs,
      bridge: opts.bridge,
    });
  });

  // A Discord message turn's browser (#3091), the page the Discord live
  // status links to. Run `discord:<message_id>`; there is no turn row, so the
  // stream ends on TabAgent's `end` (the turn's session ends with the turn).
  router.get("/web/discord-turns/:msg/live", async (req: Request, res: Response) => {
    const runId = runIdForDiscord(String(req.params.msg));
    if (!runId) {
      res.status(404).type("text/plain").set("Cache-Control", "no-store").send("Not found");
      return;
    }
    await proxyLive(req, res, { runId, keepaliveMs: opts.keepaliveMs, bridge: opts.bridge });
  });

  router.get("/web/discord-turns/:msg", async (req: Request, res: Response) => {
    const messageId = String(req.params.msg);
    const runId = runIdForDiscord(messageId);
    res.set("Cache-Control", "no-store");
    if (!runId) {
      res.status(404).type("text/plain").send("Not found");
      return;
    }
    // The live link from Discord shows the stream until the turn's recording
    // has ended; after that (or without ?live=1) the page is the replay.
    let live = req.query.live === "1";
    if (live) {
      try {
        const recs = await listRecordings(runId);
        const newest = recs[recs.length - 1];
        if (newest && newest.endedAt) live = false;
      } catch {
        // No recordings to go by: keep the live view.
      }
    }
    res.status(200).render("web/discord-turn", {
      live,
      prefix: discordPrefix(messageId),
      slot: `replay-discord-${messageId}`,
    });
  });
  return router;
}
