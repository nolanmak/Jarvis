// Live activity for a dashboard turn: what the agent is doing while the owner
// waits (thinking, each tool call and its result, interim notes, tokens).
// Pure helpers over two sources, both untrusted input:
//
//  - the native Claude session transcript (`~/.claude/projects/*/<id>.jsonl`)
//    of the thread's bound session: the richest source, with in-flight tool
//    calls, thinking time and token usage;
//  - Jarvis's tool-audit log (`tool-audit.log`, NDJSON, one record per
//    finished tool call, session id `web:<thread>:<turn>`): the fallback for
//    Codex and for turns that took the legacy route.
//
// Every string that reaches the page is trimmed here and rendered as text.

export type StepKind = "tool" | "thought" | "note";
export type StepStatus = "running" | "ok" | "error";
export type ToolGroup = "browser" | "memory" | "file" | "shell" | "web" | "mail" | "agent" | "tool";

export interface ActivityStep {
  id: string;
  kind: StepKind;
  status: StepStatus;
  /** ms epoch the step started (a tool call) or was written (a note). */
  at: number;
  endAt: number | null;
  title: string;
  group: ToolGroup | null;
  /** One-line summary of the call's input, or the note's text. */
  detail: string;
  /** Trimmed result preview. */
  result: string;
}

export interface ActivityUsage {
  /** Output tokens across the turn's model calls. */
  output: number;
  /** The latest prompt size (input + cache), i.e. how full the context is. */
  context: number;
  calls: number;
}

export interface TurnActivity {
  source: "transcript" | "audit" | "none";
  model: string | null;
  steps: ActivityStep[];
  usage: ActivityUsage | null;
}

export const MAX_STEPS = 120;
const MAX_DETAIL = 220;
const MAX_RESULT = 700;
const MAX_NOTE = 600;
/** Clock skew allowed between the web_turns row and transcript timestamps. */
export const SKEW_MS = 3_000;

type Json = Record<string, unknown>;

function obj(v: unknown): Json | null {
  return v && typeof v === "object" && !Array.isArray(v) ? (v as Json) : null;
}

function str(v: unknown): string | null {
  return typeof v === "string" ? v : null;
}

function clip(text: string, max: number): string {
  const t = text.replace(/\s+/g, " ").trim();
  return t.length > max ? `${t.slice(0, max - 1)}…` : t;
}

/** Keeps line breaks (results read better with them), trims each line's run of blanks. */
function clipBlock(text: string, max: number): string {
  const t = text.replace(/\r/g, "").replace(/\n{3,}/g, "\n\n").trim();
  return t.length > max ? `${t.slice(0, max - 1)}…` : t;
}

export function parseTs(v: unknown): number | null {
  if (typeof v === "number" && Number.isFinite(v)) return v;
  if (typeof v !== "string") return null;
  const ms = Date.parse(v);
  return Number.isFinite(ms) ? ms : null;
}

const SERVER_LABELS: Record<string, [string, ToolGroup]> = {
  tabagent: ["Browser", "browser"],
  "claude-in-chrome": ["Browser", "browser"],
  memory: ["Memory", "memory"],
  jarvis: ["Jarvis", "tool"],
  gmail: ["Gmail", "mail"],
  gws: ["Workspace", "mail"],
};

const BUILTIN: Record<string, [string, ToolGroup]> = {
  Bash: ["Shell", "shell"],
  Read: ["Read file", "file"],
  Write: ["Write file", "file"],
  Edit: ["Edit file", "file"],
  MultiEdit: ["Edit file", "file"],
  Grep: ["Search files", "file"],
  Glob: ["Find files", "file"],
  WebSearch: ["Web search", "web"],
  WebFetch: ["Fetch page", "web"],
  Task: ["Subagent", "agent"],
  Agent: ["Subagent", "agent"],
  TodoWrite: ["Plan", "agent"],
};

function words(s: string): string {
  return s.replace(/[_.]+/g, " ").replace(/([a-z])([A-Z])/g, "$1 $2").trim().toLowerCase();
}

/** `mcp__tabagent__act_click` → `Browser · act click`, `Bash` → `Shell`. */
export function toolLabel(name: string): { title: string; group: ToolGroup } {
  const m = /^mcp__([^_].*?)__(.+)$/.exec(name);
  if (m) {
    const [label, group] = SERVER_LABELS[m[1]] ?? [m[1].replace(/[-_]+/g, " ").replace(/^./, (c) => c.toUpperCase()), "tool"];
    const g: ToolGroup = group === "tool" && /mail|gmail|calendar|drive/i.test(m[2]) ? "mail" : group;
    return { title: `${label} · ${words(m[2])}`, group: g };
  }
  const b = BUILTIN[name];
  if (b) return { title: b[0], group: b[1] };
  return { title: words(name) || "tool", group: "tool" };
}

