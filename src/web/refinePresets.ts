// #3234 — the quick-refine presets, as the Discord select lists them
// (crates/augmentagent-approval-discord/src/presets.rs PRESETS). The daemon
// owns the feedback text; the app only sends the id. A test pins this list to
// the Rust table.

export interface RefinePreset {
  id: string;
  label: string;
}

export const REFINE_PRESETS: readonly RefinePreset[] = [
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

export function isRefinePreset(id: string): boolean {
  return REFINE_PRESETS.some((p) => p.id === id);
}
