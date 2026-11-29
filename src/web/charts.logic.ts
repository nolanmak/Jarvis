// Dependency-free SVG charts for the People / CRM pages (#2797). Server-side
// strings, rendered with <%- %>; every label is escaped here. Colours come from
// the dashboard's --j-* tokens (inline style, allowed by the CSP) so charts
// follow the light and dark themes.

export const SERIES_COLORS = ["#4f8cff", "#2fb67c", "#e0a526", "#e5484d", "#a78bfa", "#22b8cf", "#ec6ab0", "#8a94a6"];

export function esc(s: unknown): string {
  return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!);
}

const TEXT = "fill: rgb(var(--j-muted)); font-size: 11px;";
const GRID = "stroke: rgb(var(--j-line)); stroke-width: 1;";
const BAR = "fill: rgb(var(--j-accent));";

function frame(w: number, h: number, title: string, inner: string): string {
  return `<svg viewBox="0 0 ${w} ${h}" width="100%" role="img" aria-label="${esc(title)}" preserveAspectRatio="xMinYMin meet" style="max-width:${w}px;display:block"><title>${esc(title)}</title>${inner}</svg>`;
}

/** Horizontal bars: one row per item, value label at the end. */
export function barChart(title: string, items: Array<{ label: string; value: number; href?: string; color?: string; dot?: string }>): string {
  const rowH = 24;
  const labelW = 130;
  const w = 520;
  const h = Math.max(1, items.length) * rowH + 8;
  const max = Math.max(1, ...items.map((i) => i.value));
  const barW = w - labelW - 50;
  const rows = items
    .map((it, i) => {
      const y = 4 + i * rowH;
      const bw = Math.max(it.value > 0 ? 2 : 0, (it.value / max) * barW);
      // `dot`: draw the row label as a small coloured circle (name kept for assistive tech only).
      const label = it.dot
        ? `<circle cx="${labelW - 12}" cy="${y + 12}" r="4" style="fill:${it.dot}" role="img" aria-label="${esc(it.label)}"><title>${esc(it.label)}</title></circle>`
        : `<text x="${labelW - 8}" y="${y + 15}" text-anchor="end" style="${TEXT}">${esc(it.label)}</text>`;
      const bar = `<rect x="${labelW}" y="${y + 4}" width="${bw.toFixed(1)}" height="${rowH - 8}" rx="3" style="${it.color ? `fill:${it.color}` : BAR}"><title>${esc(it.label)}: ${it.value}</title></rect>`;
      const val = `<text x="${(labelW + bw + 6).toFixed(1)}" y="${y + 15}" style="${TEXT}">${it.value}</text>`;
      const row = label + bar + val;
      return it.href ? `<a href="${esc(it.href)}">${row}</a>` : row;
    })
    .join("");
  return frame(w, h, title, items.length ? rows : `<text x="8" y="20" style="${TEXT}">No data</text>`);
}

/** Vertical columns (histogram). */
export function columnChart(title: string, buckets: Array<{ label: string; value: number }>): string {
  const w = 520;
  const h = 200;
  const pad = { l: 30, r: 8, t: 10, b: 28 };
  const max = Math.max(1, ...buckets.map((b) => b.value));
  const cw = (w - pad.l - pad.r) / Math.max(1, buckets.length);
  const ph = h - pad.t - pad.b;
  let inner = `<line x1="${pad.l}" y1="${h - pad.b}" x2="${w - pad.r}" y2="${h - pad.b}" style="${GRID}"/>`;
  inner += `<text x="${pad.l - 4}" y="${pad.t + 8}" text-anchor="end" style="${TEXT}">${max}</text>`;
  buckets.forEach((b, i) => {
    const bh = (b.value / max) * ph;
    const x = pad.l + i * cw;
    inner += `<rect x="${(x + 3).toFixed(1)}" y="${(h - pad.b - bh).toFixed(1)}" width="${Math.max(1, cw - 6).toFixed(1)}" height="${bh.toFixed(1)}" rx="2" style="${BAR}"><title>${esc(b.label)}: ${b.value}</title></rect>`;
    inner += `<text x="${(x + cw / 2).toFixed(1)}" y="${h - pad.b + 14}" text-anchor="middle" style="${TEXT}">${esc(b.label)}</text>`;
  });
  return frame(w, h, title, inner);
}

/** Stacked weekly columns with a legend; `series` order sets stacking order. */
export function stackedColumns(
  title: string,
  weeks: Array<{ start: string; counts: Record<string, number> }>,
  series: string[],
  colors: Record<string, string> = {},
  labels: Record<string, string> = {},
): string {
  const w = 640;
  const h = 220;
  const pad = { l: 34, r: 8, t: 30, b: 24 };
  const color = (s: string, i: number) => colors[s] ?? SERIES_COLORS[i % SERIES_COLORS.length];
  const totals = weeks.map((wk) => series.reduce((n, s) => n + (wk.counts[s] ?? 0), 0));
  const max = Math.max(1, ...totals);
  const cw = (w - pad.l - pad.r) / Math.max(1, weeks.length);
  const ph = h - pad.t - pad.b;
  let inner = `<line x1="${pad.l}" y1="${h - pad.b}" x2="${w - pad.r}" y2="${h - pad.b}" style="${GRID}"/>`;
  inner += `<text x="${pad.l - 4}" y="${pad.t + 8}" text-anchor="end" style="${TEXT}">${max}</text>`;
  let lx = pad.l;
  series.forEach((s, i) => {
    inner += `<rect x="${lx}" y="6" width="10" height="10" rx="2" style="fill:${color(s, i)}"/><text x="${lx + 14}" y="15" style="${TEXT}">${esc(labels[s] ?? s)}</text>`;
    lx += 24 + (labels[s] ?? s).length * 7;
  });
  weeks.forEach((wk, i) => {
    let y = h - pad.b;
    const x = pad.l + i * cw;
    series.forEach((s, si) => {
      const v = wk.counts[s] ?? 0;
      if (!v) return;
      const bh = (v / max) * ph;
      y -= bh;
      inner += `<rect x="${(x + 1).toFixed(1)}" y="${y.toFixed(1)}" width="${Math.max(1, cw - 2).toFixed(1)}" height="${bh.toFixed(1)}" style="fill:${color(s, si)}"><title>${esc(wk.start)} ${esc(s)}: ${v}</title></rect>`;
    });
    const every = Math.max(1, Math.ceil(weeks.length / 6));
    if (i % every === 0) {
      inner += `<text x="${(x + cw / 2).toFixed(1)}" y="${h - pad.b + 14}" text-anchor="middle" style="${TEXT}">${esc(wk.start.slice(5))}</text>`;
    }
  });
  return frame(w, h, title, inner);
}

/** Small 0–100 meter for a score or a percentage. */
export function meter(value: number | null, label: string): string {
  const v = value === null ? 0 : Math.max(0, Math.min(100, value));
  return `<svg viewBox="0 0 100 6" width="100%" height="6" role="img" aria-label="${esc(label)}" preserveAspectRatio="none"><rect width="100" height="6" rx="3" style="fill: rgb(var(--j-elev))"/><rect width="${v.toFixed(1)}" height="6" rx="3" style="${BAR}"/></svg>`;
}
