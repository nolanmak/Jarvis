// Browser replay for a dashboard turn (#2845). Jarvis tags every TabAgent
// request of a web turn with the run id `web:<turn_id>` (tabagent_tool.rs).
// This module finds that run's recordings with `tabagent recordings list`,
// reads each recording's manifest, steps and frames from S3 (presigned with
// `aws s3 presign`, fetched here) or from TabAgent's local recordings folder,
// and renders the turn's "Browser replay" fragment. The browser only ever
// talks to this origin: presigned URLs never leave the server and are never
// logged, so the bucket needs no CORS rule and the CSP no S3 host.
//
// Env (Legion `.env`): TABAGENT_BIN (default `tabagent` on PATH),
// TABAGENT_REPLAY_S3_PROFILE and TABAGENT_REPLAY_S3_REGION (passed to
// `aws`), TABAGENT_HOME (default ~/.tabagent). The bucket and prefix come
// from the s3Uri TabAgent reports for each upload.

import { execFile } from "node:child_process";
import { promises as fs } from "node:fs";
import os from "node:os";
import path from "node:path";
import { Router, type Request, type Response } from "express";
import {
  FRAME_FILE_RE,
  RECORDING_ID_RE,
  duration,
  frameFile,
  parseRecordingList,
  parseStepsJsonl,
  runIdForDiscord,
  runIdForTurn,
  stepRows,
  thumbnails,
  type Recording,
  type ReplayStep,
  type StepRow,
  type Thumb,
} from "./replay.logic";
import { TURN_ID_RE } from "./routes";

/** Presigned URLs live at most this long (≤ 15 min). */
export const PRESIGN_EXPIRES_S = 900;
const PRESIGN_REUSE_MS = 10 * 60_000;
const LIST_TTL_MS = 15_000;
/** A turn that finished this long ago will not grow new recordings. */
export const SETTLED_MS = 2 * 60_000;
const SETTLED_LIST_TTL_MS = 5 * 60_000;
const EXEC_TIMEOUT_MS = 15_000;
const FETCH_TIMEOUT_MS = 15_000;
const MAX_MANIFEST_BYTES = 256 * 1024;
const MAX_STEPS_BYTES = 4 * 1024 * 1024;
const MAX_FRAME_BYTES = 8 * 1024 * 1024;
const MAX_CACHED_RECORDINGS = 32;

/** A failure the owner sees inline; the message never holds a URL. */
export class ReplayError extends Error {
  constructor(message: string, readonly status = 502) {
    super(message);
    this.name = "ReplayError";
  }
}

function tabagentBin(): string {
  return process.env.TABAGENT_BIN?.trim() || "tabagent";
}

function recordingsRoot(): string {
  const home = process.env.TABAGENT_HOME?.trim() || path.join(os.homedir(), ".tabagent");
  return path.join(home, "recordings");
}

/** `--profile`/`--region` for `aws`, from env; values that could read as flags are ignored. */
function awsArgs(): string[] {
  const args: string[] = [];
  const opt = (flag: string, value: string | undefined) => {
    const v = value?.trim();
    if (v && /^[A-Za-z0-9][A-Za-z0-9_.+=@/-]*$/.test(v)) args.push(flag, v);
  };
  opt("--profile", process.env.TABAGENT_REPLAY_S3_PROFILE);
  opt("--region", process.env.TABAGENT_REPLAY_S3_REGION);
  return args;
}

/** First stderr line, without anything URL-shaped, for an inline message. */
function stderrLine(stderr: unknown): string {
  const line = String(stderr ?? "")
    .split("\n")
    .map((l) => l.trim())
    .find(Boolean);
  if (!line) return "";
  return `: ${line.replace(/\b[a-z][a-z0-9+.-]*:\/\/\S+/gi, "<url>").slice(0, 200)}`;
}

