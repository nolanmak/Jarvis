// The Brain view's graph (#3095): `augmentagent wiki graph --json`, cached on
// the wiki's git HEAD plus the newest page mtime. Concurrent requests while a
// build runs share it. The JSON is served unchanged.

import { execFile } from "node:child_process";
import fs from "node:fs/promises";
import path from "node:path";
import { defaultWikiDir } from "./people";

const GRAPH_TIMEOUT_MS = 60_000;
const MAX_GRAPH_BYTES = 64 * 1024 * 1024;

export interface BrainGraphSource {
  /** Changes whenever the graph could have changed. */
  key(): Promise<string>;
  build(): Promise<unknown>;
}

export class BrainGraphCache {
  private cached: { key: string; graph: unknown } | null = null;
  private inflight: { key: string; graph: Promise<unknown> } | null = null;

  constructor(private readonly source: BrainGraphSource) {}

  key(): Promise<string> {
    return this.source.key();
  }

  async get(): Promise<unknown> {
    const key = await this.source.key();
    if (this.cached?.key === key) return this.cached.graph;
    if (this.inflight?.key === key) return this.inflight.graph;
    const run = { key, graph: this.source.build() };
    this.inflight = run;
    try {
      const graph = await run.graph;
      this.cached = { key, graph };
      return graph;
    } finally {
      if (this.inflight === run) this.inflight = null;
    }
  }
}

const REPO = path.resolve(__dirname, "..", "..");

function run(file: string, args: string[], maxBuffer = 1024 * 1024): Promise<string> {
  return new Promise((resolve, reject) => {
    execFile(file, args, { cwd: REPO, timeout: GRAPH_TIMEOUT_MS, maxBuffer }, (err, stdout) =>
      err ? reject(err) : resolve(stdout),
    );
  });
}

/** Newest mtime over `<wiki>/<section>/` and its `*.md` pages, the files the graph reads. */
async function newestPageMtime(wikiDir: string): Promise<number> {
  let newest = 0;
  const sections = await fs.readdir(wikiDir, { withFileTypes: true }).catch(() => []);
  for (const s of sections) {
    if (!s.isDirectory() || s.name.startsWith(".")) continue;
    const dir = path.join(wikiDir, s.name);
    const files = await fs.readdir(dir).catch(() => [] as string[]);
    const stats = await Promise.all(
      [dir, ...files.filter((f) => f.endsWith(".md")).map((f) => path.join(dir, f))].map((p) =>
        fs.lstat(p).catch(() => null),
      ),
    );
    for (const st of stats) if (st && st.mtimeMs > newest) newest = st.mtimeMs;
  }
  return newest;
}

/** `<HEAD sha>:<newest page mtime>`; HEAD is empty when the wiki is not a git repo. */
export async function wikiCacheKey(wikiDir: string): Promise<string> {
  const [head, mtime] = await Promise.all([
    run("git", ["-C", wikiDir, "rev-parse", "HEAD"]).then((s) => s.trim(), () => ""),
    newestPageMtime(wikiDir),
  ]);
  return `${head}:${mtime}`;
}

function cliBinary(): string {
  return process.env.AUGMENTAGENT_BIN || path.join(REPO, "target/release/augmentagent");
}

/**
 * Runs `augmentagent --wiki-dir <wiki> wiki graph --json --include-memory` and
 * parses its stdout. Memory nodes (#3098) carry labels only, never values.
 */
export async function runGraphCli(wikiDir: string): Promise<unknown> {
  const binary = cliBinary();
  if (!path.isAbsolute(binary)) throw new Error("Jarvis CLI path must be absolute");
  const out = await run(binary, ["--wiki-dir", wikiDir, "wiki", "graph", "--json", "--include-memory"], MAX_GRAPH_BYTES);
  return JSON.parse(out);
}

let defaultCache: BrainGraphCache | null = null;

/** The process-wide cache over the configured wiki. */
export function webBrainGraph(): BrainGraphCache {
  if (!defaultCache) {
    defaultCache = new BrainGraphCache({
      key: () => wikiCacheKey(path.resolve(defaultWikiDir())),
      build: () => runGraphCli(path.resolve(defaultWikiDir())),
    });
  }
  return defaultCache;
}
