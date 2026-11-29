// #2824 — who an approval card's draft goes to. Composed drafts carry their
// recipients in the #473 envelope (toEmails/ccEmails/bccEmails) and fromEmail
// is the owner's sending account; reply drafts go to fromEmail, the person
// being replied to, unless the recipientEmail override (#36) is set.

export interface CardRecipientFields {
  fromEmail: string;
  recipientEmail?: string | null;
  toEmails?: string | null;
  ccEmails?: string | null;
  bccEmails?: string | null;
}

const present = (v: string | null | undefined): string => (v ?? "").trim();

/** "To … · Cc … · Bcc …", with empty parts left out. */
export function cardRecipients(a: CardRecipientFields): string {
  const to = present(a.toEmails) || present(a.recipientEmail) || a.fromEmail;
  const parts = [`To ${to}`];
  if (present(a.ccEmails)) parts.push(`Cc ${present(a.ccEmails)}`);
  if (present(a.bccEmails)) parts.push(`Bcc ${present(a.bccEmails)}`);
  return parts.join(" · ");
}