/** execFile, no shell. Rejects with a ReplayError naming `what`. */
function run(bin: string, args: string[], what: string): Promise<string> {
  return new Promise((resolve, reject) => {
    execFile(
      bin,
      args,
      { timeout: EXEC_TIMEOUT_MS, maxBuffer: 8 * 1024 * 1024, windowsHide: true },
      (err, stdout, stderr) => {
        if (!err) return resolve(String(stdout));
        const e = err as NodeJS.ErrnoException & { killed?: boolean };
        if (e.code === "ENOENT") return reject(new ReplayError(`${what} is not installed on this server`));
        if (e.killed) return reject(new ReplayError(`${what} took too long`));
        if (/unknown command or tool "recordings"/i.test(String(stderr))) {
          return reject(new ReplayError(`${what} on this server is too old for replays (needs \`tabagent recordings\`)`));
        }
        reject(new ReplayError(`${what} failed${stderrLine(stderr)}`));
      },
    );
  });
}

// --- caches (process-wide; reset by tests) ---

const lists = new Map<string, { at: number; ttl: number; value: Promise<Recording[]> }>();
const presigned = new Map<string, { at: number; url: string }>();
const loaded = new Map<string, LoadedRecording>();

export function resetReplayCaches(): void {
  lists.clear();
  presigned.clear();
  loaded.clear();
}

/** The run's recordings, oldest first. Results (and failures) are reused briefly. */
export function listRecordings(runId: string, settled = false, ttlMs?: number): Promise<Recording[]> {
  const now = Date.now();
  const hit = lists.get(runId);
  const ttl = ttlMs ?? (settled ? SETTLED_LIST_TTL_MS : LIST_TTL_MS);
  if (hit && now - hit.at < Math.min(hit.ttl, ttl)) return hit.value;
  const value = run(tabagentBin(), ["recordings", "list", "--run", runId, "--json"], "TabAgent").then((out) =>
    parseRecordingList(out, runId),
  );
  lists.set(runId, { at: now, ttl, value });
  if (lists.size > 500) lists.delete(lists.keys().next().value!);
  return value;
}

// Each `aws` is a full CLI process; a strip of thumbnails must not start dozens at once.
const MAX_AWS = 4;
let awsRunning = 0;
const awsQueue: Array<() => void> = [];

async function limitedAws(args: string[]): Promise<string> {
  // A finishing call hands its slot straight to the next waiter.
  if (awsRunning >= MAX_AWS) await new Promise<void>((resolve) => awsQueue.push(resolve));
  else awsRunning++;
  try {
    return await run("aws", args, "AWS CLI");
  } finally {
    const next = awsQueue.shift();
    if (next) next();
    else awsRunning--;
  }
}

async function presign(uri: string): Promise<string> {
  const now = Date.now();
  const hit = presigned.get(uri);
  if (hit && now - hit.at < PRESIGN_REUSE_MS) return hit.url;
  const out = await limitedAws(["s3", "presign", uri, "--expires-in", String(PRESIGN_EXPIRES_S), ...awsArgs()]);
  const url = out.trim();
  // https, or plain http to a loopback endpoint (a local S3-compatible store).
  if (!/^(https:\/\/|http:\/\/(127\.0\.0\.1|localhost)(:\d+)?\/)\S+$/.test(url)) throw new ReplayError("AWS CLI returned something other than a presigned URL");
  presigned.set(uri, { at: now, url });
  if (presigned.size > 2000) presigned.delete(presigned.keys().next().value!);
  return url;
}

async function fetchS3(uri: string, max: number): Promise<Buffer> {
  const url = await presign(uri);
  let res: globalThis.Response;
  try {
    res = await fetch(url, { redirect: "error", signal: AbortSignal.timeout(FETCH_TIMEOUT_MS) });
  } catch {
    throw new ReplayError("S3 did not answer");
  }
  if (res.status === 403) throw new ReplayError("S3 refused access (check the AWS profile's read access to the replay prefix)");
  if (res.status === 404) throw new ReplayError("not found in S3", 404);
  if (!res.ok) throw new ReplayError(`S3 answered HTTP ${res.status}`);
  if (Number(res.headers.get("content-length") ?? 0) > max) throw new ReplayError("file in S3 is too large");
  const data = Buffer.from(await res.arrayBuffer());
  if (data.length > max) throw new ReplayError("file in S3 is too large");
  return data;
}

