// People / CRM routes for the Jarvis Dashboard (#2797, epic #2790). Mount
// behind requireAuth (dashboard.ts does, after the auth middleware).
//
// HTML (owner view, shows owner-only tags such as `romantic`):
//   GET  /people              table (?view=kanban for the board) with filters
//   GET  /people/stats        relationship stats charts
//   GET  /people/:slug        person page
//   POST /people/:slug        edit tags_user / cadence / close (form), 303 back
// JSON (owner-only tags always stripped, D4):
//   GET   /api/people         list with the same filters
//   GET   /api/people/stats
//   GET   /api/people/export  ?format=json|csv, as a download
//   GET   /api/people/events  SSE `people_changed` when a person page changes
//   GET   /api/people/:slug   person + weekly timeline + message activity
//   PATCH /api/people/:slug   edit tags_user / cadence / close
//
// Source of truth is wiki/people/*.md frontmatter; message counts come from
// message_index through the read-only ReadDb. Edits touch only the owner
// fields (schema/wiki-skill.md user-set rules) and keep every other byte.

import { EventEmitter } from "events";
import fs from "fs";
import path from "path";
import { Router, type Request, type Response } from "express";
import { barChart, columnChart, esc, meter, SERIES_COLORS, stackedColumns } from "./charts.logic";
import { platformLabel } from "./fragments";
import {
  attributeActivity,
  BANDS,
  CADENCES,
  computeStats,
  filterPeople,
  kanbanByStage,
  kanbanByRole,
  kanbanByTag,
  OWNER_ONLY_TAGS,
  parseFilters,
  parseFrontmatter,
  ROLE_VOCABULARY,
  peopleCsv,
  sanitizeForExport,
  setFrontmatterField,
  sortPeople,
  stripOwnerOnly,
  TAG_VOCABULARY,
  toPerson,
  weekIndex,
  weeklyTimeline,
  WEEK_MS,
  WEEK_OFFSET_MS,
  type FieldValue,
  type Person,
  type PersonActivity,
} from "./people.logic";
import type { ReadDb } from "./readDb";
import { webReadDb } from "./routes";

export const PEOPLE_POLL_MS = 5_000;
export const PEOPLE_HEARTBEAT_MS = 25_000;
const TIMELINE_WEEKS = 52;
const SLUG_RE = /^[A-Za-z0-9][A-Za-z0-9_.-]*$/;
/** Owner-only tags render as a small red dot instead of the word (name kept in title/aria-label). */
export const DOT_COLOR = "#ef4444";
export function tagLabel(tag: string): string {
  if (OWNER_ONLY_TAGS.includes(tag)) {
    return `<span class="j-tag-dot" role="img" aria-label="${esc(tag)}" title="${esc(tag)}" style="display:inline-block;width:8px;height:8px;border-radius:50%;background:${DOT_COLOR};vertical-align:middle"></span>`;
  }
  return esc(tag);
}
/** Plain-text label for places that cannot hold markup (`<option>`). */
export const tagText = (tag: string): string => (OWNER_ONLY_TAGS.includes(tag) ? "●" : tag);

const TIER_COLORS: Record<string, string> = { strong: "#2fb67c", medium: "#4f8cff", weak: "#e0a526", unscored: "#8a94a6" };

class HttpError extends Error {
  constructor(readonly status: number, readonly code: string, message: string) {
    super(message);
  }
}
const badRequest = (m: string) => new HttpError(400, "bad_request", m);
const notFound = () => new HttpError(404, "person_not_found", "Person not found");

export function defaultWikiDir(): string {
  return process.env.AUGMENTAGENT_WIKI_DIR || path.join(process.cwd(), "wiki");
}

// ---------------------------------------------------------------------------
// Wiki reads
// ---------------------------------------------------------------------------

interface Page {
  slug: string;
  file: string;
  data: Record<string, unknown>;
  body: string;
}

interface Snapshot {
  signature: string;
  pages: Map<string, Page>;
}

function peopleDir(wikiDir: string): string {
  return path.join(wikiDir, "people");
}

function listMarkdown(dir: string): string[] {
  try {
    return fs.readdirSync(dir).filter((f) => f.endsWith(".md") && SLUG_RE.test(f.slice(0, -3))).sort();
  } catch {
    return [];
  }
}

/** Cheap change signature: names, sizes and mtimes of the person pages. */
export function peopleSignature(wikiDir: string): string {
  const dir = peopleDir(wikiDir);
  return listMarkdown(dir)
    .map((f) => {
      try {
        const st = fs.statSync(path.join(dir, f));
        return `${f}:${st.size}:${st.mtimeMs}`;
      } catch {
        return f;
      }
    })
    .join("|");
}

