// #2818 — the owner answers a draft's open needs-input asks from the web
// card. The daemon re-derives the asks from the persisted draft, pairs the
// answers by position and redrafts (the Discord FillAsk path).

import * as daemon from "./daemonClient";
import { DaemonError } from "./errors";
import { MAX_ASKS } from "./needsInput.logic";

/** `POST …/approvals/:id/fill` with `{answers: string[]}`; refuses blank or malformed answers before the socket. */
export function fillApproval(actionId: string, body: unknown): Promise<daemon.ActionResult> {
  const answers = body && typeof body === "object" ? (body as Record<string, unknown>).answers : undefined;
  if (!Array.isArray(answers) || answers.length > MAX_ASKS || !answers.every((a) => typeof a === "string")) {
    throw new DaemonError("bad_request", `answers must be a list of up to ${MAX_ASKS} strings`);
  }
  if (!answers.some((a: string) => a.trim())) throw new DaemonError("bad_request", "Answer at least one question");
  return daemon.actionFillAsk({ action_id: actionId, answers });
}
