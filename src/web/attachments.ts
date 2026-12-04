// Download route for files Jarvis attaches to an answer (`ATTACH: <path>`, #440).
// The URL names a turn and the attachment's position in that turn's stored answer;
// the path is re-read from the answer here, never taken from the request. Mirrors
// the Discord delivery rule (crates/augmentagent-approval-discord/src/attachments.rs):
// the canonical path must sit under the canonical wiki root (symlinks resolved
// first), be a regular file, and stay under a size cap. Mount behind requireAuth.

import fs from "node:fs";
import path from "node:path";
import { Router, type Request, type Response } from "express";
import { attachmentPaths } from "./markdown.logic";

/** Generous next to Discord's 8 MiB bot cap: the app has no upload limit to meet. */
export const MAX_WEB_ATTACHMENT_BYTES = 25 * 1024 * 1024;

const TURN_ID_RE = /^[\w-]{1,80}$/;
const INDEX_RE = /^\d{1,2}$/;
const TYPES: Record<string, string> = {
  ".pdf": "application/pdf",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".gif": "image/gif",
  ".webp": "image/webp",
  ".csv": "text/csv; charset=utf-8",
  ".txt": "text/plain; charset=utf-8",
  ".md": "text/markdown; charset=utf-8",
  ".json": "application/json",
  ".docx": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
  ".xlsx": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
  ".pptx": "application/vnd.openxmlformats-officedocument.presentationml.presentation",
  ".zip": "application/zip",
};

export interface AttachmentDeps {
  /** The stored Jarvis answer for a turn, or null. */
  answer: (turnId: string) => string | null;
  wikiDir: () => string;
}

/** The canonical file `raw` names under the wiki, or null when it is not allowed. */
async function resolveUnderWiki(wikiDir: string, raw: string): Promise<string | null> {
  if (!raw) return null;
  try {
    const root = await fs.promises.realpath(wikiDir);
    const real = await fs.promises.realpath(path.isAbsolute(raw) ? raw : path.join(root, raw));
    return real.startsWith(root + path.sep) ? real : null;
  } catch {
    return null;
  }
}

export function createAttachmentRoutes(deps: AttachmentDeps): Router {
  const router = Router();
  router.get("/web/turns/:id/attachments/:n", async (req: Request, res: Response) => {
    const notFound = () => res.status(404).type("text/plain").send("Not found");
    const turnId = String(req.params.id);
    const n = String(req.params.n);
    if (!TURN_ID_RE.test(turnId) || !INDEX_RE.test(n)) return notFound();
    const answer = deps.answer(turnId);
    const raw = answer === null ? undefined : attachmentPaths(answer)[Number(n)];
    if (raw === undefined) return notFound();
    const file = await resolveUnderWiki(deps.wikiDir(), raw);
    if (!file) return notFound();
    let handle: fs.promises.FileHandle | null = null;
    try {
      // Stat the descriptor we stream from, so the checked file is the one sent.
      handle = await fs.promises.open(file, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW);
      const stat = await handle.stat();
      if (!stat.isFile() || stat.size > MAX_WEB_ATTACHMENT_BYTES) {
        await handle.close();
        return notFound();
      }
      const name = path.basename(file);
      res.set({
        "Content-Type": TYPES[path.extname(name).toLowerCase()] ?? "application/octet-stream",
        "Content-Length": String(stat.size),
        "Content-Disposition": `attachment; filename*=UTF-8''${encodeURIComponent(name)}`,
        "X-Content-Type-Options": "nosniff",
        "Cache-Control": "private, no-store",
      });
      const stream = handle.createReadStream();
      handle = null; // the stream owns and closes it
      stream.on("error", () => res.destroy());
      stream.pipe(res);
    } catch {
      if (handle) await handle.close().catch(() => undefined);
      if (!res.headersSent) notFound();
    }
  });
  return router;
}