function readPages(wikiDir: string, signature: string): Snapshot {
  const dir = peopleDir(wikiDir);
  const pages = new Map<string, Page>();
  for (const f of listMarkdown(dir)) {
    const file = path.join(dir, f);
    let raw: string;
    try {
      raw = fs.readFileSync(file, "utf8");
    } catch {
      continue;
    }
    const fm = parseFrontmatter(raw);
    if (!fm || fm.data.kind !== "person") continue;
    pages.set(f.slice(0, -3), { slug: f.slice(0, -3), file, data: fm.data, body: fm.body });
  }
  return { signature, pages };
}

const isLive = (p: Page) => p.data.status !== "deprecated" && p.data.status !== "draft" && !p.data.redirect;

let paletteCache: { key: string; people: Array<{ slug: string; name: string }> } | null = null;

/** Live person pages as {slug, name} for the ⌘K palette (#3097); re-read only when a page changes. */
export function palettePeople(wikiDir: string = defaultWikiDir()): Array<{ slug: string; name: string }> {
  const signature = peopleSignature(wikiDir);
  const key = `${wikiDir}\n${signature}`;
  if (!paletteCache || paletteCache.key !== key) {
    const t = Date.now();
    const people = [...readPages(wikiDir, signature).pages.values()]
      .filter(isLive)
      .map((p) => ({ slug: p.slug, name: toPerson(p.slug, p.data, p.body, t).name }));
    paletteCache = { key, people };
  }
  return paletteCache.people;
}

// ---------------------------------------------------------------------------
// SSE: person-page change watcher (poll; starts with the first subscriber)
// ---------------------------------------------------------------------------

export class PeopleWatcher extends EventEmitter {
  private timer: NodeJS.Timeout | null = null;
  private last = "";

  constructor(private readonly wikiDir: () => string, private readonly pollMs: number) {
    super();
    this.setMaxListeners(0);
  }

  subscribe(fn: () => void): () => void {
    this.on("people_changed", fn);
    if (!this.timer) {
      this.last = peopleSignature(this.wikiDir());
      this.timer = setInterval(() => this.poll(), this.pollMs);
      this.timer.unref();
    }
    return () => {
      this.off("people_changed", fn);
      if (this.listenerCount("people_changed") === 0 && this.timer) {
        clearInterval(this.timer);
        this.timer = null;
      }
    };
  }

  private poll(): void {
    const sig = peopleSignature(this.wikiDir());
    if (sig !== this.last) {
      this.last = sig;
      this.emit("people_changed");
    }
  }
}

// ---------------------------------------------------------------------------
// Edits (owner fields only)
// ---------------------------------------------------------------------------

export interface PersonEdit {
  /** null removes tags_user (classifier tags apply again). */
  tags_user?: string[] | null;
  /** null removes cadence. */
  cadence?: string | null;
  close?: boolean;
  /** Owner-edited roles; an empty list removes the key. */
  roles?: string[];
}

function validateTags(tags: unknown, allowOwnerOnly: boolean): string[] {
  if (!Array.isArray(tags) || !tags.every((t) => typeof t === "string")) throw badRequest("tags_user must be a list of tags");
  const out = [...new Set(tags as string[])];
  for (const t of out) {
    if (!(TAG_VOCABULARY as readonly string[]).includes(t)) throw badRequest(`Unknown tag: ${t}`);
    if (!allowOwnerOnly && OWNER_ONLY_TAGS.includes(t)) throw badRequest("That tag can only be set on the dashboard page");
  }
  return out;
}

function validateRoles(roles: unknown): string[] {
  if (!Array.isArray(roles) || !roles.every((r) => typeof r === "string")) throw badRequest("roles must be a list of roles");
  const out = [...new Set(roles as string[])];
  for (const r of out) if (!(ROLE_VOCABULARY as readonly string[]).includes(r)) throw badRequest(`Unknown role: ${r}`);
  return out;
}

function validateCadence(c: unknown): string | null {
  if (c === null || c === "") return null;
  if (typeof c !== "string" || !CADENCES.includes(c)) throw badRequest(`cadence must be one of ${CADENCES.join(", ")}`);
  return c;
}

