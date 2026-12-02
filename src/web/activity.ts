// `GET /web/turns/:id/activity`: what a dashboard turn is doing, as JSON, for
// the live loader (while it runs) and the "Show work" trace (after). See
// activity.logic.ts for the sources. Files are read incrementally: the first
// request for a turn scans the transcript backwards to the turn's start, and
// later polls read only the bytes appended since.
//
// Env: CLAUDE_CONFIG_DIR (default ~/.claude) for the transcripts,
// AUGMENTAGENT_TOOL_AUDIT_LOG (default ~/.local/state/augmentagent/tool-audit.log).

import { promises as fs } from "node:fs";
import os from "node:os";
import path from "node:path";
import { Router, type Request, type Response } from "express";
import {
  SKEW_MS,
  auditActivity,
  parseNdjson,
  parseTs,
  phase,
  transcriptActivity,
  type TurnActivity,
} from "./activity.logic";
import type { ReadDb } from "./readDb";
import { liveBrowser, type LiveBrowser } from "./replay";
import { TURN_ID_RE, webReadDb } from "./routes";

const SESSION_ID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const CHUNK = 1024 * 1024;
/** Never scan further back than this for a turn's start. */
const MAX_SCAN = 48 * 1024 * 1024;
const MAX_CACHED = 16;
const MISSING_TTL_MS = 10_000;

function claudeHome(): string {
  return process.env.CLAUDE_CONFIG_DIR?.trim() || path.join(os.homedir(), ".claude");
}

function auditLogPath(): string {
  return (
    process.env.AUGMENTAGENT_TOOL_AUDIT_LOG?.trim() ||
    path.join(os.homedir(), ".local", "state", "augmentagent", "tool-audit.log")
  );
}

// --- transcript lookup ---

const transcriptPaths = new Map<string, { at: number; file: string | null }>();

/** `<claude home>/projects/<any>/<session>.jsonl`, or null. */
async function findTranscript(sessionId: string): Promise<string | null> {
  if (!SESSION_ID_RE.test(sessionId)) return null;
  const hit = transcriptPaths.get(sessionId);
  if (hit && (hit.file || Date.now() - hit.at < MISSING_TTL_MS)) return hit.file;
  const root = path.join(claudeHome(), "projects");
  let found: string | null = null;
  try {
    for (const dir of await fs.readdir(root)) {
      const file = path.join(root, dir, `${sessionId}.jsonl`);
      try {
        if ((await fs.stat(file)).isFile()) {
          found = file;
          break;
        }
      } catch {
        // not in this project folder
      }
    }
  } catch {
    found = null;
  }
  transcriptPaths.set(sessionId, { at: Date.now(), file: found });
  if (transcriptPaths.size > 500) transcriptPaths.delete(transcriptPaths.keys().next().value!);
  return found;
}

// --- incremental NDJSON tail ---

interface Tail {
  /** Byte offset just past the last complete line read. */
  end: number;
  lines: Record<string, unknown>[];
}

const tails = new Map<string, Tail>();

async function readRange(fh: fs.FileHandle, start: number, end: number): Promise<Buffer> {
  const buf = Buffer.alloc(end - start);
  let off = 0;
  while (off < buf.length) {
    const { bytesRead } = await fh.read(buf, off, buf.length - off, start + off);
    if (!bytesRead) break;
    off += bytesRead;
  }
  return buf.subarray(0, off);
}

/** The first parseable timestamp in `text` (lines with `tsKey`). */
function firstTs(text: string, tsKey: string): number | null {
  for (const line of text.split("\n")) {
    const m = new RegExp(`"${tsKey}":"([^"]+)"`).exec(line);
    if (m) {
      const ts = parseTs(m[1]);
      if (ts !== null) return ts;
    }
  }
  return null;
}

/**
 * Lines of `file` from (about) `sinceMs` on. The first call walks back in
 * 1 MB chunks until a line older than `sinceMs` shows up; later calls append.
 */
