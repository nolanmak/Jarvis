// Polls the web chat tables and tells SSE clients what changed (spec D4, §5.3).
// Cursors use `>=`, so a row written in the same millisecond as the boundary
// is never missed. Rows already emitted at the boundary are remembered by
// (id, timestamp) and not emitted again: the database file is shared with the
// whole daemon, so it commits about once a second while a turn runs, and
// re-emitting the boundary row on every commit made the open thread refetch
// and redraw its whole log every second (the "Working" flash).
// The queries are skipped while SQLite's data_version shows no new commit.

import { EventEmitter } from "node:events";
import type { ReadDb } from "./readDb";

export const POLL_INTERVAL_MS = 1_000;

export type WatchEvent = { type: "changed"; thread_id: string } | { type: "threads_changed" };

export interface ChangeWatcherOptions {
  intervalMs?: number;
  now?: () => number;
}

/** A `>=` cursor that remembers which keys it already reported at the boundary. */
class Cursor {
  private at: number;
  private seen = new Set<string>();

  constructor(start: number) {
    this.at = start;
  }

  get value(): number {
    return this.at;
  }

  /** The rows not yet reported; advances the cursor past them. */
  fresh<T>(rows: T[], key: (row: T) => string, ts: (row: T) => number): T[] {
    const out = rows.filter((r) => ts(r) > this.at || !this.seen.has(`${key(r)}@${ts(r)}`));
    const max = rows.reduce((m, r) => Math.max(m, ts(r)), this.at);
    if (max > this.at) {
      this.at = max;
      this.seen = new Set();
    }
    for (const r of rows) if (ts(r) === this.at) this.seen.add(`${key(r)}@${ts(r)}`);
    return out;
  }
}

export class ChangeWatcher extends EventEmitter {
  private readonly intervalMs: number;
  private readonly turns: Cursor;
  private readonly threads: Cursor;
  private lastVersion: number | null = null;
  private timer: NodeJS.Timeout | null = null;

  constructor(private readonly db: ReadDb, opts: ChangeWatcherOptions = {}) {
    super();
    this.intervalMs = opts.intervalMs ?? POLL_INTERVAL_MS;
    const now = (opts.now ?? Date.now)();
    this.turns = new Cursor(now);
    this.threads = new Cursor(now);
  }

  /** Starts polling; idempotent. Once started it runs until stop(). */
  start(): void {
    if (this.timer) return;
    this.timer = setInterval(() => this.tick(), this.intervalMs);
    this.timer.unref();
  }

  stop(): void {
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
  }

  /** One poll. Public for tests. */
  tick(): void {
    let version: number;
    let turnRows: ReturnType<ReadDb["turnsUpdatedSince"]>;
    let threadRows: ReturnType<ReadDb["threadsChangedSince"]>;
    try {
      version = this.db.dataVersion();
      if (version === this.lastVersion) return;
      turnRows = this.db.turnsUpdatedSince(this.turns.value);
      threadRows = this.db.threadsChangedSince(this.threads.value);
    } catch (err) {
      // A transient read error (e.g. SQLITE_BUSY) must not stop the watcher;
      // leaving lastVersion unchanged retries on the next tick.
      console.error("[web] change watcher poll failed:", (err as Error).message);
      return;
    }
    this.lastVersion = version;
    const changed = new Set(
      this.turns.fresh(turnRows, (r) => r.turn_id, (r) => r.updated_at).map((r) => r.thread_id),
    );
    for (const thread_id of changed) this.emit("event", { type: "changed", thread_id } satisfies WatchEvent);
    if (this.threads.fresh(threadRows, (r) => r.id, (r) => r.changed_at).length) {
      this.emit("event", { type: "threads_changed" } satisfies WatchEvent);
    }
  }
}