/** JSON edits: owner-only tags are rejected in input and preserved from the page. */
export function parseJsonEdit(body: unknown, current: Person): PersonEdit {
  const b = body && typeof body === "object" && !Array.isArray(body) ? (body as Record<string, unknown>) : {};
  const edit: PersonEdit = {};
  if ("tags_user" in b) {
    const hidden = (current.tagsUser ?? []).filter((t) => OWNER_ONLY_TAGS.includes(t));
    if (b.tags_user === null) {
      if (hidden.length) throw badRequest("This person has owner-only tags; reset tags from the dashboard page");
      edit.tags_user = null;
    } else {
      // The JSON client never saw owner-only tags, so keep them.
      edit.tags_user = [...validateTags(b.tags_user, false), ...hidden];
    }
  }
  if ("roles" in b) edit.roles = validateRoles(b.roles);
  if ("cadence" in b) edit.cadence = validateCadence(b.cadence);
  if ("close" in b) {
    if (typeof b.close !== "boolean") throw badRequest("close must be true or false");
    edit.close = b.close;
  }
  if (!Object.keys(edit).length) throw badRequest("Nothing to update");
  return edit;
}

/** The person-page form always posts every field. */
export function parseFormEdit(body: unknown): PersonEdit {
  const b = body && typeof body === "object" ? (body as Record<string, unknown>) : {};
  const raw = b.tags_user;
  const list = raw === undefined ? [] : Array.isArray(raw) ? raw : [raw];
  const rawRoles = b.roles;
  const roles = rawRoles === undefined ? [] : Array.isArray(rawRoles) ? rawRoles : [rawRoles];
  return {
    tags_user: b.tags_mode === "classifier" ? null : validateTags(list, true),
    roles: validateRoles(roles),
    cadence: validateCadence(b.cadence ?? ""),
    close: b.close === "on" || b.close === "true",
  };
}

export function applyEdit(raw: string, edit: PersonEdit): string {
  let out = raw;
  const set = (k: string, v: FieldValue | null | undefined) => {
    out = setFrontmatterField(out, k, v === null ? undefined : v);
  };
  if (edit.tags_user !== undefined) set("tags_user", edit.tags_user);
  if (edit.roles !== undefined) set("roles", edit.roles.length ? edit.roles : null);
  if (edit.cadence !== undefined) set("cadence", edit.cadence);
  if (edit.close !== undefined) set("close", edit.close);
  return out;
}

