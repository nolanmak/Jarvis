// Server-side markdown for Jarvis Dashboard answers (spec §5.4).
// Everything is HTML-escaped first; only a small whitelist of markup is then produced
// from the escaped text, so no input character can open a tag or an attribute.

const ESCAPES: Record<string, string> = {
  '&': '&amp;',
  '<': '&lt;',
  '>': '&gt;',
  '"': '&quot;',
  "'": '&#39;',
};

const ATTACHMENT_HTML = '<p class="attachment">Attachment, available in Discord</p>';
const FENCE_OPEN = /^```([\w+-]*)\s*$/;
const FENCE_CLOSE = /^```\s*$/;
const UNORDERED_ITEM = /^\s*[-*+]\s+(.*)$/;
const ORDERED_ITEM = /^\s*\d+[.)]\s+(.*)$/;
const SAFE_URL = /^https?:\/\/\S+$/i;
// `#` to `####`; rendered two levels down (h3 to h6) so they stay small in a bubble.
const HEADING = /^(#{1,4})\s+(.+?)(?:\s+#+)?\s*$/;
const TABLE_DELIMITER_CELL = /^:?-{3,}:?$/;
// Placeholder delimiter; stripped from input so it cannot be forged.
const MARK = '\u0000';

export function escapeHtml(text: string): string {
  return text.replace(/[&<>"']/g, (ch) => ESCAPES[ch]);
}

/** Escaped plain text with line breaks kept; used for approval previews. */
export function renderPlainText(text: string): string {
  return escapeHtml(normalize(text)).replace(/\n/g, '<br>');
}

export interface RenderOptions {
  /** Link for the n-th `ATTACH:` line (0-based, in `attachmentPaths` order). Without
   *  it the line renders as a pointer to Discord. */
  attachmentHref?: (n: number) => string;
}

/** The `ATTACH:` paths of an answer in link order, skipping fenced code exactly as
 *  `renderMarkdown` does, so link n always names the n-th path here. */
export function attachmentPaths(text: string): string[] {
  const lines = normalize(text).split('\n');
  const out: string[] = [];
  for (let i = 0; i < lines.length; i++) {
    if (FENCE_OPEN.test(lines[i])) {
      for (i++; i < lines.length && !FENCE_CLOSE.test(lines[i]); i++);
      continue;
    }
    if (lines[i].startsWith('ATTACH:')) out.push(lines[i].slice('ATTACH:'.length).trim());
  }
  return out;
}

/** The last path segment, for display; the directory never reaches the page. */
function fileName(rawPath: string): string {
  const parts = rawPath.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] || 'attachment';
}

export function renderMarkdown(text: string, opts: RenderOptions = {}): string {
  const lines = escapeHtml(normalize(text)).split('\n');
  const paths = opts.attachmentHref ? attachmentPaths(text) : [];
  let attachment = 0;
  const blocks: string[] = [];
  let paragraph: string[] = [];
  let list: { tag: 'ul' | 'ol'; items: string[] } | null = null;

  const flushParagraph = () => {
    if (paragraph.length) blocks.push(`<p>${paragraph.map(renderInline).join('<br>')}</p>`);
    paragraph = [];
  };
  const flushList = () => {
    if (list) blocks.push(`<${list.tag}>${list.items.map((i) => `<li>${renderInline(i)}</li>`).join('')}</${list.tag}>`);
    list = null;
  };
  const flush = () => {
    flushParagraph();
    flushList();
  };

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const fence = FENCE_OPEN.exec(line);
    if (fence) {
      flush();
      const body: string[] = [];
      // Only a bare ``` closes; an unterminated fence runs to the end of the text.
      for (i++; i < lines.length && !FENCE_CLOSE.test(lines[i]); i++) body.push(lines[i]);
      const cls = fence[1] ? ` class="language-${fence[1]}"` : '';
      blocks.push(`<pre><code${cls}>${body.join('\n')}</code></pre>`);
      continue;
    }
    if (line.startsWith('ATTACH:')) {
      flush();
      const n = attachment++;
      if (opts.attachmentHref && n < paths.length) {
        const href = escapeHtml(opts.attachmentHref(n));
        blocks.push(`<p class="attachment"><a href="${href}" download>${escapeHtml(fileName(paths[n]))}</a></p>`);
      } else {
        blocks.push(ATTACHMENT_HTML);
      }
      continue;
    }
    if (!line.trim()) {
      flush();
      continue;
    }
    const heading = HEADING.exec(line);
    if (heading) {
      flush();
      const tag = `h${heading[1].length + 2}`;
      blocks.push(`<${tag}>${renderInline(heading[2])}</${tag}>`);
      continue;
    }
    const header = line.includes('|') && i + 1 < lines.length ? tableCells(line) : null;
    const align = header ? tableAlignment(lines[i + 1], header.length) : null;
    if (header && align) {
      flush();
      const rows: string[][] = [];
      for (i += 2; i < lines.length && lines[i].trim() && lines[i].includes('|'); i++) rows.push(tableCells(lines[i]));
      i--;
      blocks.push(renderTable(header, align, rows));
      continue;
    }
    const unordered = UNORDERED_ITEM.exec(line);
    const ordered = unordered ? null : ORDERED_ITEM.exec(line);
    if (unordered || ordered) {
      flushParagraph();
      const tag = unordered ? 'ul' : 'ol';
      if (list && list.tag !== tag) flushList();
      list ??= { tag, items: [] };
      list.items.push((unordered ?? ordered)![1]);
      continue;
    }
    flushList();
    paragraph.push(line);
  }
  flush();
  return blocks.join('\n');
}

/** Cells of a pipe-table row; outer pipes are optional and `\\|` is a literal pipe. */
function tableCells(line: string): string[] {
  let row = line.trim();
  if (row.startsWith('|')) row = row.slice(1);
  if (row.endsWith('|') && !row.endsWith('\\|')) row = row.slice(0, -1);
  return row.split(/(?<!\\)\|/).map((cell) => cell.trim().replace(/\\\|/g, '|'));
}

/** Column alignments from a GFM delimiter row, or null when the line is not one for `columns` cells. */
function tableAlignment(line: string, columns: number): string[] | null {
  const cells = tableCells(line);
  if (cells.length !== columns || !cells.every((c) => TABLE_DELIMITER_CELL.test(c))) return null;
  return cells.map((c) => (c.endsWith(':') ? (c.startsWith(':') ? ' class="align-center"' : ' class="align-right"') : ''));
}

/** A table in a horizontally scrolling box; rows are padded or cut to the header's width. */
function renderTable(header: string[], align: string[], rows: string[][]): string {
  const row = (cells: string[], tag: 'th' | 'td') =>
    `<tr>${align.map((a, n) => `<${tag}${a}>${renderInline(cells[n] ?? '')}</${tag}>`).join('')}</tr>`;
  return `<div class="j-table"><table><thead>${row(header, 'th')}</thead><tbody>${rows.map((r) => row(r, 'td')).join('')}</tbody></table></div>`;
}

function normalize(text: string): string {
  return text.replace(/\r\n?/g, '\n').split(MARK).join('');
}

/** Inline markup over already-escaped text: code spans, http(s) links, bold, italic. */
function renderInline(escaped: string): string {
  const tokens: string[] = [];
  const hold = (html: string) => `${MARK}${tokens.push(html) - 1}${MARK}`;
  let html = emphasis(
    escaped
      .replace(/`([^`]+)`/g, (_m, code: string) => hold(`<code>${code}</code>`))
      .replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (match, label: string, url: string) =>
        SAFE_URL.test(url)
          ? hold(`<a href="${url}" rel="noopener noreferrer" target="_blank">${emphasis(label)}</a>`)
          : match,
      )
      // A bare http(s) URL is a link too. Escaped text holds `&lt;`/`&gt;`/`&quot;`/
      // `&#39;` where markup was, so the URL stops at the first of those; trailing
      // sentence punctuation (and an unmatched `)`) is left outside the link.
      .replace(/\bhttps?:\/\/[^\s\u0000]+/g, (found: string) => {
        let url = found.split(/&lt;|&gt;|&quot;|&#39;/)[0];
        while (/[.,;:!?\]]$/.test(url) || (url.endsWith(')') && !url.includes('('))) url = url.slice(0, -1);
        if (!SAFE_URL.test(url)) return found;
        return hold(`<a href="${url}" rel="noopener noreferrer" target="_blank">${url}</a>`) + found.slice(url.length);
      }),
  );
  // A link label may hold a code-span token, so restore until none remain.
  const token = new RegExp(`${MARK}(\\d+)${MARK}`, 'g');
  while (html.includes(MARK)) html = html.replace(token, (_m, n: string) => tokens[Number(n)]);
  return html;
}

function emphasis(text: string): string {
  return text
    .replace(/\*\*([^*]+?)\*\*/g, '<strong>$1</strong>')
    .replace(/\*([^*]+?)\*/g, '<em>$1</em>');
}

/** Remove Jarvis's internal draft markers (`<!--aa:needs-input …-->`, `<!--aa:assumes …-->`),
 *  closed or cut off, so previews show only what would be sent. Other comments are left alone. */
export function stripDraftAnnotations(text: string): string {
  return text.replace(/<!--aa:[\s\S]*?(?:-->|$)/g, "").replace(/\n{3,}/g, "\n\n").trimEnd();
}