const RELATIVE_RE = /^(manifest\.json|steps\.jsonl|frames\/\d{6}\.jpg)$/;

/** A file of a recording folder under TabAgent's recordings root, never outside it. */
async function readLocal(rec: Recording, rel: string, max: number): Promise<Buffer> {
  if (!rec.dir) throw new ReplayError("no copy on this server", 404);
  let root: string;
  let dir: string;
  let file: string;
  try {
    root = await fs.realpath(recordingsRoot());
    dir = await fs.realpath(rec.dir);
  } catch {
    throw new ReplayError("no copy on this server", 404);
  }
  if (!dir.startsWith(root + path.sep) || path.basename(dir) !== rec.id) {
    throw new ReplayError("recording is outside TabAgent's recordings folder", 404);
  }
  try {
    file = await fs.realpath(path.join(dir, rel));
  } catch {
    throw new ReplayError("file is missing on this server", 404);
  }
  if (!file.startsWith(dir + path.sep)) throw new ReplayError("file is outside the recording", 404);
  const stat = await fs.stat(file);
  if (!stat.isFile() || stat.size > max) throw new ReplayError("file on this server is unreadable or too large");
  return fs.readFile(file);
}

interface FileRead {
  data: Buffer;
  /** Set when S3 failed and the local copy was used. */
  fallback?: string;
}

/** S3 for an uploaded recording, else (or when S3 fails) the copy on this server. */
async function readRecordingFile(rec: Recording, rel: string, max: number): Promise<FileRead> {
  if (!RELATIVE_RE.test(rel)) throw new ReplayError("not a recording file", 404);
  if (!rec.s3Uri) return { data: await readLocal(rec, rel, max) };
  try {
    return { data: await fetchS3(rec.s3Uri + rel, max) };
  } catch (err) {
    const why = err instanceof ReplayError ? err.message : "S3 read failed";
    try {
      return { data: await readLocal(rec, rel, max), fallback: why };
    } catch {
      throw err instanceof ReplayError ? err : new ReplayError(why);
    }
  }
}

export interface LoadedRecording {
  manifest: Record<string, unknown>;
  steps: ReplayStep[];
  source: "s3" | "local";
  fallback?: string;
}

async function loadRecording(rec: Recording): Promise<LoadedRecording> {
  const key = `${rec.id} ${rec.s3Uri ?? "local"}`;
  const hit = loaded.get(key);
  if (hit) return hit;
  const m = await readRecordingFile(rec, "manifest.json", MAX_MANIFEST_BYTES);
  let manifest: unknown;
  try {
    manifest = JSON.parse(m.data.toString("utf8"));
  } catch {
    throw new ReplayError("manifest.json is not valid JSON");
  }
  if (!manifest || typeof manifest !== "object" || (manifest as { recordingId?: unknown }).recordingId !== rec.id) {
    throw new ReplayError("manifest.json does not match the recording");
  }
  const s = await readRecordingFile(rec, "steps.jsonl", MAX_STEPS_BYTES);
  const result: LoadedRecording = {
    manifest: manifest as Record<string, unknown>,
    steps: parseStepsJsonl(s.data.toString("utf8")),
    source: m.fallback || s.fallback || !rec.s3Uri ? "local" : "s3",
    fallback: m.fallback ?? s.fallback,
  };
  // Finished recordings never change; S3 copies are complete once listed.
  if (rec.endedAt && !result.fallback) {
    loaded.set(key, result);
    if (loaded.size > MAX_CACHED_RECORDINGS) loaded.delete(loaded.keys().next().value!);
  }
  return result;
}

