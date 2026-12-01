// Browser replay for a dashboard turn (#2845). Pure helpers: the run id of a
// turn, validation of `tabagent recordings list --json` output (TabAgent's
// docs/recording-format.md, formatVersion 1), steps.jsonl parsing and the
// rows the turn view renders. Everything from TabAgent is untrusted input.

/** TabAgent's run id format. */
export const RUN_ID_RE = /^[A-Za-z0-9:_-]{1,128}$/;
/** Recording ids are `r-` + 8 to 32 lowercase hex/alphanumerics. */
export const RECORDING_ID_RE = /^r-[a-z0-9]{8,32}$/;
/** The only frame names a recording may reference. */
export const FRAME_FILE_RE = /^\d{6}\.jpg$/;
const FRAME_NAME_RE = /^frames\/(\d{6}\.jpg)$/;
// Bucket naming rules (lowercase, digits, dots, hyphens; 3 to 63 chars) and
// a normalised prefix: TabAgent never writes `.`/`..` segments or a leading slash.
const S3_BUCKET = "[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]";
const S3_PREFIX_SEGMENT = "[A-Za-z0-9!_.*'()-]+";

/** The run id Jarvis sends for a web turn: the dashboard's turn ref. */
export function runIdForTurn(turnId: string): string | null {
  const run = `web:${turnId}`;
  return RUN_ID_RE.test(run) ? run : null;
}

/**
 * The run id Jarvis sends for a Discord message turn (#3091):
 * `discord:<message_id>`, the id being a Discord snowflake.
 */
export function runIdForDiscord(messageId: string): string | null {
  return /^\d{1,20}$/.test(messageId) ? `discord:${messageId}` : null;
}

export interface Recording {
  id: string;
  runId: string;
  runLabel: string | null;
  startedAt: string;
  endedAt: string | null;
  steps: number;
  frames: number;
  maskFailed: boolean;
  dir: string | null;
  /** `s3://bucket/prefix/runs/<runId>/<id>/`, only for an uploaded recording. */
  s3Uri: string | null;
  uploadFailed: boolean;
}

function str(v: unknown): string | null {
  return typeof v === "string" ? v : null;
}

function count(v: unknown): number {
  return typeof v === "number" && Number.isSafeInteger(v) && v >= 0 ? v : 0;
}