const PREFERRED_ARGS = [
  "command", "cmd", "url", "query", "q", "pattern", "file_path", "path", "description",
  "prompt", "name", "text", "ref", "selector", "subject", "to", "key", "id",
];

/** A one-line summary of a tool's input. */
export function argSummary(input: unknown): string {
  const o = obj(input);
  if (!o) return typeof input === "string" ? clip(input, MAX_DETAIL) : "";
  for (const k of PREFERRED_ARGS) {
    const v = o[k];
    if (typeof v === "string" && v.trim()) return clip(v, MAX_DETAIL);
  }
  const keys = Object.keys(o);
  if (!keys.length) return "";
  let json: string;
  try {
    json = JSON.stringify(o);
  } catch {
    return "";
  }
  return clip(json, MAX_DETAIL);
}

/** Drops TabAgent's untrusted-data banners and nonce markers so the preview reads as content. */
function tidyResult(text: string): string {
  return text
    .split("\n")
    .filter((l) => !/^--- TabAgent browser data/.test(l) && !/^(<<<PAGE_DATA \w+|PAGE_DATA \w+>>>)$/.test(l.trim()))
    .join("\n");
}

/** The text of a tool_result's content (a string or a list of blocks). */
function resultText(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  const parts: string[] = [];
  for (const b of content) {
    const o = obj(b);
    if (!o) continue;
    if (o.type === "text" && typeof o.text === "string") parts.push(o.text);
    else if (o.type === "image") parts.push("[image]");
  }
  return parts.join("\n");
}

/**
 * The index of the line that starts the turn: the first owner prompt (a
 * `user` line whose content is a plain string) written at or after the turn
 * was claimed. -1 while the turn has not reached the model.
 */
export function turnStart(lines: Json[], startedAt: number): number {
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i];
    if (l.type !== "user" || l.isSidechain === true) continue;
    const ts = parseTs(l.timestamp);
    if (ts === null || ts < startedAt) continue;
    const content = obj(l.message)?.content;
    if (typeof content === "string") return i;
  }
  return -1;
}

/**
 * The steps of one turn from parsed transcript lines (oldest first).
 * `startedAt`/`finishedAt` bound the window; a tool call still without a
 * result is `running` while the turn runs, and `error` once it has ended.
 */