export interface ReplayView {
  rec: Recording;
  error?: string;
  note?: string;
  rows: StepRow[];
  thumbs: Thumb[];
  frameBase: string;
  /** What the player mounts with: the manifest and steps, frames from frameBase. */
  player?: { manifest: Record<string, unknown>; steps: ReplayStep[] };
}

/** A dashboard turn's pages: `/web/turns/<id>`. */
function turnPrefix(turnId: string): string {
  return `/web/turns/${encodeURIComponent(turnId)}`;
}

/** A Discord turn's pages (#3091): `/web/discord-turns/<message_id>`. */
export function discordPrefix(messageId: string): string {
  return `/web/discord-turns/${encodeURIComponent(messageId)}`;
}

function frameBase(prefix: string, recId: string): string {
  return `${prefix}/replay/${recId}/frames/`;
}

/** The turn's replay views; `error` when the recordings could not be listed at all. */
export async function turnReplay(
  turnId: string,
  settled: boolean,
): Promise<{ views: ReplayView[]; error?: string; final: boolean }> {
  const runId = runIdForTurn(turnId);
  if (!runId) return { views: [], final: true };
  return runReplay(runId, turnPrefix(turnId), settled);
}

/** A run's replay views, with frame URLs under `prefix`. */
export async function runReplay(
  runId: string,
  prefix: string,
  settled: boolean,
): Promise<{ views: ReplayView[]; error?: string; final: boolean }> {
  let recordings: Recording[];
  try {
    recordings = await listRecordings(runId, settled);
  } catch (err) {
    return { views: [], error: replayMessage(err), final: false };
  }
  const views = await Promise.all(
    recordings.map(async (rec): Promise<ReplayView> => {
      const base: ReplayView = { rec, rows: [], thumbs: [], frameBase: frameBase(prefix, rec.id) };
      try {
        const r = await loadRecording(rec);
        return {
          ...base,
          rows: stepRows(r.steps),
          thumbs: thumbnails(r.steps),
          player: { manifest: r.manifest, steps: r.steps },
          note: r.fallback
            ? `S3: ${r.fallback}. Showing the copy on this server.`
            : r.source === "local" && rec.uploadFailed
              ? "Upload to S3 failed. Showing the copy on this server."
              : undefined,
        };
      } catch (err) {
        return { ...base, error: replayMessage(err) };
      }
    }),
  );
  // Settled, finished and readable: the fragment can stay put across log refreshes.
  const final = settled && views.every((v) => !v.error && v.rec.endedAt);
  return { views, final };
}

/** How often the live view looks for a new recording while a turn runs. */
const LIVE_LIST_TTL_MS = 3_000;

export interface LiveBrowser {
  /** The newest frame of the newest recording, served by the frame route. */
  frameUrl: string | null;
  /** Host and path of the page the last step ran on. */
  where: string;
  /** The last step, `act.click · submit`. */
  label: string;
  outcome: string;
  ts: number;
  steps: number;
  recording: boolean;
}

/**
 * The turn's browser right now (#activity): the latest step and the latest
 * frame of its newest TabAgent recording, or null when it has none.
 */
export async function liveBrowser(turnId: string, running: boolean): Promise<LiveBrowser | null> {
  const runId = runIdForTurn(turnId);
  if (!runId) return null;
  const recordings = await listRecordings(runId, !running, running ? LIVE_LIST_TTL_MS : undefined);
  const rec = recordings[recordings.length - 1];
  if (!rec) return null;
  const { steps } = await loadRecording(rec);
  const rows = stepRows(steps);
  const last = rows[rows.length - 1];
  const framed = [...steps].reverse().find((st) => frameFile(st.frame));
  const file = framed ? frameFile(framed.frame) : null;
  return {
    frameUrl: file ? frameBase(turnPrefix(turnId), rec.id) + file : null,
    where: last?.where ?? "",
    label: last?.label ?? "",
    outcome: last?.outcome ?? "ok",
    ts: last?.ts ?? Date.parse(rec.startedAt),
    steps: steps.length,
    recording: !rec.endedAt,
  };
}