export async function tailSince(file: string, sinceMs: number, tsKey: string): Promise<Record<string, unknown>[]> {
  const key = `${file}|${sinceMs}`;
  let fh: fs.FileHandle;
  try {
    fh = await fs.open(file, "r");
  } catch {
    return [];
  }
  try {
    const size = (await fh.stat()).size;
    let tail = tails.get(key);
    if (tail && size < tail.end) tail = undefined; // rotated or truncated
    if (!tail) {
      let start = size;
      let text = "";
      while (start > 0 && size - start < MAX_SCAN) {
        const from = Math.max(0, start - CHUNK);
        text = (await readRange(fh, from, start)).toString("utf8") + text;
        start = from;
        // Drop the (possibly torn) first line unless at the start of the file.
        const body = start > 0 ? text.slice(text.indexOf("\n") + 1) : text;
        const ts = firstTs(body, tsKey);
        if (ts !== null && ts < sinceMs - SKEW_MS) break;
      }
      if (start > 0) {
        const nl = text.indexOf("\n");
        start += Buffer.byteLength(text.slice(0, nl + 1));
        text = text.slice(nl + 1);
      }
      const lastNl = text.lastIndexOf("\n");
      const complete = text.slice(0, lastNl + 1);
      tail = { end: start + Buffer.byteLength(complete), lines: parseNdjson(complete) };
    } else if (size > tail.end) {
      const text = (await readRange(fh, tail.end, size)).toString("utf8");
      const lastNl = text.lastIndexOf("\n");
      if (lastNl >= 0) {
        const complete = text.slice(0, lastNl + 1);
        tail.lines.push(...parseNdjson(complete));
        tail.end += Buffer.byteLength(complete);
      }
    }
    tails.delete(key);
    tails.set(key, tail);
    while (tails.size > MAX_CACHED) tails.delete(tails.keys().next().value!);
    return tail.lines;
  } finally {
    await fh.close();
  }
}

export function resetActivityCaches(): void {
  tails.clear();
  transcriptPaths.clear();
}

// --- the turn's activity ---

export interface ActivityView extends TurnActivity {
  turnId: string;
  status: string;
  createdAt: number;
  finishedAt: number | null;
  phase: string;
  browser: LiveBrowser | null;
}

export async function turnActivity(db: ReadDb, turnId: string): Promise<ActivityView | null> {
  const turn = db.getTurn(turnId);
  if (!turn) return null;
  const finishedAt = turn.status === "queued" || turn.status === "running" ? null : turn.finished_at ?? null;
  let activity: TurnActivity = { source: "none", model: null, steps: [], usage: null };
  let browser: LiveBrowser | null = null;
  if (turn.status !== "queued") {
    const startedAt = db.nativeTurnStartedAt(turn.thread_id, turnId);
    const session = startedAt === null ? null : db.nativeSession(turn.thread_id);
    if (startedAt !== null && session?.provider === "claude") {
      const file = await findTranscript(session.session_id);
      if (file) activity = transcriptActivity(await tailSince(file, startedAt, "timestamp"), startedAt, finishedAt);
    }
    if (!activity.steps.length) {
      const audit = auditActivity(await tailSince(auditLogPath(), turn.created_at, "ts"), turn.thread_id, turnId);
      if (audit.steps.length) activity = { ...audit, model: audit.model ?? activity.model, usage: activity.usage };
    }
    try {
      browser = await liveBrowser(turnId, turn.status === "running");
    } catch {
      // TabAgent unavailable or no recording.
    }
  }
  return {
    ...activity,
    turnId,
    status: turn.status,
    createdAt: turn.created_at,
    finishedAt,
    phase: phase(turn.status, activity),
    browser,
  };
}

/** Mount behind requireAuth. */
export function createActivityRoutes(opts: { readDb?: () => ReadDb } = {}): Router {
  const db = opts.readDb ?? webReadDb;
  const router = Router();
  router.get("/web/turns/:id/activity", async (req: Request, res: Response) => {
    const turnId = String(req.params.id);
    // no-cache, not no-store: polls revalidate with the ETag and get a 304 when nothing moved.
    res.set("Cache-Control", "private, no-cache");
    if (!TURN_ID_RE.test(turnId)) {
      res.status(404).json({ error: "no such turn" });
      return;
    }
    try {
      const view = await turnActivity(db(), turnId);
      if (!view) {
        res.status(404).json({ error: "no such turn" });
        return;
      }
      res.status(200).json(view);
    } catch (err) {
      console.error("[web] activity failed:", err instanceof Error ? err.message : "error");
      res.status(500).json({ error: "activity unavailable" });
    }
  });
  return router;
}
