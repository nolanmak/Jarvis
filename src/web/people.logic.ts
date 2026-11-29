// People / CRM logic for the Jarvis Dashboard (#2797, epic #2790). Pure
// functions only: frontmatter parsing and write-back, the person model,
// drifting, filters, kanban, stats and the owner-only tag scrub. The routes in
// people.ts do the I/O.
//
// Field contract (wiki/people/*.md frontmatter, every field optional):
//   strength: {score 0-100, computed, msgs_365d, dm, email, group_msgs,
//              shared_groups, days_since_their_last, responsiveness 0-1,
//              unanswered_days, channels}
//   tags (classifier), tags_user (owner; wins when present), tag_evidence,
//   tags_suggested, cadence, close, trust, topics, identities, events, ship_lead
// `romantic` is owner-only (D4): it renders on the owner-authenticated HTML
// pages and is stripped from every JSON, export or share payload.

export const TAG_VOCABULARY = [
  "friend",
  "family",
  "tech-friend",
  "coworker",
  "community-builder",
  "investor",
  "entrepreneur",
  "industry",
  "ship-lead",
  "romantic",
] as const;
export type Tag = (typeof TAG_VOCABULARY)[number];
export const OWNER_ONLY_TAGS: readonly string[] = ["romantic"];

// `roles:` is a second facet: what the person does, independent of the
// relationship tags above. Mirrors crates/augmentagent-wiki/src/roles.rs.
export const ROLE_VOCABULARY = [
  "engineer",
  "founder",
  "designer",
  "product",
  "sales-gtm",
  "marketing",
  "operator",
  "researcher",
  "investor",
  "creator",
  "artist",
  "student",
  "other",
] as const;
export type Role = (typeof ROLE_VOCABULARY)[number];

export const CADENCE_DAYS: Readonly<Record<string, number | null>> = {
  weekly: 7,
  "bi-weekly": 14,
  monthly: 30,
  quarterly: 90,
  "ad-hoc": null,
};
export const CADENCES = Object.keys(CADENCE_DAYS);
export const DEFAULT_DRIFT_DAYS = 30;

export const BANDS = ["strong", "medium", "weak", "unscored"] as const;
export type Band = (typeof BANDS)[number];

export const DAY_MS = 86_400_000;
export const WEEK_MS = 7 * DAY_MS;
// 1970-01-05 was a Monday: weeks start Monday 00:00 UTC.
export const WEEK_OFFSET_MS = 4 * DAY_MS;

// ---------------------------------------------------------------------------
// YAML subset (the shapes schema/wiki-skill.md uses): block maps, block lists
// of scalars or maps, flow lists/maps, quoted and plain scalars, comments.
// Malformed lines are skipped rather than failing the whole page.
// ---------------------------------------------------------------------------

type Yaml = string | number | boolean | null | Yaml[] | { [k: string]: Yaml };
interface Line {
  indent: number;
  text: string;
}

function stripComment(line: string): string {
  let quote = "";
  for (let i = 0; i < line.length; i++) {
    const c = line[i];
    if (quote) {
      if (c === quote) quote = "";
    } else if (c === '"' || c === "'") {
      quote = c;
    } else if (c === "#" && (i === 0 || /\s/.test(line[i - 1]))) {
      return line.slice(0, i);
    }
  }
  return line;
}

const KEY_RE = /^([A-Za-z0-9_][\w.-]*)\s*:(?:\s+(.*))?$/;

function parsePlain(s: string): Yaml {
  const t = s.trim();
  if (t === "" || t === "~" || t === "null") return null;
  if (t === "true") return true;
  if (t === "false") return false;
  if (/^-?(0|[1-9]\d{0,14})(\.\d+)?$/.test(t)) return Number(t);
  return t;
}

function parseQuoted(s: string, pos: number): [string, number] {
  const q = s[pos];
  let out = "";
  let i = pos + 1;
  while (i < s.length) {
    const c = s[i];
    if (q === "'" && c === "'") {
      if (s[i + 1] === "'") {
        out += "'";
        i += 2;
        continue;
      }
      return [out, i + 1];
    }
    if (q === '"' && c === "\\" && i + 1 < s.length) {
      const n = s[i + 1];
      out += n === "n" ? "\n" : n === "t" ? "\t" : n;
      i += 2;
      continue;
    }
    if (q === '"' && c === '"') return [out, i + 1];
    out += c;
    i++;
  }
  throw new Error("unterminated quote");
}