function writeAtomic(file: string, content: string): void {
  const tmp = `${file}.${process.pid}.${Date.now()}.tmp`;
  fs.writeFileSync(tmp, content);
  fs.renameSync(tmp, file);
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

export interface PeopleRoutesOptions {
  wikiDir?: () => string;
  readDb?: () => ReadDb;
  now?: () => number;
  pollMs?: number;
  heartbeatMs?: number;
}

/** Mount behind requireAuth. */
export function createPeopleRoutes(opts: PeopleRoutesOptions = {}): Router {
  const wikiDir = opts.wikiDir ?? defaultWikiDir;
  const db = opts.readDb ?? webReadDb;
  const now = opts.now ?? Date.now;
  const heartbeatMs = opts.heartbeatMs ?? PEOPLE_HEARTBEAT_MS;
  const watcher = new PeopleWatcher(wikiDir, opts.pollMs ?? PEOPLE_POLL_MS);
  const router = Router();

  let snap: Snapshot | null = null;
  const snapshot = (): Snapshot => {
    const sig = peopleSignature(wikiDir());
    if (!snap || snap.signature !== sig) snap = readPages(wikiDir(), sig);
    return snap;
  };

  // message_index aggregates, refreshed when the DB commits or the wiki changes.
  let actCache: { key: string; at: number; value: Map<string, PersonActivity> } | null = null;
  const activityFor = (s: Snapshot, t: number): Map<string, PersonActivity> => {
    let version = 0;
    try {
      version = db().dataVersion();
    } catch {
      /* the DB may be absent in odd setups; counts read as empty below */
    }
    const key = `${version}|${s.signature}|${weekIndex(t)}`;
    if (actCache && actCache.key === key && t - actCache.at < 60_000) return actCache.value;
    const since = (weekIndex(t) - TIMELINE_WEEKS + 1) * WEEK_MS + WEEK_OFFSET_MS;
    let rows: ReturnType<ReadDb["messageIndexWeekly"]> = [];
    try {
      rows = db().messageIndexWeekly(since);
    } catch (err) {
      console.error("[people] message_index read failed:", err);
    }
    const live = [...s.pages.values()].filter(isLive).map((p) => ({ slug: p.slug, identities: toPerson(p.slug, p.data, p.body, t).identities }));
    const value = attributeActivity(live, rows);
    actCache = { key, at: t, value };
    return value;
  };

  const load = () => {
    const t = now();
    const s = snapshot();
    const activity = activityFor(s, t);
    const people = [...s.pages.values()]
      .filter(isLive)
      .map((p) => toPerson(p.slug, p.data, p.body, t, { theirLastMs: activity.get(p.slug)?.activity.theirLastMs }));
    return { t, s, activity, people };
  };

  const findPage = (slug: string): { page: Page; s: Snapshot } => {
    if (!SLUG_RE.test(slug)) throw notFound();
    const s = snapshot();
    const page = s.pages.get(slug);
    if (!page) throw notFound();
    return { page, s };
  };

  const detail = (slug: string) => {
    const { t, s, activity, people } = load();
    const page = s.pages.get(slug);
    if (!page) throw notFound();
    if (!isLive(page)) {
      const target = typeof page.data.redirect === "string" ? page.data.redirect : "";
      throw Object.assign(notFound(), { redirect: SLUG_RE.test(target) && s.pages.has(target) ? target : "" });
    }
    const person = people.find((p) => p.slug === slug)!;
    const pa = activity.get(slug);
    return {
      person,
      timeline: weeklyTimeline(pa?.rows ?? [], t, TIMELINE_WEEKS),
      activity: pa?.activity ?? { sent: 0, received: 0, dmMessages: 0, groupMessages: 0, channels: [], theirLastMs: null },
    };
  };

  const edit = (slug: string, parse: (current: Person) => PersonEdit): Person => {
    const { page } = findPage(slug);
    if (!isLive(page)) throw notFound();
    const current = toPerson(page.slug, page.data, page.body, now());
    const e = parse(current);
    const raw = fs.readFileSync(page.file, "utf8");
    writeAtomic(page.file, applyEdit(raw, e));
    snap = null;
    const fm = parseFrontmatter(fs.readFileSync(page.file, "utf8"));
    return toPerson(page.slug, fm?.data ?? {}, fm?.body ?? "", now());
  };

  const sendJsonError = (res: Response, err: unknown) => {
    if (err instanceof HttpError) {
      res.status(err.status).json({ code: err.code, error: err.message });
      return;
    }
    console.error("[people] route failed:", err);
    res.status(500).json({ code: "internal", error: "Internal error" });
  };
  const json = (fn: (req: Request, res: Response) => unknown) => (req: Request, res: Response) => {
    try {
      const out = fn(req, res);
      if (out !== undefined) res.json(out);
    } catch (err) {
      sendJsonError(res, err);
    }
  };
  const html = (fn: (req: Request, res: Response) => void) => (req: Request, res: Response) => {
    try {
      fn(req, res);
    } catch (err) {
      const e = err instanceof HttpError ? err : new HttpError(500, "internal", "Something went wrong.");
      if (!(err instanceof HttpError)) console.error("[people] page failed:", err);
      res.status(e.status).render("web/people-error", { message: e.status === 404 ? "That person does not have a page." : e.message, kbUrl: res.locals.kbUrl ?? "" });
    }
  };

  const viewLocals = (res: Response) => ({
    esc,
    meter,
    platformLabel,
    vocabulary: TAG_VOCABULARY,
    tagLabel,
    tagText,
    ownerOnlyTags: OWNER_ONLY_TAGS,
    roleVocabulary: ROLE_VOCABULARY,
    bands: BANDS,
    cadences: CADENCES,
    kbUrl: res.locals.kbUrl ?? "",
  });

  // --- HTML (owner view) ---

  router.get("/people", html((req, res) => {
    const { people } = load();
    const f = parseFilters(req.query as Record<string, unknown>);
    const list = sortPeople(filterPeople(people, f), f.sort, f.dir);
    const view = req.query.view === "kanban" ? "kanban" : "table";
    const group = view === "kanban" && req.query.group === "role" ? "role" : "tag";
    const byStage = view === "kanban" && group === "tag" && f.tag === "ship-lead";
    const columns = view !== "kanban" ? [] : group === "role" ? kanbanByRole(list) : byStage ? kanbanByStage(list) : kanbanByTag(list);
    res.render("web/people", {
      ...viewLocals(res),
      people: list,
      total: people.length,
      driftingCount: people.filter((p) => p.drifting).length,
      filters: f,
      view,
      columns,
      group,
      byStage,
      query: req.query,
      active: view === "kanban" ? "board" : "table",
    });
  }));

  // /relationships is the owner's bookmark for the stats page.
  router.get("/relationships", (_req, res) => res.redirect(302, "/people/stats"));

  router.get("/people/stats", html((_req, res) => {
    const { t, people, activity } = load();
    const stats = computeStats(people, activity, t);
    res.render("web/people-stats", {
      ...viewLocals(res),
      stats,
      active: "stats",
      charts: {
        histogram: columnChart("Strength distribution", stats.histogram.map((b) => ({ label: b.label, value: b.count }))),
        perTag: barChart("People per tag", stats.perTag.map((r) => ({ label: r.tag, value: r.count, dot: OWNER_ONLY_TAGS.includes(r.tag) ? DOT_COLOR : undefined, href: r.tag === "untagged" ? "/people?tag=untagged" : `/people?tag=${encodeURIComponent(r.tag)}` }))),
        perRole: barChart("People per role", stats.perRole.map((r) => ({ label: r.role === "none" ? "no role" : r.role, value: r.count, href: `/people?role=${encodeURIComponent(r.role)}` }))),
        weekly: stackedColumns("Messages per week by tier", stats.weeklyByTier.weeks, stats.weeklyByTier.tiers, TIER_COLORS),
        top: barChart("Top 20 by strength", stats.top.map((p) => ({ label: p.name, value: Math.round(p.score ?? 0), href: `/people/${encodeURIComponent(p.slug)}` }))),
        channels: barChart("Channel mix", stats.channelMix.map((c, i) => ({ label: platformLabel(c.channel), value: c.count, color: SERIES_COLORS[i % SERIES_COLORS.length] }))),
      },
    });
  }));

  router.get("/people/:slug", (req, res) => {
    const slug = String(req.params.slug);
    let d: ReturnType<typeof detail>;
    try {
      if (!SLUG_RE.test(slug)) throw notFound();
      d = detail(slug);
    } catch (err) {
      const redirect = (err as { redirect?: string }).redirect;
      if (redirect) {
        res.redirect(302, `/people/${encodeURIComponent(redirect)}`);
        return;
      }
      html(() => {
        throw err;
      })(req, res);
      return;
    }
    html((_q, r) => {
      const colors: Record<string, string> = {};
      const labels: Record<string, string> = {};
      d.timeline.channels.forEach((c, i) => {
        colors[c] = SERIES_COLORS[i % SERIES_COLORS.length];
        labels[c] = platformLabel(c);
      });
      r.render("web/person", {
        ...viewLocals(r),
        ...d,
        active: "",
        saved: req.query.saved === "1",
        timelineChart: stackedColumns("Messages per week by channel", d.timeline.weeks, d.timeline.channels, colors, labels),
      });
    })(req, res);
  });

  router.post("/people/:slug", html((req, res) => {
    const slug = String(req.params.slug);
    edit(slug, () => parseFormEdit(req.body));
    res.redirect(303, `/people/${encodeURIComponent(slug)}?saved=1`);
  }));

  // --- JSON (owner-only tags stripped) ---

  router.get("/api/people", json((req) => {
    const { people } = load();
    const f = parseFilters(req.query as Record<string, unknown>);
    const scrubbed = people.map(stripOwnerOnly);
    return { people: sortPeople(filterPeople(scrubbed, f), f.sort, f.dir).map(sanitizeForExport) };
  }));

  router.get("/api/people/stats", json(() => {
    const { t, people, activity } = load();
    return computeStats(people.map(stripOwnerOnly), activity, t);
  }));

  router.get("/api/people/export", json((req, res) => {
    const { t, people } = load();
    const rows = sortPeople(people, "name", "asc").map(sanitizeForExport);
    const date = new Date(t).toISOString().slice(0, 10);
    if (req.query.format === "csv") {
      res.set("Content-Disposition", `attachment; filename="people-${date}.csv"`);
      res.type("text/csv").send(peopleCsv(rows));
      return undefined;
    }
    res.set("Content-Disposition", `attachment; filename="people-${date}.json"`);
    return { exported: date, people: rows };
  }));

  router.get("/api/people/events", (req, res) => {
    res.status(200).set({
      "Content-Type": "text/event-stream",
      "Cache-Control": "no-cache, no-transform",
      Connection: "keep-alive",
      "X-Accel-Buffering": "no",
    });
    res.flushHeaders();
    res.write(": connected\n\n");
    const unsubscribe = watcher.subscribe(() => res.write("event: people_changed\ndata: {}\n\n"));
    const heartbeat = setInterval(() => res.write(": heartbeat\n\n"), heartbeatMs);
    req.on("close", () => {
      clearInterval(heartbeat);
      unsubscribe();
    });
  });

  router.get("/api/people/:slug", json((req) => {
    const slug = String(req.params.slug);
    if (!SLUG_RE.test(slug)) throw notFound();
    const d = detail(slug);
    return { person: sanitizeForExport(d.person), timeline: d.timeline, activity: d.activity };
  }));

  router.patch("/api/people/:slug", json((req) => {
    const person = edit(String(req.params.slug), (current) => parseJsonEdit(req.body, current));
    return { person: sanitizeForExport(person) };
  }));

  return router;
}

