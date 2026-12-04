// Brain graph (#3096): maps the wiki graph JSON (`wiki graph --json`, #3093) to the
// shape the vendored keepos renderer reads (public/vendor/brain-graph/graph.js).
// Pure, so the server can hand the browser renderer-ready data (spec D9).

import { SERIES_COLORS } from "./charts.logic";

export type Freshness = "fresh" | "stale" | "unknown";
export type EdgeKind = "link" | "org" | "cosource";

export interface GraphNode {
  id: string;
  title: string;
  group: string;
  kind: "page" | "ghost" | "memory";
  /** Memory nodes only (#3098). */
  subtype?: "fact" | "call" | "finding";
  degree: number;
  freshness: Freshness;
  as_of_ms?: number | null;
  tags?: string[];
}

export interface GraphEdge {
  source: number | string;
  target: number | string;
  kind: EdgeKind;
  weight?: number;
}

export interface WikiGraph {
  nodes: GraphNode[];
  edges: GraphEdge[];
  groups?: Array<string | { name: string }>;
  generated_at_ms?: number;
}

/** One note as graph.js reads it. `group` indexes `groups`; ring/fade are the Jarvis patches. */
export interface BrainNote {
  id: string;
  title: string;
  folder: string;
  degree: number;
  unresolved: boolean;
  group: number;
  href: string;
  ring: string;
  fade: number;
}

export interface BrainGroup {
  name: string;
  prefixes: string[];
  color: string;
}

export interface EdgeStyle {
  width: number;
  alpha: number;
}

/** `edges` are `[sourceIndex, targetIndex, edgeStyleIndex]`. */
export interface BrainData {
  notes: BrainNote[];
  edges: Array<[number, number, number]>;
  groups: BrainGroup[];
  edgeStyles: EdgeStyle[];
  generatedAtMs: number | null;
}

/** Wiki sections, then memory (#3098), in legend order, coloured from the dashboard chart palette. */
export const SECTION_COLORS: Readonly<Record<string, string>> = {
  people: SERIES_COLORS[0],
  orgs: SERIES_COLORS[1],
  threads: SERIES_COLORS[4],
  projects: SERIES_COLORS[5],
  finance: SERIES_COLORS[6],
  memory: SERIES_COLORS[7],
};
export const EXTRA_COLORS: readonly string[] = [SERIES_COLORS[3], SERIES_COLORS[2]];

/** Amber ring for stale pages: the `--j-warn` token of the dark theme the graph surface always uses. */
export const STALE_RING = "#fbbf24";
/** Pages with unknown freshness draw at this opacity. */
export const UNKNOWN_FADE = 0.45;

/** Edge style table: link solid, org thicker, cosource faint and stronger with weight. */
export const EDGE_STYLES: readonly EdgeStyle[] = [
  { width: 0.75, alpha: 1 }, // link
  { width: 1.6, alpha: 1 }, // org
  { width: 0.6, alpha: 0.35 }, // cosource, weight 1
  { width: 0.8, alpha: 0.55 }, // cosource, weight 2
  { width: 1.0, alpha: 0.8 }, // cosource, weight 3+
];

export function edgeStyleIndex(kind: string, weight = 1): number {
  if (kind === "org") return 1;
  if (kind === "cosource") return 2 + Math.max(0, Math.min(2, Math.round(weight || 1) - 1));
  return 0;
}

export function freshnessStyle(freshness: string): { ring: string; fade: number } {
  if (freshness === "stale") return { ring: STALE_RING, fade: 1 };
  if (freshness === "unknown") return { ring: "", fade: UNKNOWN_FADE };
  return { ring: "", fade: 1 };
}

const SLUG_RE = /^[A-Za-z0-9][A-Za-z0-9_.-]*$/;

/**
 * Dashboard link for a node. People pages open the person view. There is no
 * wiki page viewer yet, so other pages (and ghosts) get no link for now.
 */
export function nodeHref(id: string, kind: string = "page"): string {
  if (kind === "ghost") return "";
  const m = /^people\/([^/]+?)(?:\.md)?$/.exec(id);
  if (m && SLUG_RE.test(m[1])) return `/people/${encodeURIComponent(m[1])}`;
  return "";
}

/** Group list: known sections in legend order, then any others as they first appear. */
export function brainGroups(graph: WikiGraph): BrainGroup[] {
  const names: string[] = [];
  const add = (name: string | undefined) => {
    if (name && name !== "ghost" && !names.includes(name)) names.push(name);
  };
  const listed = (graph.groups || []).map((g) => (typeof g === "string" ? g : g?.name));
  const seen = [...listed, ...graph.nodes.filter((n) => n.kind !== "ghost").map((n) => n.group)];
  for (const s of Object.keys(SECTION_COLORS)) if (seen.includes(s)) add(s);
  seen.forEach(add);
  let extra = 0;
  return names.map((name) => ({
    name,
    prefixes: [`${name}/`],
    color: SECTION_COLORS[name] ?? EXTRA_COLORS[extra++ % EXTRA_COLORS.length],
  }));
}

export function toBrainData(graph: WikiGraph): BrainData {
  const groups = brainGroups(graph);
  const groupIndex = new Map(groups.map((g, i) => [g.name, i]));
  const index = new Map<string, number>();
  const notes = graph.nodes.map((n, i): BrainNote => {
    index.set(n.id, i);
    const ghost = n.kind === "ghost";
    return {
      id: n.id,
      title: n.title || n.id,
      folder: n.id.includes("/") ? n.id.slice(0, n.id.lastIndexOf("/")) : "",
      degree: n.degree || 0,
      unresolved: ghost,
      group: ghost ? -1 : (groupIndex.get(n.group) ?? -1),
      href: nodeHref(n.id, n.kind),
      ...(ghost ? { ring: "", fade: 1 } : freshnessStyle(n.freshness)),
    };
  });
  const resolve = (end: number | string): number => {
    if (typeof end === "number") return Number.isInteger(end) && end >= 0 && end < notes.length ? end : -1;
    return index.get(end) ?? -1;
  };
  const edges: Array<[number, number, number]> = [];
  for (const e of graph.edges) {
    const s = resolve(e.source);
    const t = resolve(e.target);
    if (s < 0 || t < 0 || s === t) continue;
    edges.push([s, t, edgeStyleIndex(e.kind, e.weight)]);
  }
  return { notes, edges, groups, edgeStyles: [...EDGE_STYLES], generatedAtMs: graph.generated_at_ms ?? null };
}
