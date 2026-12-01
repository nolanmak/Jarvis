// /resume page script (moved out of views/resume.ejs for the CSP, #2805).
(function () {
  const form = document.getElementById('resume-form');
  const btn = document.getElementById('submit-btn');
  const label = document.getElementById('submit-label');
  const status = document.getElementById('status');
  const origLabel = label.textContent;

  function escapeHtml(s) {
    return String(s).replace(/[&<>"']/g, function (c) {
      return ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c];
    });
  }

  function setStatus(kind, html) {
    status.className = 'mt-5 rounded-md border p-4 text-sm fade-in ' +
      (kind === 'ok'
        ? 'border-green-700 bg-green-900/20 text-green-200'
        : kind === 'err'
          ? 'border-red-700 bg-red-900/20 text-red-200'
          : 'border-gray-700 bg-gray-800/40 text-gray-300');
    status.innerHTML = html;
  }

  form.addEventListener('submit', async function (e) {
    e.preventDefault();
    const fd = new FormData(form);
    btn.disabled = true;
    label.innerHTML = '<svg class="animate-spin h-4 w-4 inline" viewBox="0 0 24 24" fill="none"><circle cx="12" cy="12" r="10" stroke="currentColor" stroke-width="3" class="opacity-25"></circle><path d="M4 12a8 8 0 018-8" stroke="currentColor" stroke-width="3" stroke-linecap="round" class="opacity-75"></path></svg> Ingesting…';
    setStatus(
      'info',
      '<div class="flex items-start gap-3"><svg class="animate-spin h-4 w-4 mt-0.5 flex-shrink-0" viewBox="0 0 24 24" fill="none"><circle cx="12" cy="12" r="10" stroke="currentColor" stroke-width="3" class="opacity-25"></circle><path d="M4 12a8 8 0 018-8" stroke="currentColor" stroke-width="3" stroke-linecap="round" class="opacity-75"></path></svg><div><div class="font-medium text-gray-200">Extracting facts with Claude</div><div class="text-gray-400 text-xs mt-1">This typically takes 60–90 seconds. Don\'t close this tab.</div></div></div>'
    );
    try {
      const res = await fetch('/api/resume', {
        method: 'POST',
        body: fd,
        headers: { Accept: 'application/json' },
      });
      const data = await res.json().catch(function () { return {}; });
      if (!res.ok || data.ok === false) {
        setStatus(
          'err',
          '<div class="font-medium">Ingest failed' + (data.code != null ? ' (exit ' + data.code + ')' : '') + '</div>' +
            (data.stderr ? '<details class="mt-2"><summary class="cursor-pointer text-xs text-red-300/80">stderr</summary><pre class="mt-2 p-2 rounded bg-gray-950 text-xs text-gray-300 overflow-x-auto whitespace-pre-wrap break-all">' + escapeHtml(data.stderr) + '</pre></details>' : '') +
            (data.stdout ? '<details class="mt-2"><summary class="cursor-pointer text-xs text-red-300/80">stdout</summary><pre class="mt-2 p-2 rounded bg-gray-950 text-xs text-gray-300 overflow-x-auto whitespace-pre-wrap break-all">' + escapeHtml(data.stdout) + '</pre></details>' : '')
        );
      } else {
        setStatus(
          'ok',
          '<div class="font-medium text-green-200">Resume ingested.</div>' +
            (data.wrote ? '<div class="text-xs text-gray-400 mt-1">' + escapeHtml(data.wrote) + '</div>' : '') +
            (data.stdout ? '<details class="mt-2"><summary class="cursor-pointer text-xs text-gray-400">Full CLI output</summary><pre class="mt-2 p-2 rounded bg-gray-950 text-xs text-gray-300 overflow-x-auto whitespace-pre-wrap break-all">' + escapeHtml(data.stdout) + '</pre></details>' : '')
        );
      }
    } catch (err) {
      setStatus('err', '<div class="font-medium">Network error</div><div class="text-xs mt-1">' + escapeHtml(err.message) + '</div>');
    } finally {
      btn.disabled = false;
      label.textContent = origLabel;
    }
  });
})();
