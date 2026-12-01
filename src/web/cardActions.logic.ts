// Approval card actions beyond approve/skip/revise (#2875): the QuickRefine
// presets, Recompose on a superseded draft and Decline on a calendar
// auto-accept. Pure; the daemon decides every verb.

import type { ActionRecord } from "../types";

/** Mirrors crates/augmentagent-approval-discord/src/presets.rs (ids, labels, order). */
export const REFINE_PRESETS: ReadonlyArray<{ id: string; label: string }> = [
  { id: "shorter", label: "Shorter" },
  { id: "longer", label: "Longer / more detail" },
  { id: "warmer", label: "Warmer" },
  { id: "formal", label: "More formal" },
  { id: "casual", label: "More casual" },
  { id: "add-calendar-link", label: "Add calendar link" },
  { id: "decline-politely", label: "Decline politely" },
  { id: "ack-defer", label: "Acknowledge + defer" },
  { id: "ask-clarifying", label: "Ask one clarifying question" },
  { id: "fix-grammar", label: "Tighten grammar/clarity" },
  { id: "remove-fluff", label: "Remove fluff / get to the point" },
];

/** presets.rs MAX_REDRAFT_ITERATIONS. */
export const MAX_REDRAFT_ITERATIONS = 5;

/** The daemon's actions row carries redraftCount; the dashboard schema may not. */
export type CardAction = ActionRecord & { redraftCount?: number | null };

export function isRefinePreset(id: unknown): id is string {
  return typeof id === "string" && REFINE_PRESETS.some((p) => p.id === id);
}

/** A pending draft under the redraft cap. Calendar cards have no redraft. */
export function canRefine(a: CardAction): boolean {
  return a.status === "pending" && a.platform !== "gcal" && (a.redraftCount ?? 0) < MAX_REDRAFT_ITERATIONS;
}

/** outcome.rs offers_recompose: superseded with a reason, and not for an empty draft. */
export function canRecompose(a: CardAction): boolean {
  return (a.status as string) === "superseded" && !!a.errorMessage && !a.errorMessage.includes("empty draft body");
}

/** calendar_rsvp.rs: a gcal `rsvp_auto` notice that has not been declined yet. */
export function canDecline(a: CardAction): boolean {
  return a.platform === "gcal" && a.kind === "rsvp_auto" && a.status === "sent" && !(a.draftBody ?? "").includes("\ndeclined via ");
}