function escapeRe(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** The S3 folder of an uploaded recording of `runId`, or null when it does not have the documented shape. */
export function validS3Uri(raw: unknown, runId: string, recordingId: string): string | null {
  if (typeof raw !== "string") return null;
  const re = new RegExp(
    `^s3://${S3_BUCKET}/(?:${S3_PREFIX_SEGMENT}/)*runs/${escapeRe(runId)}/${escapeRe(recordingId)}/$`,
  );
  return re.test(raw) && !/\/\.{1,2}\//.test(raw) ? raw : null;
}

/**
 * Recordings of `runId` from `tabagent recordings list --run <runId> --json`.
 * Entries that are malformed or belong to another run are dropped.
 */
export function parseRecordingList(stdout: string, runId: string): Recording[] {
  let raw: unknown;
  try {
    raw = JSON.parse(stdout);
  } catch {
    throw new Error("TabAgent returned something other than JSON");
  }
  if (!Array.isArray(raw)) throw new Error("TabAgent returned something other than a list");
  const out: Recording[] = [];
  for (const item of raw) {
    if (!item || typeof item !== "object") continue;
    const r = item as Record<string, unknown>;
    const id = str(r.id);
    if (!id || !RECORDING_ID_RE.test(id) || r.runId !== runId) continue;
    const upload = r.upload && typeof r.upload === "object" ? (r.upload as Record<string, unknown>) : null;
    const dir = str(r.dir);
    out.push({
      id,
      runId,
      runLabel: str(r.runLabel),
      startedAt: str(r.startedAt) ?? "",
      endedAt: str(r.endedAt),
      steps: count(r.steps),
      frames: count(r.frames),
      maskFailed: r.maskFailed === true,
      dir: dir && dir.startsWith("/") ? dir : null,
      s3Uri: upload?.state === "uploaded" ? validS3Uri(upload.s3Uri, runId, id) : null,
      uploadFailed: upload?.state === "failed",
    });
  }
  // Oldest first, the order the turn used the browser.
  return out.sort((a, b) => a.startedAt.localeCompare(b.startedAt));
}

export interface ReplayStep {
  seq: number;
  ts: number;
  url: string;
  tool: string;
  action?: string;
  outcome: string;
  errorCode?: string;
  ms: number;
  frame?: string;
  notRecorded?: string;
  frameSkipped?: string;
}

/** steps.jsonl lines in seq order. A torn or malformed line is skipped. */
export function parseStepsJsonl(text: string): ReplayStep[] {
  const steps: ReplayStep[] = [];
  for (const line of text.split("\n")) {
    if (!line.trim()) continue;
    let s: Record<string, unknown>;
    try {
      s = JSON.parse(line);
    } catch {
      continue;
    }
    if (!s || typeof s !== "object" || typeof s.seq !== "number" || typeof s.tool !== "string") continue;
    const step: ReplayStep = {
      seq: s.seq,
      ts: count(s.ts),
      url: str(s.url) ?? "",
      tool: s.tool.slice(0, 64),
      outcome: str(s.outcome) ?? "ok",
      ms: count(s.ms),
    };
    for (const key of ["action", "errorCode", "notRecorded", "frameSkipped"] as const) {
      const v = str(s[key]);
      if (v) step[key] = v.slice(0, 64);
    }
    const frame = str(s.frame);
    if (frame && FRAME_NAME_RE.test(frame)) step.frame = frame;
    steps.push(step);
  }
  return steps.sort((a, b) => a.seq - b.seq);
}

/** `frames/000003.jpg` → `000003.jpg`, or null for any other name. */
export function frameFile(name: string | undefined): string | null {
  const m = name ? FRAME_NAME_RE.exec(name) : null;
  return m ? m[1] : null;
}

export interface StepRow {
  index: number;
  seq: number;
  /** `act.click · submit`. */
  label: string;
  /** Host and path of the page. */
  where: string;
  outcome: "ok" | "error" | "denied" | "other";
  detail: string;
  ts: number;
  ms: number;
}

function where(url: string): string {
  try {
    const u = new URL(url);
    return u.host + (u.pathname === "/" ? "" : u.pathname);
  } catch {
    return url;
  }
}

/** One row per step for the step list. */
export function stepRows(steps: ReplayStep[]): StepRow[] {
  return steps.map((s, index) => {
    const outcome = s.outcome === "ok" || s.outcome === "error" || s.outcome === "denied" ? s.outcome : "other";
    const notes: string[] = [];
    if (s.errorCode) notes.push(s.errorCode);
    if (s.notRecorded) notes.push(`not recorded (${s.notRecorded})`);
    return {
      index,
      seq: s.seq,
      label: s.action ? `${s.tool} · ${s.action}` : s.tool,
      where: where(s.url),
      outcome,
      detail: notes.join(", "),
      ts: s.ts,
      ms: s.ms,
    };
  });
}

export interface Thumb {
  /** The first step showing this frame (what a click seeks to). */
  index: number;
  seq: number;
  file: string;
}

/** Distinct frames in step order, at most `limit`. */
export function thumbnails(steps: ReplayStep[], limit = 60): Thumb[] {
  const seen = new Set<string>();
  const out: Thumb[] = [];
  steps.forEach((s, index) => {
    const file = frameFile(s.frame);
    if (!file || seen.has(file) || out.length >= limit) return;
    seen.add(file);
    out.push({ index, seq: s.seq, file });
  });
  return out;
}

/** "1.2 s", "340 ms". */
export function duration(ms: number): string {
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)} s` : `${ms} ms`;
}
