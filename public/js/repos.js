// /repos page script (moved out of views/repos.ejs for the CSP, #2805).
function apiKey() { return sessionStorage.getItem('aa_api_key') || ''; }
function hdrs(extra) {
  const h = Object.assign({}, extra || {});
  const k = apiKey();
  if (k) h['x-api-key'] = k;
  return h;
}
function esc(s) {
  return String(s == null ? '' : s)
    .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}

async function saveKeyAndLoad() {
  sessionStorage.setItem('aa_api_key', document.getElementById('api-key').value);
  const err = document.getElementById('key-error');
  err.classList.add('hidden');
  try {
    const res = await fetch('/api/repos', { headers: hdrs() });
    if (res.status === 401 || res.status === 503) {
      err.textContent = 'Key rejected (' + res.status + '). Check AUGMENTAGENT_API_KEY.';
      err.classList.remove('hidden');
      return;
    }
    document.getElementById('admin-body').classList.remove('hidden');
    await Promise.all([loadRepos(), loadRuns()]);
  } catch (e) {
    err.textContent = 'Failed: ' + e.message;
    err.classList.remove('hidden');
  }
}

async function loadRepos() {
  const res = await fetch('/api/repos', { headers: hdrs() });
  const repos = await res.json();
  const tb = document.getElementById('repo-rows');
  if (!repos.length) {
    tb.innerHTML = '<tr><td colspan="6" class="px-4 py-6 text-center text-gray-500">No repos allowlisted — default-deny (agent can touch nothing).</td></tr>';
    return;
  }
  tb.innerHTML = repos.map((r) =>
    '<tr class="border-b border-gray-800/50">' +
      '<td class="px-4 py-2 font-mono">' + esc(r.full_name) + '</td>' +
      '<td class="px-4 py-2 text-gray-400">' + esc(r.base_branch) + '</td>' +
      '<td class="px-4 py-2 text-gray-400 font-mono text-xs">' + (esc(r.build_cmd) || '<span class="text-gray-600">(gate skipped)</span>') + '</td>' +
      '<td class="px-4 py-2 text-gray-400">' + esc(r.max_diff_lines) + '</td>' +
      '<td class="px-4 py-2">' + (r.enabled
        ? '<span class="text-xs px-2 py-0.5 rounded bg-green-900/50 text-green-300 border border-green-700/50">enabled</span>'
        : '<span class="text-xs px-2 py-0.5 rounded bg-gray-800 text-gray-400">revoked</span>') + '</td>' +
      '<td class="px-4 py-2 text-right">' + (r.enabled
        ? '<button data-revoke-repo="' + esc(r.full_name) + '" class="text-xs text-red-400 hover:text-red-300">Revoke</button>'
        : '') + '</td>' +
    '</tr>'
  ).join('');
}

async function loadRuns() {
  const res = await fetch('/api/repos/runs?limit=100', { headers: hdrs() });
  const runs = await res.json();
  const tb = document.getElementById('run-rows');
  if (!runs.length) {
    tb.innerHTML = '<tr><td colspan="6" class="px-4 py-6 text-center text-gray-500">No agent-PR runs yet.</td></tr>';
    return;
  }
  tb.innerHTML = runs.map((r) => {
    const pending = r.status === 'pending_approval';
    const statusCls = pending ? 'bg-yellow-900/50 text-yellow-300 border border-yellow-700/50'
      : r.status === 'pr_opened' ? 'bg-green-900/50 text-green-300 border border-green-700/50'
      : r.status === 'rejected' || r.status === 'failed' ? 'bg-red-900/40 text-red-300 border border-red-700/40'
      : 'bg-gray-800 text-gray-300';
    return '<tr class="border-b border-gray-800/50">' +
      '<td class="px-4 py-2 font-mono">' + esc(r.repo_full_name) + '</td>' +
      '<td class="px-4 py-2">#' + esc(r.issue_number) + '</td>' +
      '<td class="px-4 py-2 text-gray-400">' + esc(r.diff_lines) + '</td>' +
      '<td class="px-4 py-2"><span class="text-xs px-2 py-0.5 rounded ' + statusCls + '">' + esc(r.status) + '</span></td>' +
      '<td class="px-4 py-2">' + (r.pr_url
        ? '<a href="' + esc(r.pr_url) + '" target="_blank" rel="noopener" class="text-accent underline text-xs">PR</a>'
        : '<span class="text-gray-600">—</span>') + '</td>' +
      '<td class="px-4 py-2 text-right">' + (pending
        ? '<button data-resolve-run="' + esc(r.id) + '" data-decision="approved" class="text-xs text-green-400 hover:text-green-300 mr-3">Approve</button>' +
          '<button data-resolve-run="' + esc(r.id) + '" data-decision="rejected" class="text-xs text-red-400 hover:text-red-300">Reject</button>'
        : '') + '</td>' +
    '</tr>';
  }).join('');
}

async function revokeRepo(fullName) {
  if (!confirm('Revoke ' + fullName + '? In-flight pending approvals are auto-rejected.')) return;
  const res = await fetch('/api/repos/' + fullName, { method: 'DELETE', headers: hdrs() });
  if (!res.ok) { alert('Revoke failed: ' + (await res.text())); return; }
  await Promise.all([loadRepos(), loadRuns()]);
}

async function resolveRun(id, decision) {
  const res = await fetch('/api/repos/runs/' + encodeURIComponent(id) + '/' + decision, {
    method: 'POST', headers: hdrs(),
  });
  if (!res.ok) { alert('Failed: ' + (await res.text())); return; }
  await loadRuns();
}

document.getElementById('add-repo-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const f = e.target;
  const err = document.getElementById('add-error');
  err.classList.add('hidden');
  const body = {
    full_name: f.full_name.value,
    base_branch: f.base_branch.value,
    build_cmd: f.build_cmd.value,
    blast_radius_extra: f.blast_radius_extra.value,
    max_diff_lines: f.max_diff_lines.value,
  };
  const res = await fetch('/api/repos', {
    method: 'POST',
    headers: hdrs({ 'content-type': 'application/json' }),
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    err.textContent = (await res.json()).error || 'failed';
    err.classList.remove('hidden');
    return;
  }
  f.reset();
  f.classList.add('hidden');
  await loadRepos();
});

document.getElementById('unlock-btn').addEventListener('click', () => saveKeyAndLoad());
document.getElementById('add-repo-toggle').addEventListener('click', () => {
  document.getElementById('add-repo-form').classList.toggle('hidden');
});
document.getElementById('repo-rows').addEventListener('click', (e) => {
  const b = e.target.closest('button[data-revoke-repo]');
  if (b) revokeRepo(b.dataset.revokeRepo);
});
document.getElementById('run-rows').addEventListener('click', (e) => {
  const b = e.target.closest('button[data-resolve-run]');
  if (b) resolveRun(b.dataset.resolveRun, b.dataset.decision);
});

// Auto-unlock if a key is already cached this session.
if (apiKey()) { saveKeyAndLoad(); }
