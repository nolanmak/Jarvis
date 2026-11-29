export interface Email {
  messageId: string;
  threadId: string;
  from: string;
  subject: string;
  body: string;
  date: string;
  accountEntityId?: string;
  platform?: string;
  kind?: string;
}

export type ActionStatus =
  | "pending"
  | "approved"
  | "rejected"
  | "sent"
  | "error"
  | "timed_out"
  | "skipped"
  | "flagged"
  // #500 — armed for a future send (`actions.scheduledAtMs`), Rust-owned.
  | "scheduled";

export interface ActionRecord {
  id: string;
  messageId: string;
  threadId?: string;
  fromEmail: string;
  /// #36: Operator-editable "To:" override. NULL → fall back to fromEmail on send.
  recipientEmail?: string | null;
  // #473 envelope, added by the daemon's store; present on composed drafts.
  toEmails?: string | null;
  ccEmails?: string | null;
  bccEmails?: string | null;
  subject: string;
  originalBody?: string;
  draftBody?: string;
  status: ActionStatus;
  errorMessage?: string;
  createdAt: number;
  updatedAt: number;
  /// Populated via LEFT JOIN on emails.messageId. Absent for orphan actions (should be rare).
  platform?: string;
  kind?: string;
  /// #500/#502 — Rust-owned (absent before the daemon migrates). On a
  /// `scheduled` row: when it sends. On a `pending` row: a proposed send
  /// time, so Approve arms a schedule instead of sending.
  scheduledAtMs?: number | null;
}

/// #2816 — an armed scheduled send and the epoch-ms it fires at.
export interface ScheduledActionRecord extends ActionRecord {
  scheduledAtMs: number;
}

// #36: parse the bare email address out of a From header like
// `"Name" <addr@x>` / `Name <addr@x>` / `addr@x`. Returns the input trimmed
// if no angle-bracket form is present.
export function extractEmailAddress(from: string): string {
  if (!from) return "";
  const m = from.match(/<([^>]+)>/);
  return (m ? m[1] : from).trim();
}

// #36: minimal RFC-5322-ish sanity check — the API and UIs reject inputs that
// fail this. We don't go further (no DNS lookups, no MX checks).
export function isPlausibleEmail(s: unknown): s is string {
  if (typeof s !== "string") return false;
  const t = s.trim();
  return t.length > 2 && t.includes("@") && !t.includes(" ") && t.indexOf("@") < t.length - 1;
}

export interface Sender {
  id: string;
  email: string;
  label?: string;
  active: boolean;
  createdAt: number;
}

export interface DashboardStats {
  total: number;
  approved: number;
  rejected: number;
  sent: number;
  errored: number;
  todayCount: number;
  approvalRate: number;
}

/// Routing mode for a channel subscription. Matches Rust
/// `augmentagent_store::SubscriptionMode` serde representation.
export type SubscriptionMode = "priority" | "digest" | "store_only";

export interface ChannelSubscription {
  id: string;
  platform: string;
  channel_id: string;
  display_name: string;
  mode: SubscriptionMode;
  active: boolean;
  /// For multi-account platforms, identifies which connected account this
  /// subscription lives under (Slack team_id). NULL for single-account
  /// platforms (Discord user-token).
  account_id?: string | null;
  last_seen_message_id?: string | null;
  last_digest_at_ms?: number | null;
  created_at_ms: number;
  updated_at_ms: number;
}