export function transcriptActivity(lines: Json[], startedAt: number, finishedAt: number | null): TurnActivity {
  const start = turnStart(lines, startedAt);
  if (start < 0) return { source: "transcript", model: null, steps: [], usage: null };
  const end = finishedAt === null ? Infinity : finishedAt + SKEW_MS;
  const steps: ActivityStep[] = [];
  const tools = new Map<string, ActivityStep>();
  const usageById = new Map<string, { output: number; context: number }>();
  let lastUsageId: string | null = null;
  let model: string | null = null;
  for (let i = start + 1; i < lines.length; i++) {
    const l = lines[i];
    if (l.isSidechain === true) continue;
    const ts = parseTs(l.timestamp);
    if (ts === null) continue;
    if (ts > end) break;
    const msg = obj(l.message);
    if (!msg) continue;
    const content = msg.content;
    if (l.type === "user" && typeof content === "string") break; // the next turn's prompt
    if (!Array.isArray(content)) continue;
    if (l.type === "assistant") {
      // Claude Code writes `<synthetic>` messages (a cancel, an API error) with zero usage.
      const synthetic = str(msg.model)?.startsWith("<") ?? false;
      if (!synthetic) model = str(msg.model) ?? model;
      const id = str(msg.id);
      const u = obj(msg.usage);
      if (id && u && !synthetic) {
        const n = (k: string) => (typeof u[k] === "number" ? (u[k] as number) : 0);
        usageById.set(id, {
          output: Math.max(usageById.get(id)?.output ?? 0, n("output_tokens")),
          context: n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens"),
        });
        lastUsageId = id;
      }
      content.forEach((raw, j) => {
        const b = obj(raw);
        if (!b) return;
        const uuid = str(l.uuid) ?? `${i}`;
        if (b.type === "thinking") {
          const secs = typeof l.thinkingDurationMs === "number" ? l.thinkingDurationMs / 1000 : null;
          const text = str(b.thinking) ?? "";
          steps.push({
            id: `${uuid}:${j}`,
            kind: "thought",
            status: "ok",
            at: secs === null ? ts : ts - secs * 1000,
            endAt: ts,
            title: secs === null ? "Thought" : `Thought for ${secs < 10 ? secs.toFixed(1) : Math.round(secs)}s`,
            group: null,
            detail: text ? clip(text, MAX_NOTE) : "",
            result: "",
          });
        } else if (b.type === "text") {
          const text = str(b.text)?.trim();
          if (!text) return;
          steps.push({
            id: `${uuid}:${j}`,
            kind: "note",
            status: "ok",
            at: ts,
            endAt: ts,
            title: "Note",
            group: null,
            detail: clip(text, MAX_NOTE),
            result: "",
          });
        } else if (b.type === "tool_use") {
          const id = str(b.id) ?? `${uuid}:${j}`;
          const { title, group } = toolLabel(str(b.name) ?? "tool");
          const step: ActivityStep = {
            id,
            kind: "tool",
            status: "running",
            at: ts,
            endAt: null,
            title,
            group,
            detail: argSummary(b.input),
            result: "",
          };
          tools.set(id, step);
          steps.push(step);
        }
      });
    } else if (l.type === "user") {
      for (const raw of content) {
        const b = obj(raw);
        if (!b || b.type !== "tool_result") continue;
        const step = tools.get(str(b.tool_use_id) ?? "");
        if (!step) continue;
        step.status = b.is_error === true ? "error" : "ok";
        step.endAt = ts;
        step.result = clipBlock(tidyResult(resultText(b.content)), MAX_RESULT);
      }
    }
  }
  if (finishedAt !== null) {
    for (const s of steps) if (s.status === "running") {
      s.status = "error";
      s.endAt = finishedAt;
      s.result = s.result || "No result (the turn ended first).";
    }
  }
  let usage: ActivityUsage | null = null;
  if (usageById.size) {
    let output = 0;
    for (const u of usageById.values()) output += u.output;
    usage = { output, context: lastUsageId ? usageById.get(lastUsageId)!.context : 0, calls: usageById.size };
  }
  return { source: "transcript", model, steps: steps.slice(-MAX_STEPS), usage };
}

/** Steps from tool-audit.log records of one turn (finished calls only). */
export function auditActivity(records: Json[], threadId: string, turnId: string): TurnActivity {
  const session = `web:${threadId}:${turnId}`;
  const steps: ActivityStep[] = [];
  let model: string | null = null;
  records.forEach((r, i) => {
    if (r.session_id !== session) return;
    const ts = parseTs(r.ts);
    if (ts === null) return;
    model = str(r.model) ?? model;
    const { title, group } = toolLabel(str(r.tool) ?? "tool");
    const exit = typeof r.exit_code === "number" ? r.exit_code : null;
    const stderr = str(r.stderr_truncated) ?? "";
    const stdout = str(r.stdout_truncated) ?? "";
    steps.push({
      id: `audit:${i}:${ts}`,
      kind: "tool",
      status: exit !== null && exit !== 0 ? "error" : "ok",
      at: ts,
      endAt: ts,
      title,
      group,
      detail: argSummary(r.args),
      result: clipBlock(tidyResult(stdout || stderr), MAX_RESULT),
    });
  });
  return { source: steps.length ? "audit" : "none", model, steps: steps.slice(-MAX_STEPS), usage: null };
}

/** The headline the loader shows: what the agent is doing right now. */
export function phase(status: string, activity: TurnActivity): string {
  if (status === "queued") return "Your message will run when Jarvis is ready";
  if (status !== "running") return status === "done" ? "Done" : status === "failed" ? "Failed" : "Cancelled";
  const running = [...activity.steps].reverse().find((s) => s.kind === "tool" && s.status === "running");
  if (running?.title === "Browser · auth handoff") return "Waiting for you to finish in the browser";
  if (running) return running.title;
  const last = activity.steps[activity.steps.length - 1];
  if (!last) return activity.source === "none" ? "Working" : "Reading your message";
  if (last.kind === "note") return "Writing";
  if (last.kind === "thought") return "Thinking";
  return "Thinking about the result";
}

/** Parses NDJSON text; a torn or malformed line is skipped. */
export function parseNdjson(text: string): Json[] {
  const out: Json[] = [];
  for (const line of text.split("\n")) {
    if (!line.trim()) continue;
    try {
      const o = obj(JSON.parse(line));
      if (o) out.push(o);
    } catch {
      // a line still being written
    }
  }
  return out;
}