function replayMessage(err: unknown): string {
  if (err instanceof ReplayError) return err.message;
  if (err instanceof Error && /JSON|list/.test(err.message)) return err.message;
  return "something went wrong";
}

function timeOfDay(ms: number): string {
  return new Date(ms).toLocaleTimeString("en-US", { hour: "numeric", minute: "2-digit", second: "2-digit" });
}

/**
 * `GET /web/turns/:id/replay` (the turn's lazy "Browser replay" fragment) and
 * `GET /web/turns/:id/replay/:rec/frames/:file` (one frame). Mount behind
 * requireAuth. Failures render inline in the fragment, never as an error page.
 */
export function createReplayRoutes(): Router {
  const router = Router();

  // The fragment for one run: `slot` is its element id, `prefix` its pages.
  async function fragment(req: Request, res: Response, run: { runId: string; slot: string; prefix: string } | null) {
    res.set("Cache-Control", "no-store");
    if (!run) {
      res.status(200).render("web/replay", { slot: null, views: [], error: null, final: true, duration, timeOfDay });
      return;
    }
    const { slot } = run;
    const settled = req.query.settled === "1";
    try {
      const { views, error, final } = await runReplay(run.runId, run.prefix, settled);
      // Nothing recorded for a settled turn: keep the empty slot too.
      const keep = final || (settled && !error && views.length === 0);
      res.status(200).render("web/replay", { slot, views, error: error ?? null, final: keep, duration, timeOfDay });
    } catch (err) {
      console.error("[web] replay fragment failed:", err instanceof Error ? err.name : "error");
      res.status(200).render("web/replay", {
        slot,
        views: [],
        error: "something went wrong",
        final: false,
        duration,
        timeOfDay,
      });
    }
  }

  async function frame(req: Request, res: Response, runId: string | null) {
    const recId = String(req.params.rec);
    const file = String(req.params.file);
    if (!runId || !RECORDING_ID_RE.test(recId) || !FRAME_FILE_RE.test(file)) {
      res.status(404).type("text/plain").send("Not found");
      return;
    }
    try {
      const rec = (await listRecordings(runId)).find((r) => r.id === recId);
      if (!rec) throw new ReplayError("no such recording", 404);
      const { data } = await readRecordingFile(rec, `frames/${file}`, MAX_FRAME_BYTES);
      res.status(200).type("image/jpeg").set("Cache-Control", "private, max-age=3600").send(data);
    } catch (err) {
      const status = err instanceof ReplayError ? err.status : 502;
      res.status(status).type("text/plain").set("Cache-Control", "no-store").send(replayMessage(err));
    }
  }

  const turnRun = (req: Request) => {
    const turnId = String(req.params.id);
    const runId = TURN_ID_RE.test(turnId) ? runIdForTurn(turnId) : null;
    return runId ? { runId, slot: `replay-${turnId}`, prefix: turnPrefix(turnId) } : null;
  };
  const discordRun = (req: Request) => {
    const messageId = String(req.params.msg);
    const runId = runIdForDiscord(messageId);
    return runId ? { runId, slot: `replay-discord-${messageId}`, prefix: discordPrefix(messageId) } : null;
  };

  router.get("/web/turns/:id/replay", (req, res) => fragment(req, res, turnRun(req)));
  router.get("/web/turns/:id/replay/:rec/frames/:file", (req, res) => frame(req, res, turnRun(req)?.runId ?? null));
  // A Discord message turn's browser (#3091), tagged `discord:<message_id>`.
  router.get("/web/discord-turns/:msg/replay", (req, res) => fragment(req, res, discordRun(req)));
  router.get("/web/discord-turns/:msg/replay/:rec/frames/:file", (req, res) => frame(req, res, discordRun(req)?.runId ?? null));

  return router;
}
