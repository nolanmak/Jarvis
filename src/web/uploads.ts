// Composer attachments: each file the owner picks, pastes or drops is staged
// owner-only in `<dir of AUGMENTAGENT_WEB_SOCKET>/web-uploads/<id>` with its
// metadata in `<id>.json`. turn.submit names the staged ids; the daemon
// classifies, converts and deletes them (crates/augmentagent-cli
// web_attachments.rs). Uploads that were never sent are swept after an hour.

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import express, { Router, type Request, type Response } from "express";
import { DaemonError } from "./errors";

/** The largest file accepted (the daemon's image cap; documents stop at 8 MiB). */
export const MAX_UPLOAD_BYTES = 20 * 1024 * 1024;
/** Files per message. */
export const MAX_ATTACHMENTS = 10;
export const STALE_UPLOAD_MS = 60 * 60 * 1000;
const MAX_NAME_CHARS = 200;
const MAX_MIME_CHARS = 100;
/** A staged upload id: a lowercase random (v4) UUID. */
export const UPLOAD_ID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

export interface StagedUpload {
  id: string;
  name: string;
  mime: string;
  size: number;
}

/** The staging directory, beside the daemon socket so both sides agree. */
export function uploadDir(): string {
  const socketPath = process.env.AUGMENTAGENT_WEB_SOCKET;
  if (!socketPath) throw new DaemonError("web_disabled", "AUGMENTAGENT_WEB_SOCKET is not set");
  return path.join(path.dirname(socketPath), "web-uploads");
}

function ensureDir(dir: string): void {
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  fs.chmodSync(dir, 0o700);
}

/** The owner's filename, minus any path and control characters. */
function cleanName(raw: string): string {
  const base = raw.split(/[/\\]/).pop() ?? "";
  // eslint-disable-next-line no-control-regex
  return base.replace(/[\u0000-\u001f\u007f]/g, "").trim().slice(0, MAX_NAME_CHARS);
}

function cleanMime(raw: string | undefined): string {
  const mime = (raw ?? "").trim().toLowerCase();
  return /^[a-z0-9.+-]+\/[a-z0-9.+-]+$/.test(mime) && mime.length <= MAX_MIME_CHARS ? mime : "application/octet-stream";
}

export function stageUpload(dir: string, rawName: string, rawMime: string | undefined, bytes: Buffer): StagedUpload {
  const name = cleanName(rawName);
  if (!name || name === "." || name === "..") throw new DaemonError("bad_request", "The file needs a name");
  if (bytes.length === 0) throw new DaemonError("bad_request", "The file is empty");
  if (bytes.length > MAX_UPLOAD_BYTES) throw new DaemonError("file_too_large", "The file is over 20 MB");
  ensureDir(dir);
  sweepStaleUploads(dir);
  const id = crypto.randomUUID();
  const upload = { name, mime: cleanMime(rawMime), size: bytes.length };
  const file = path.join(dir, id);
  // `wx` refuses to follow or overwrite anything already at the path.
  fs.writeFileSync(file, bytes, { mode: 0o600, flag: "wx" });
  fs.writeFileSync(file + ".json", JSON.stringify(upload), { mode: 0o600, flag: "wx" });
  return { id, ...upload };
}

/** True when the staged upload `id` (and its metadata) exists. */
export function uploadExists(dir: string, id: string): boolean {
  return UPLOAD_ID_RE.test(id) && fs.existsSync(path.join(dir, id)) && fs.existsSync(path.join(dir, id + ".json"));
}

export function removeUpload(dir: string, id: string): boolean {
  if (!UPLOAD_ID_RE.test(id)) return false;
  let removed = false;
  for (const f of [id, id + ".json"]) {
    try {
      fs.unlinkSync(path.join(dir, f));
      removed = true;
    } catch {
      // already gone
    }
  }
  return removed;
}

/** Delete staged files older than STALE_UPLOAD_MS (picked but never sent). */
export function sweepStaleUploads(dir: string, now = Date.now()): void {
  let names: string[];
  try {
    names = fs.readdirSync(dir);
  } catch {
    return;
  }
  for (const name of names) {
    if (!UPLOAD_ID_RE.test(name.replace(/\.json$/, ""))) continue;
    const file = path.join(dir, name);
    try {
      if (now - fs.lstatSync(file).mtimeMs > STALE_UPLOAD_MS) fs.unlinkSync(file);
    } catch {
      // raced with the daemon or another sweep
    }
  }
}

/**
 * The `attachments` of a turn body: a form sends one string or several, JSON
 * an array. Each id must name a staged upload.
 */
export function parseAttachments(raw: unknown): string[] {
  if (raw === undefined || raw === "") return [];
  const ids = Array.isArray(raw) ? raw : [raw];
  if (!ids.every((id) => typeof id === "string")) throw new DaemonError("bad_request", "attachments must be upload ids");
  if (ids.length > MAX_ATTACHMENTS) {
    throw new DaemonError("bad_request", `At most ${MAX_ATTACHMENTS} files per message`);
  }
  const dir = ids.length ? uploadDir() : "";
  for (const id of ids as string[]) {
    if (!uploadExists(dir, id)) throw new DaemonError("bad_request", "An attached file is no longer available; attach it again");
  }
  return [...new Set(ids as string[])];
}

function sendError(res: Response, err: unknown): void {
  if (err instanceof DaemonError) {
    res.status(err.status).json({ code: err.code, error: err.message });
    return;
  }
  console.error("[web] upload failed:", err);
  res.status(500).json({ code: "internal", error: "Internal error" });
}

function header(req: Request, name: string): string | undefined {
  const value = req.headers[name];
  return typeof value === "string" ? value : undefined;
}

/**
 * `POST /api/web/uploads` takes the raw bytes as application/octet-stream
 * (so the global JSON parser never touches a .json file), the URI-encoded
 * name in X-Filename and the browser's type in X-File-Type.
 * `DELETE /api/web/uploads/:id` drops one the owner removed before sending.
 * Mount behind requireAuth.
 */
export function createUploadRoutes(): Router {
  const router = Router();
  const raw = express.raw({ type: "application/octet-stream", limit: MAX_UPLOAD_BYTES });
  router.post("/api/web/uploads", (req, res) => {
    raw(req, res, (err?: unknown) => {
      try {
        if (err) {
          const status = (err as { status?: number }).status;
          throw status === 413
            ? new DaemonError("file_too_large", "The file is over 20 MB")
            : new DaemonError("bad_request", "The upload could not be read");
        }
        let name = "";
        try {
          name = decodeURIComponent(header(req, "x-filename") ?? "");
        } catch {
          throw new DaemonError("bad_request", "The file name is malformed");
        }
        const bytes = Buffer.isBuffer(req.body) ? req.body : Buffer.alloc(0);
        res.status(201).json(stageUpload(uploadDir(), name, header(req, "x-file-type"), bytes));
      } catch (e) {
        sendError(res, e);
      }
    });
  });
  router.delete("/api/web/uploads/:id", (req, res) => {
    try {
      if (!removeUpload(uploadDir(), String(req.params.id))) throw new DaemonError("upload_not_found", "No such upload");
      res.json({ ok: true });
    } catch (e) {
      sendError(res, e);
    }
  });
  return router;
}
