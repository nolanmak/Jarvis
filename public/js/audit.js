// /audit page script (moved out of views/audit.ejs for the CSP, #2805).
(function () {
  const REFRESH_MS = 5000;
  let timer = null;
  let inFlight = false;
  let lastRows = [];

  function esc(s) {
    return String(s == null ? '' : s)
      .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
  }
  function truncate(s, n) {
    const str = String(s == null ? '' : s);
    if (str.length <= n) return str;
    return str.slice(0, n - 1) + '…';
  }
  function ago(tsStr) {
    const t = Date.parse(tsStr);
    if (!Number.isFinite(t)) return tsStr || '';
    const diffSec = Math.max(0, Math.floor((Date.now() - t) / 1000));
    if (diffSec < 60) return diffSec + 's ago';
    if (diffSec < 3600) return Math.floor(diffSec / 60) + 'm ago';
    if (diffSec < 86400) return Math.floor(diffSec / 3600) + 'h ago';
    return Math.floor(diffSec / 86400) + 'd ago';
  }
  function summarizeArgs(args) {
    if (args == null) return '';
    if (typeof args === 'string') return args;
    // Prefer common keys for a short summary.
    const preferred = ['file_path', 'path', 'command', 'query', 'pattern'];
    for (const k of preferred) {
      if (args[k] != null) return String(args[k]);
    }
    try { return JSON.stringify(args); } catch (_) { return ''; }
  }

  function render() {
    const filter = (document.getElementById('audit-filter').value || '').toLowerCase().trim();
    const rows = filter
      ? lastRows.filter(r => String(r.tool || '').toLowerCase().includes(filter))
      : lastRows;
    const tb = document.getElementById('audit-rows');
    if (rows.length === 0) {
      tb.innerHTML = '<tr><td colspan="5" class="px-4 py-6 text-center text-gray-500">' +
        (filter ? 'No matches.' : 'No tool calls audited yet.') +
        '</td></tr>';
      return;
    }
    tb.innerHTML = rows.map(function (r) {
      const argsShort = truncate(summarizeArgs(r.args), 80);
      const exit = r.exit_code == null ? '' : String(r.exit_code);
      const session = truncate(r.session_id || '', 24);
      return '<tr class="border-b border-gray-800/50">' +
        '<td class="px-4 py-2 font-mono text-xs text-gray-400" title="' + esc(r.ts) + '">' + esc(ago(r.ts)) + '</td>' +
        '<td class="px-4 py-2 font-mono text-xs text-gray-400" title="' + esc(r.session_id) + '">' + esc(session) + '</td>' +
        '<td class="px-4 py-2 font-mono text-white">' + esc(r.tool) + '</td>' +
        '<td class="px-4 py-2 text-xs text-gray-300 font-mono" title="' + esc(JSON.stringify(r.args || {})) + '">' + esc(argsShort) + '</td>' +
        '<td class="px-4 py-2 font-mono text-xs ' + (exit && exit !== '0' ? 'text-red-400' : 'text-gray-400') + '">' + esc(exit) + '</td>' +
      '</tr>';
    }).join('');
  }

  async function load() {
    if (inFlight) return;
    inFlight = true;
    const statusEl = document.getElementById('audit-status');
    try {
      const res = await fetch('/api/audit?limit=200', { headers: { 'accept': 'application/json' } });
      if (!res.ok) throw new Error('HTTP ' + res.status);
      const data = await res.json();
      lastRows = Array.isArray(data.rows) ? data.rows : [];
      const ts = new Date().toLocaleTimeString();
      statusEl.textContent = lastRows.length + ' record' + (lastRows.length === 1 ? '' : 's') + ' · ' + ts;
      render();
    } catch (e) {
      statusEl.textContent = 'load failed: ' + e.message;
    } finally {
      inFlight = false;
    }
  }

  document.getElementById('audit-filter').addEventListener('input', render);

  function start() { stop(); load(); timer = setInterval(load, REFRESH_MS); }
  function stop() { if (timer) { clearInterval(timer); timer = null; } }

  document.addEventListener('visibilitychange', function () {
    if (document.visibilityState === 'visible') start();
    else stop();
  });

  start();
})();