function skipWs(s: string, i: number): number {
  while (i < s.length && /\s/.test(s[i])) i++;
  return i;
}

function parseFlow(s: string, pos: number, stops: string): [Yaml, number] {
  let i = skipWs(s, pos);
  const c = s[i];
  if (c === "[") {
    const out: Yaml[] = [];
    i = skipWs(s, i + 1);
    if (s[i] === "]") return [out, i + 1];
    for (;;) {
      const [v, j] = parseFlow(s, i, ",]");
      out.push(v);
      i = skipWs(s, j);
      if (s[i] === ",") i++;
      else if (s[i] === "]") return [out, i + 1];
      else throw new Error("bad flow list");
    }
  }
  if (c === "{") {
    const out: { [k: string]: Yaml } = {};
    i = skipWs(s, i + 1);
    if (s[i] === "}") return [out, i + 1];
    for (;;) {
      i = skipWs(s, i);
      let key: string;
      if (s[i] === '"' || s[i] === "'") {
        [key, i] = parseQuoted(s, i);
      } else {
        const start = i;
        while (i < s.length && s[i] !== ":" && s[i] !== "," && s[i] !== "}") i++;
        key = s.slice(start, i).trim();
      }
      i = skipWs(s, i);
      if (s[i] !== ":") throw new Error("bad flow map");
      const [v, j] = parseFlow(s, i + 1, ",}");
      out[key] = v;
      i = skipWs(s, j);
      if (s[i] === ",") i++;
      else if (s[i] === "}") return [out, i + 1];
      else throw new Error("bad flow map");
    }
  }
  if (c === '"' || c === "'") return parseQuoted(s, i);
  const start = i;
  while (i < s.length && !stops.includes(s[i])) i++;
  return [parsePlain(s.slice(start, i)), i];
}

function parseValue(s: string): Yaml {
  const t = s.trim();
  if (t[0] === "[" || t[0] === "{" || t[0] === '"' || t[0] === "'") {
    try {
      const [v, end] = parseFlow(t, 0, "");
      if (skipWs(t, end) === t.length) return v;
    } catch {
      /* fall through to the raw text */
    }
    return t;
  }
  return parsePlain(t);
}

const isItem = (l: Line) => l.text === "-" || l.text.startsWith("- ");

function parseBlock(lines: Line[], i: number, indent: number): [Yaml, number] {
  return isItem(lines[i]) ? parseList(lines, i, indent) : parseMap(lines, i, indent);
}

function parseMap(lines: Line[], i: number, indent: number): [{ [k: string]: Yaml }, number] {
  const out: { [k: string]: Yaml } = {};
  while (i < lines.length) {
    const l = lines[i];
    if (l.indent < indent) break;
    if (l.indent > indent || isItem(l)) {
      if (l.indent === indent) break; // a list at this level ends the map
      i++; // stray deeper line
      continue;
    }
    const m = KEY_RE.exec(l.text);
    i++;
    if (!m) continue;
    const [, key, rest] = m;
    if (rest !== undefined && rest.trim() !== "") {
      out[key] = parseValue(rest);
      continue;
    }
    const next = lines[i];
    if (next && (next.indent > indent || (next.indent === indent && isItem(next)))) {
      const [v, j] = parseBlock(lines, i, next.indent);
      out[key] = v;
      i = j;
    } else {
      out[key] = null;
    }
  }
  return [out, i];
}

