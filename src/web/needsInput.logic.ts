// #2818 — a draft's open needs-input asks, as the daemon persists them
// (`<!--aa:needs-input` … `-->`, one `kind|text` per line). Mirrors
// `split_needs_input` in crates/augmentagent-approval-discord/src/layout.rs:
// only the last complete fence counts, and a fence with no valid line is none.

export interface NeedsInputAsk {
  kind: string;
  text: string;
}

/** Most asks one fill_ask carries; the daemon pairs answers by position. */
export const MAX_ASKS = 20;

const OPEN = "<!--aa:needs-input\n";
const CLOSE = "\n-->";

/** The open asks on a draft, in order; `[]` when it has none. */
export function parseNeedsInput(draft: string | null | undefined): NeedsInputAsk[] {
  if (!draft) return [];
  const openAt = draft.lastIndexOf(OPEN);
  if (openAt < 0) return [];
  const bodyStart = openAt + OPEN.length;
  const closeAt = draft.indexOf(CLOSE, bodyStart);
  if (closeAt < 0) return [];
  const asks: NeedsInputAsk[] = [];
  for (const line of draft.slice(bodyStart, closeAt).split("\n")) {
    const bar = line.indexOf("|");
    if (bar < 0) continue;
    const kind = line.slice(0, bar).trim();
    const text = line.slice(bar + 1).trim();
    if (kind && text) asks.push({ kind, text });
  }
  return asks;
}

const LABELS: Readonly<Record<string, string>> = {
  scheduling: "Proposed meeting time",
  calendly: "Booking link",
  meeting_link: "Video-call link",
  share_doc: "Document link",
  intro: "Introduction",
};

/** The Discord card's label for an ask kind (`label_for` in layout.rs). */
export function askLabel(kind: string): string {
  return LABELS[kind] ?? "Detail";
}

/** The Provide-info form's `answer_0`, `answer_1`, … fields, in order; a non-string is blank. */
export function answersFromForm(body: unknown): string[] {
  const form = body && typeof body === "object" ? (body as Record<string, unknown>) : {};
  const answers: string[] = [];
  for (let n = 0; n <= MAX_ASKS && `answer_${n}` in form; n++) {
    const value = form[`answer_${n}`];
    answers.push(typeof value === "string" ? value : "");
  }
  return answers;
}