function parseList(lines: Line[], i: number, indent: number): [Yaml[], number] {
  const out: Yaml[] = [];
  while (i < lines.length && lines[i].indent === indent && isItem(lines[i])) {
    const l = lines[i];
    const rest = l.text.slice(1).trimStart();
    if (rest === "") {
      const next = lines[i + 1];
      if (next && next.indent > indent) {
        const [v, j] = parseBlock(lines, i + 1, next.indent);
        out.push(v);
        i = j;
      } else {
        out.push(null);
        i++;
      }
      continue;
    }
    if (KEY_RE.test(rest) && !/^["'[{]/.test(rest)) {
      // "- key: v" opens a map whose later keys sit at the column of `key`.
      const col = indent + (l.text.length - rest.length);
      const copy = lines.slice();
      copy[i] = { indent: col, text: rest };
      const [v, j] = parseMap(copy, i, col);
      out.push(v);
      i = j;
      continue;
    }
    out.push(parseValue(rest));
    i++;
  }
  return [out, i];
}

export function parseYaml(text: string): Record<string, unknown> {
  const lines: Line[] = [];
  for (const raw of text.split(/\r?\n/)) {
    const s = stripComment(raw).replace(/\s+$/, "");
    if (!s.trim()) continue;
    lines.push({ indent: s.length - s.trimStart().length, text: s.trim() });
  }
  if (!lines.length) return {};
  const [v] = parseMap(lines, 0, lines[0].indent);
  return v as Record<string, unknown>;
}

const FM_RE = /^---\r?\n([\s\S]*?)\r?\n---(?=\r?\n|$)/;

export interface Frontmatter {
  data: Record<string, unknown>;
  body: string;
}

export function parseFrontmatter(raw: string): Frontmatter | null {
  const m = FM_RE.exec(raw);
  if (!m) return null;
  return { data: parseYaml(m[1]), body: raw.slice(m[0].length) };
}

// ---------------------------------------------------------------------------
// Write-back: replace one top-level key (its line plus any indented or list
// continuation lines) and leave every other byte of the page alone.
// ---------------------------------------------------------------------------

export type FieldValue = string | boolean | number | string[];

function formatScalar(v: string | number | boolean): string {
  if (typeof v !== "string") return String(v);
  if (/^[A-Za-z0-9_][\w.@+/-]*$/.test(v) && !["true", "false", "null", "~"].includes(v) && !/^-?\d+(\.\d+)?$/.test(v)) {
    return v;
  }
  return JSON.stringify(v);
}

export function formatField(v: FieldValue): string {
  return Array.isArray(v) ? `[${v.map(formatScalar).join(", ")}]` : formatScalar(v);
}

/** `undefined` removes the key. Returns the page unchanged if it has no frontmatter. */
export function setFrontmatterField(raw: string, key: string, value: FieldValue | undefined): string {
  const m = /^---\n([\s\S]*?)\n---/.exec(raw);
  if (!m) return raw;
  const lines = m[1].split("\n");
  const keyRe = new RegExp(`^${key.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}:(\\s|$)`);
  const start = lines.findIndex((l) => keyRe.test(l));
  const replacement = value === undefined ? [] : [`${key}: ${formatField(value)}`];
  if (start >= 0) {
    let end = start + 1;
    while (end < lines.length && /^(\s+\S|-\s|-$)/.test(lines[end])) end++;
    lines.splice(start, end - start, ...replacement);
  } else {
    lines.push(...replacement);
  }
  return `---\n${lines.join("\n")}\n---${raw.slice(m[0].length)}`;
}

// ---------------------------------------------------------------------------
// Handles: same normalisation as the strength job (~/crm-enrich/score.py).
// ---------------------------------------------------------------------------

export function normHandle(h: string): string {
  const s = (h || "").toLowerCase().trim();
  if (s.includes("@") && /[a-z]/.test(s.split("@")[0])) return s.replace(/^@/, "");
  const digits = s.replace(/\D/g, "");
  return digits.length >= 10 ? digits.slice(-10) : s.replace(/^@/, "");
}

export type Identities = Record<string, string | string[]>;

export function personHandles(ids: Identities): Set<string> {
  const out = new Set<string>();
  for (const v of Object.values(ids)) {
    for (const h of Array.isArray(v) ? v : [v]) {
      const n = normHandle(String(h));
      if (n) out.add(n);
    }
  }
  return out;
}

// ---------------------------------------------------------------------------
// Person model
// ---------------------------------------------------------------------------

export interface PersonEvent {
  [k: string]: string | number | boolean | null;
}

export interface Person {
  slug: string;
  name: string;
  score: number | null;
  band: Band;
  computed: string | null;
  msgs365d: number | null;
  daysSinceLast: number | null;
  responsiveness: number | null;
  awaitingReplyDays: number | null;
  breakdown: { dm: number | null; email: number | null; groupMsgs: number | null; sharedGroups: number | null };
  channels: string[];
  tags: string[];
  tagsSource: "user" | "classifier";
  tagsUser: string[] | null;
  tagsClassifier: string[];
  tagsSuggested: string[];
  tagEvidence: Record<string, string[]>;
  /** What the person does (`roles:`), known values only. */
  roles: string[];
  cadence: string | null;
  close: boolean;
  trust: number | null;
  topics: string[];
  identities: Identities;
  events: PersonEvent[];
  shipLead: { offering: string | null; fit: number | null; stage: string | null; why: string | null } | null;
  drifting: boolean;
  driftThreshold: number | null;
}

export interface LiveContact {
  /** Newest message from them (not the owner's own sends) in message_index. */
  theirLastMs?: number | null;
}

const isObj = (v: unknown): v is Record<string, unknown> => !!v && typeof v === "object" && !Array.isArray(v);
const num = (v: unknown): number | null => (typeof v === "number" && Number.isFinite(v) ? v : null);
const str = (v: unknown): string | null => (typeof v === "string" && v.trim() ? v.trim() : typeof v === "number" ? String(v) : null);
const strList = (v: unknown): string[] =>
  Array.isArray(v) ? v.map(str).filter((s): s is string => s !== null) : typeof v === "string" && v.trim() ? [v.trim()] : [];
const isTag = (t: string): t is Tag => (TAG_VOCABULARY as readonly string[]).includes(t);
const tagList = (v: unknown): string[] => [...new Set(strList(v).filter(isTag))];
export const isRole = (r: string): r is Role => (ROLE_VOCABULARY as readonly string[]).includes(r);
const roleList = (v: unknown): string[] => [...new Set(strList(v).map((r) => r.toLowerCase()).filter(isRole))];

export function strengthBand(score: number | null): Band {
  if (score === null) return "unscored";
  if (score >= 60) return "strong";
  if (score >= 30) return "medium";
  return "weak";
}

/** Strength a person needs before going quiet counts as drifting, unless the owner set a cadence. */
export const DRIFT_MIN_SCORE = 50;
/** score.py writes 9999 when nothing was ever received from the person: unknown, not quiet. */
const NEVER_HEARD = 9000;

/** Drifting = a strong relationship (or one the owner gave a cadence) that has gone quiet. */
export function isDrifting(
  score: number | null,
  daysSinceLast: number | null,
  threshold: number | null,
  cadence: unknown,
  excluded: boolean,
): boolean {
  if (excluded || daysSinceLast === null || threshold === null || daysSinceLast >= NEVER_HEARD) return false;
  const ownerCares = typeof cadence === "string" && cadence !== "" && cadence !== "ad-hoc";
  if (!ownerCares && (score === null || score < DRIFT_MIN_SCORE)) return false;
  return daysSinceLast > threshold;
}

/** Days without contact before a person counts as drifting; null = never. */
export function driftThresholdDays(cadence: string | null | undefined): number | null {
  if (cadence && cadence in CADENCE_DAYS) return CADENCE_DAYS[cadence];
  return DEFAULT_DRIFT_DAYS;
}

function displayName(slug: string, data: Record<string, unknown>, body: string): string {
  const fm = str(data.name) ?? str(data.title);
  if (fm) return fm;
  const h = /^#\s+(.+)$/m.exec(body);
  if (h) return h[1].trim();
  const b = /^\*\*([^*\n]+)\*\*\s*$/m.exec(body);
  if (b) return b[1].trim();
  return slug.replace(/[-_]+/g, " ").replace(/\b\w/g, (c) => c.toUpperCase());
}

function elapsedDays(computed: string | null, now: number): number {
  if (!computed) return 0;
  const t = Date.parse(/^\d{4}-\d{2}-\d{2}$/.test(computed) ? `${computed}T00:00:00Z` : computed);
  return Number.isFinite(t) ? Math.max(0, Math.floor((now - t) / DAY_MS)) : 0;
}

export function toPerson(
  slug: string,
  data: Record<string, unknown>,
  body: string,
  now: number,
  live: LiveContact = {},
): Person {
  const s = isObj(data.strength) ? data.strength : {};
  const score = num(s.score);
  const computed = str(s.computed);
  // `days_since_last` is the pre-#2791 name; tolerated for older pages.
  const atCompute = num(s.days_since_their_last) ?? num(s.days_since_last);
  const candidates: number[] = [];
  if (atCompute !== null) candidates.push(atCompute + elapsedDays(computed, now));
  if (live.theirLastMs) candidates.push(Math.max(0, Math.floor((now - live.theirLastMs) / DAY_MS)));
  const daysSinceLast = candidates.length ? Math.min(...candidates) : null;

  const tagsUser = Array.isArray(data.tags_user) || typeof data.tags_user === "string" ? tagList(data.tags_user) : null;
  const tagsClassifier = tagList(data.tags);
  const cadence = typeof data.cadence === "string" && data.cadence in CADENCE_DAYS ? data.cadence : null;
  const driftThreshold = driftThresholdDays(cadence);
  const unanswered = num(s.unanswered_days);
  const resp = num(s.responsiveness);

  const identities: Identities = {};
  if (isObj(data.identities)) {
    for (const [k, v] of Object.entries(data.identities)) {
      if (Array.isArray(v)) {
        const l = strList(v);
        if (l.length) identities[k] = l;
      } else {
        const one = str(v);
        if (one) identities[k] = one;
      }
    }
  }
  const tagEvidence: Record<string, string[]> = {};
  if (isObj(data.tag_evidence)) {
    for (const [k, v] of Object.entries(data.tag_evidence)) {
      const ids = strList(v);
      if (ids.length) tagEvidence[k] = ids;
    }
  }
  const events: PersonEvent[] = Array.isArray(data.events)
    ? data.events.filter(isObj).map((e) => {
        const out: PersonEvent = {};
        for (const [k, v] of Object.entries(e)) if (v === null || ["string", "number", "boolean"].includes(typeof v)) out[k] = v as PersonEvent[string];
        return out;
      })
    : [];
  const sl = isObj(data.ship_lead) ? data.ship_lead : null;

  return {
    slug,
    name: displayName(slug, data, body),
    score,
    band: strengthBand(score),
    computed,
    msgs365d: num(s.msgs_365d),
    daysSinceLast,
    responsiveness: resp !== null && resp >= 0 && resp <= 1 ? resp : null,
    awaitingReplyDays: unanswered !== null && unanswered > 0 ? unanswered : null,
    breakdown: { dm: num(s.dm), email: num(s.email), groupMsgs: num(s.group_msgs), sharedGroups: num(s.shared_groups) },
    channels: strList(s.channels),
    tags: tagsUser ?? tagsClassifier,
    tagsSource: tagsUser ? "user" : "classifier",
    tagsUser,
    tagsClassifier,
    tagsSuggested: tagList(data.tags_suggested),
    tagEvidence,
    roles: roleList(data.roles),
    cadence,
    close: data.close === true,
    trust: num(data.trust),
    topics: strList(data.topics),
    identities,
    events,
    shipLead: sl ? { offering: str(sl.offering), fit: num(sl.fit), stage: str(sl.stage), why: str(sl.why) } : null,
    drifting: isDrifting(score, daysSinceLast, driftThreshold, cadence, data.crm_exclude !== undefined),
    driftThreshold,
  };
}

// ---------------------------------------------------------------------------
// Owner-only scrub (D4)
// ---------------------------------------------------------------------------

const scrub = (l: string[]) => l.filter((t) => !OWNER_ONLY_TAGS.includes(t));

/** A copy of the person with every owner-only tag removed, for payloads that can leave the dashboard. */
export function stripOwnerOnly(p: Person): Person {
  const tagEvidence: Record<string, string[]> = {};
  for (const [k, v] of Object.entries(p.tagEvidence)) if (!OWNER_ONLY_TAGS.includes(k)) tagEvidence[k] = v;
  return {
    ...p,
    tags: scrub(p.tags),
    tagsUser: p.tagsUser ? scrub(p.tagsUser) : null,
    tagsClassifier: scrub(p.tagsClassifier),
    tagsSuggested: scrub(p.tagsSuggested),
    topics: scrub(p.topics),
    tagEvidence,
  };
}

export interface ExportPerson {
  slug: string;
  name: string;
  tags: string[];
  tagsSource: "user" | "classifier";
  roles: string[];
  score: number | null;
  band: Band;
  msgs365d: number | null;
  daysSinceLast: number | null;
  responsiveness: number | null;
  awaitingReplyDays: number | null;
  drifting: boolean;
  breakdown: Person["breakdown"];
  channels: string[];
  cadence: string | null;
  close: boolean;
  trust: number | null;
  topics: string[];
  identities: Identities;
  events: PersonEvent[];
  tagEvidence: Record<string, string[]>;
  shipLead: Person["shipLead"];
}

/** The payload shape for JSON routes and exports; never carries owner-only tags. */
export function sanitizeForExport(p: Person): ExportPerson {
  const c = stripOwnerOnly(p);
  return {
    slug: c.slug,
    name: c.name,
    tags: c.tags,
    tagsSource: c.tagsSource,
    roles: c.roles,
    score: c.score,
    band: c.band,
    msgs365d: c.msgs365d,
    daysSinceLast: c.daysSinceLast,
    responsiveness: c.responsiveness,
    awaitingReplyDays: c.awaitingReplyDays,
    drifting: c.drifting,
    breakdown: c.breakdown,
    channels: c.channels,
    cadence: c.cadence,
    close: c.close,
    trust: c.trust,
    topics: c.topics,
    identities: c.identities,
    events: c.events,
    tagEvidence: c.tagEvidence,
    shipLead: c.shipLead,
  };
}

const CSV_COLUMNS = ["slug", "name", "tags", "roles", "score", "band", "msgs_365d", "days_since_last", "drifting", "cadence", "channels", "email", "phone"];

function csvCell(v: unknown): string {
  const s = v === null || v === undefined ? "" : String(v);
  // Neutralise spreadsheet formulas and quote when needed.
  const safe = /^[=+\-@\t\r]/.test(s) ? `'${s}` : s;
  return /[",\n\r]/.test(safe) ? `"${safe.replace(/"/g, '""')}"` : safe;
}

export function peopleCsv(people: ExportPerson[]): string {
  const rows = people.map((p) =>
    [
      p.slug,
      p.name,
      p.tags.join(";"),
      p.roles.join(";"),
      p.score,
      p.band,
      p.msgs365d,
      p.daysSinceLast,
      p.drifting,
      p.cadence,
      p.channels.join(";"),
      ([] as string[]).concat(p.identities.email ?? []).join(";"),
      ([] as string[]).concat(p.identities.phone ?? []).join(";"),
    ].map(csvCell).join(","),
  );
  return [CSV_COLUMNS.join(","), ...rows].join("\n") + "\n";
}

// ---------------------------------------------------------------------------
// Filters, sort, kanban
// ---------------------------------------------------------------------------

export const SORTS = ["score", "name", "last", "msgs"] as const;
export type Sort = (typeof SORTS)[number];

export interface Filters {
  tag: string | undefined;
  /** A role, or "none" for people without one. */
  role: string | undefined;
  band: Band | undefined;
  drifting: boolean;
  q: string | undefined;
  sort: Sort;
  dir: "asc" | "desc";
}

export function parseFilters(query: Record<string, unknown>): Filters {
  const one = (k: string) => (typeof query[k] === "string" ? (query[k] as string) : "");
  const tag = one("tag");
  const role = one("role");
  const band = one("band");
  const sort = (SORTS as readonly string[]).includes(one("sort")) ? (one("sort") as Sort) : "score";
  const dir = one("dir") === "asc" || one("dir") === "desc" ? (one("dir") as "asc" | "desc") : sort === "score" || sort === "msgs" ? "desc" : "asc";
  return {
    tag: isTag(tag) || tag === "untagged" ? tag : undefined,
    role: isRole(role) || role === "none" ? role : undefined,
    band: (BANDS as readonly string[]).includes(band) ? (band as Band) : undefined,
    drifting: one("drifting") === "1" || one("drifting") === "true",
    q: one("q").trim() || undefined,
    sort,
    dir,
  };
}

export function filterPeople(people: Person[], f: Partial<Filters>): Person[] {
  const q = f.q?.toLowerCase();
  return people.filter((p) => {
    if (f.tag === "untagged" ? p.tags.length > 0 : f.tag && !p.tags.includes(f.tag)) return false;
    if (f.role === "none" ? p.roles.length > 0 : f.role && !p.roles.includes(f.role)) return false;
    if (f.band && p.band !== f.band) return false;
    if (f.drifting && !p.drifting) return false;
    if (q) {
      const hay = [p.name, p.slug, ...p.tags, ...p.roles, ...Object.values(p.identities).flat()].join(" ").toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });
}

export function sortPeople(people: Person[], sort: Sort = "score", dir: "asc" | "desc" = "desc"): Person[] {
  const sign = dir === "asc" ? 1 : -1;
  const key = (p: Person): number | string | null =>
    sort === "name" ? p.name.toLowerCase() : sort === "last" ? p.daysSinceLast : sort === "msgs" ? p.msgs365d : p.score;
  return [...people].sort((a, b) => {
    const ka = key(a);
    const kb = key(b);
    if (ka === null && kb !== null) return 1; // unknowns always last
    if (kb === null && ka !== null) return -1;
    if (ka !== null && kb !== null && ka !== kb) {
      return (typeof ka === "string" ? ka.localeCompare(kb as string) : (ka as number) - (kb as number)) * sign;
    }
    return a.name.localeCompare(b.name);
  });
}

export interface KanbanColumn {
  key: string;
  label: string;
  people: Person[];
}

export function kanbanByTag(people: Person[], tags: readonly string[] = TAG_VOCABULARY): KanbanColumn[] {
  const cols: KanbanColumn[] = tags.map((t) => ({ key: t, label: t, people: people.filter((p) => p.tags.includes(t)) }));
  cols.push({ key: "untagged", label: "untagged", people: people.filter((p) => p.tags.length === 0) });
  return cols;
}

/** One column per role (a person appears under each of theirs), then "no role". */
export function kanbanByRole(people: Person[], roles: readonly string[] = ROLE_VOCABULARY): KanbanColumn[] {
  const cols: KanbanColumn[] = roles.map((r) => ({ key: r, label: r, people: people.filter((p) => p.roles.includes(r)) }));
  cols.push({ key: "none", label: "no role", people: people.filter((p) => p.roles.length === 0) });
  return cols;
}

export const LEAD_STAGES = ["new", "qualified", "contacted", "meeting", "proposal", "won", "lost"];

/** `ship-lead` people by `ship_lead.stage`; unknown stages after the known ones, then "unstaged". */
export function kanbanByStage(people: Person[]): KanbanColumn[] {
  const leads = people.filter((p) => p.tags.includes("ship-lead"));
  const stageOf = (p: Person) => p.shipLead?.stage?.toLowerCase() || "unstaged";
  const stages = [...new Set(leads.map(stageOf))].sort((a, b) => {
    const rank = (s: string) => (s === "unstaged" ? 1e9 : LEAD_STAGES.includes(s) ? LEAD_STAGES.indexOf(s) : 1e6);
    return rank(a) - rank(b) || a.localeCompare(b);
  });
  return stages.map((s) => ({ key: s, label: s, people: leads.filter((p) => stageOf(p) === s) }));
}

// ---------------------------------------------------------------------------
// Message activity (message_index aggregates; counts only, never bodies)
// ---------------------------------------------------------------------------

export function weekIndex(ms: number): number {
  return Math.floor((ms - WEEK_OFFSET_MS) / WEEK_MS);
}

export function weekStart(wk: number): string {
  return new Date(wk * WEEK_MS + WEEK_OFFSET_MS).toISOString().slice(0, 10);
}

export interface WeekCount {
  platform: string;
  wk: number;
  n: number;
}

export interface Timeline {
  channels: string[];
  weeks: Array<{ wk: number; start: string; counts: Record<string, number>; total: number }>;
}

/** Per-week counts by channel for the last `n` weeks (oldest first), zero-filled. */
export function weeklyTimeline(rows: WeekCount[], now: number, n = 52): Timeline {
  const cur = weekIndex(now);
  const first = cur - n + 1;
  const weeks = Array.from({ length: n }, (_, i) => ({ wk: first + i, start: weekStart(first + i), counts: {} as Record<string, number>, total: 0 }));
  const totals = new Map<string, number>();
  for (const r of rows) {
    if (r.wk < first || r.wk > cur) continue;
    const w = weeks[r.wk - first];
    w.counts[r.platform] = (w.counts[r.platform] ?? 0) + r.n;
    w.total += r.n;
    totals.set(r.platform, (totals.get(r.platform) ?? 0) + r.n);
  }
  const channels = [...totals.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).map(([c]) => c);
  return { channels, weeks };
}

export interface Activity {
  sent: number;
  received: number;
  dmMessages: number;
  groupMessages: number;
  channels: string[];
  theirLastMs: number | null;
}

export interface IndexRow {
  platform: string;
  conv_kind: string;
  handle: string;
  from_me: number;
  wk: number;
  n: number;
  last_ms: number;
}

export interface PersonActivity {
  rows: WeekCount[];
  activity: Activity;
}

/**
 * Attributes message_index aggregate rows to people by normalised handle. A
 * handle shared by two pages goes to the first slug (alphabetical), matching
 * the strength job.
 */
export function attributeActivity(people: Array<{ slug: string; identities: Identities }>, rows: IndexRow[]): Map<string, PersonActivity> {
  const byHandle = new Map<string, string>();
  for (const p of [...people].sort((a, b) => a.slug.localeCompare(b.slug))) {
    for (const h of personHandles(p.identities)) if (!byHandle.has(h)) byHandle.set(h, p.slug);
  }
  const out = new Map<string, PersonActivity>();
  const chans = new Map<string, Set<string>>();
  for (const r of rows) {
    const slug = byHandle.get(normHandle(r.handle));
    if (!slug) continue;
    let pa = out.get(slug);
    if (!pa) {
      pa = { rows: [], activity: { sent: 0, received: 0, dmMessages: 0, groupMessages: 0, channels: [], theirLastMs: null } };
      out.set(slug, pa);
      chans.set(slug, new Set());
    }
    pa.rows.push({ platform: r.platform, wk: r.wk, n: r.n });
    const a = pa.activity;
    if (r.from_me) a.sent += r.n;
    else {
      a.received += r.n;
      a.theirLastMs = Math.max(a.theirLastMs ?? 0, r.last_ms);
    }
    if (r.conv_kind === "dm") a.dmMessages += r.n;
    else a.groupMessages += r.n;
    chans.get(slug)!.add(r.platform);
  }
  for (const [slug, pa] of out) pa.activity.channels = [...chans.get(slug)!].sort();
  return out;
}

// ---------------------------------------------------------------------------
// Relationship stats
// ---------------------------------------------------------------------------

export interface PersonSummary {
  slug: string;
  name: string;
  score: number | null;
  band: Band;
  daysSinceLast: number | null;
  driftThreshold: number | null;
  tags: string[];
}

export interface Stats {
  total: number;
  scored: number;
  drifting: PersonSummary[];
  histogram: Array<{ label: string; count: number }>;
  perTag: Array<{ tag: string; count: number }>;
  perRole: Array<{ role: string; count: number }>;
  weeklyByTier: { tiers: Band[]; weeks: Array<{ wk: number; start: string; counts: Record<string, number> }> };
  top: PersonSummary[];
  channelMix: Array<{ channel: string; count: number }>;
}

const summary = (p: Person): PersonSummary => ({
  slug: p.slug,
  name: p.name,
  score: p.score,
  band: p.band,
  daysSinceLast: p.daysSinceLast,
  driftThreshold: p.driftThreshold,
  tags: p.tags,
});

/** `people` decide the tags shown: pass stripOwnerOnly copies for any payload that leaves the page. */
export function computeStats(people: Person[], activity: Map<string, PersonActivity>, now: number, weeks = 26): Stats {
  const histogram = Array.from({ length: 10 }, (_, i) => ({ label: i === 9 ? "90–100" : `${i * 10}–${i * 10 + 9}`, count: 0 }));
  for (const p of people) if (p.score !== null) histogram[Math.max(0, Math.min(9, Math.floor(p.score / 10)))].count++;
  const tagsSeen = new Set(people.flatMap((p) => p.tags));
  const perTag = TAG_VOCABULARY.filter((t) => !OWNER_ONLY_TAGS.includes(t) || tagsSeen.has(t)).map((tag) => ({
    tag: tag as string,
    count: people.filter((p) => p.tags.includes(tag)).length,
  }));
  perTag.push({ tag: "untagged", count: people.filter((p) => !p.tags.length).length });
  const perRole = ROLE_VOCABULARY.map((role) => ({ role: role as string, count: people.filter((p) => p.roles.includes(role)).length }));
  perRole.push({ role: "none", count: people.filter((p) => !p.roles.length).length });

  const cur = weekIndex(now);
  const first = cur - weeks + 1;
  const tierWeeks = Array.from({ length: weeks }, (_, i) => ({ wk: first + i, start: weekStart(first + i), counts: {} as Record<string, number> }));
  const mix = new Map<string, number>();
  for (const p of people) {
    const pa = activity.get(p.slug);
    if (!pa) continue;
    for (const r of pa.rows) {
      mix.set(r.platform, (mix.get(r.platform) ?? 0) + r.n);
      if (r.wk < first || r.wk > cur) continue;
      const c = tierWeeks[r.wk - first].counts;
      c[p.band] = (c[p.band] ?? 0) + r.n;
    }
  }
  return {
    total: people.length,
    scored: people.filter((p) => p.score !== null).length,
    histogram,
    perTag,
    perRole,
    weeklyByTier: { tiers: [...BANDS], weeks: tierWeeks },
    top: sortPeople(people.filter((p) => p.score !== null), "score", "desc").slice(0, 20).map(summary),
    drifting: people
      .filter((p) => p.drifting)
      .sort((a, b) => (b.daysSinceLast ?? 0) - (a.daysSinceLast ?? 0))
      .map(summary),
    channelMix: [...mix.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).map(([channel, count]) => ({ channel, count })),
  };
}
