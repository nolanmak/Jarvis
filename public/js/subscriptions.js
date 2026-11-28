// /subscriptions page script (moved out of views/subscriptions.ejs for the CSP, #2805).
// Channel id → display label so we can stash a human-readable name on submit.
const channelState = new Map();
// Cached after the panel + modal load so we don't re-fetch unnecessarily.
let slackWorkspaces = [];

// --- discord status panel -----------------------------------------------
let discordConnected = false;
async function renderDiscordStatus() {
  const badge = document.getElementById('discord-status-badge');
  const body = document.getElementById('discord-status-body');
  const btn = document.getElementById('discord-connect-btn');
  try {
    const res = await fetch('/api/discord/status');
    const s = await res.json();
    discordConnected = !!s.connected;
    if (s.connected) {
      badge.textContent = 'connected';
      badge.className = 'text-xs px-2 py-0.5 rounded bg-green-900/50 text-green-300 border border-green-700/50';
      body.innerHTML = '<span class="text-gray-300">Logged in as user_id <code class="text-gray-400">' +
        escapeHtml(s.user_id || 'unknown') + '</code></span>';
      if (btn) btn.classList.add('hidden');
    } else {
      badge.textContent = 'not connected';
      badge.className = 'text-xs px-2 py-0.5 rounded bg-yellow-900/50 text-yellow-300 border border-yellow-700/50';
      body.innerHTML =
        '<p class="text-yellow-200 text-sm">Click <span class="text-gray-200 font-medium">Connect Discord</span> to grab your session via the bookmarklet — no terminal required.</p>';
      if (btn) btn.classList.remove('hidden');
    }
  } catch (e) {
    badge.textContent = 'error';
    badge.className = 'text-xs px-2 py-0.5 rounded bg-red-900/50 text-red-300 border border-red-700/50';
    body.innerHTML = '<p class="text-red-400">' + escapeHtml(e.message) + '</p>';
  }
}

// --- discord connect modal: bookmarklet + live status poll --------------
// Bookmarklet runs on https://discord.com/*. It hooks fetch+XHR to capture
// `authorization` and `x-super-properties` headers from any Discord-internal
// request (heartbeat, channel switch, etc.), then POSTs four fields to our
// /api/discord/creds endpoint. The dashboard server runs `augmentagent
// discord login` to validate + persist to Keychain.
const DISCORD_BOOKMARKLET = (function() {
  const src = '(function(){if(window.__aaDiscord)return;window.__aaDiscord=1;var ENDPOINT="' +
    window.location.origin + '/api/discord/creds";var MAX=60;var c={};var n=["authorization","x-super-properties"];' +
    'var box=document.createElement("div");box.style.cssText="position:fixed;top:20px;right:20px;background:#5865F2;color:#fff;padding:14px 18px;border-radius:8px;z-index:2147483647;font-family:system-ui,sans-serif;font-size:14px;max-width:340px;box-shadow:0 4px 14px rgba(0,0,0,.35);line-height:1.4";' +
    'box.innerHTML="<b>augmentagent</b> · capturing Discord credentials…<div id=\\"aa-msg\\" style=\\"margin-top:6px;font-size:12px;opacity:.85\\">Click any channel to fire a request faster.</div>";' +
    'document.body.appendChild(box);var msg=box.querySelector("#aa-msg");' +
    'var oX=XMLHttpRequest.prototype.setRequestHeader;XMLHttpRequest.prototype.setRequestHeader=function(k,v){var lk=(k||"").toLowerCase();if(n.indexOf(lk)>=0)c[lk]=v;return oX.apply(this,arguments)};' +
    'var oF=window.fetch;window.fetch=function(u,i){try{var h=i&&i.headers;if(h){if(h.get){n.forEach(function(k){var v=h.get(k);if(v)c[k]=v})}else if(Array.isArray(h)){h.forEach(function(p){var lk=(p[0]||"").toLowerCase();if(n.indexOf(lk)>=0)c[lk]=p[1]})}else if(typeof h==="object"){Object.keys(h).forEach(function(k){var lk=k.toLowerCase();if(n.indexOf(lk)>=0)c[lk]=h[k]})}}}catch(e){}return oF.apply(this,arguments)};' +
    'var t=0;var iv=setInterval(function(){t++;if(t>MAX){clearInterval(iv);box.style.background="#FAA61A";box.innerHTML="<b>augmentagent</b> · timed out. Click a channel and re-run the bookmarklet.";setTimeout(function(){box.remove()},8000);return}msg.textContent="Waiting ("+t+"s). Click any channel to fire a request faster.";' +
    'if(c["authorization"]&&c["x-super-properties"]){clearInterval(iv);(async function(){try{var ur=await oF("/api/v9/users/@me",{credentials:"include",headers:{authorization:c["authorization"]}});var u=await ur.json();var p={user_id:u.id,token:c["authorization"],super_properties_b64:c["x-super-properties"],user_agent:navigator.userAgent};var r=await oF(ENDPOINT,{method:"POST",headers:{"Content-Type":"application/json"},body:JSON.stringify(p),mode:"cors"});if(!r.ok){var et=await r.text();throw new Error("HTTP "+r.status+": "+et)}box.style.background="#3BA55D";box.innerHTML="<b>augmentagent</b> · ✅ connected. You can close this tab.";setTimeout(function(){box.remove()},6000)}catch(e){box.style.background="#ED4245";box.innerHTML="<b>augmentagent</b> · ❌ "+(e.message||e);setTimeout(function(){box.remove()},12000)}})()}},1000)})();';
  return 'javascript:' + encodeURIComponent(src);
})();

let discordConnectPoller = null;
function openDiscordConnectModal() {
  const modal = document.getElementById('discord-connect-modal');
  const link = document.getElementById('discord-bookmarklet-link');
  const code = document.getElementById('discord-bookmarklet-code');
  const status = document.getElementById('discord-connect-status');
  if (link) link.setAttribute('href', DISCORD_BOOKMARKLET);
  if (code) code.value = DISCORD_BOOKMARKLET;
  if (status) {
    status.className = 'text-sm text-gray-400 bg-gray-950 border border-gray-800 rounded-md p-3 text-center';
    status.textContent = 'Waiting for credentials…';
  }
  modal.classList.remove('hidden');
  // Poll status every 2s; auto-close on success.
  discordConnectPoller = setInterval(async () => {
    try {
      const res = await fetch('/api/discord/status');
      const s = await res.json();
      if (s.connected) {
        if (status) {
          status.className = 'text-sm text-green-300 bg-green-900/30 border border-green-700/50 rounded-md p-3 text-center';
          status.innerHTML = '✅ Connected as <code class="text-green-200">' + escapeHtml(s.user_id || 'unknown') + '</code>. Closing in a moment…';
        }
        clearInterval(discordConnectPoller);
        discordConnectPoller = null;
        setTimeout(() => {
          closeDiscordConnectModal();
          renderDiscordStatus();
        }, 1500);
      }
    } catch (_) { /* keep polling */ }
  }, 2000);
}

function closeDiscordConnectModal() {
  document.getElementById('discord-connect-modal').classList.add('hidden');
  if (discordConnectPoller) {
    clearInterval(discordConnectPoller);
    discordConnectPoller = null;
  }
}

async function copyDiscordBookmarklet(btn) {
  const code = document.getElementById('discord-bookmarklet-code');
  const original = btn.textContent;
  try {
    // Modern path; works on http://localhost over secure-context exemption.
    await navigator.clipboard.writeText(code.value);
    btn.textContent = 'Copied ✓';
  } catch (_) {
    // Fallback: select + execCommand (older browsers / clipboard-blocked contexts).
    code.removeAttribute('readonly');
    code.select();
    try { document.execCommand('copy'); btn.textContent = 'Copied ✓'; }
    catch (e) { btn.textContent = 'Select-all + Ctrl+C'; }
    code.setAttribute('readonly', 'readonly');
  }
  setTimeout(() => { btn.textContent = original; }, 2000);
}

// --- workspace panel ----------------------------------------------------
async function renderSlackWorkspaces() {
  const target = document.getElementById('slack-workspaces-list');
  try {
    const res = await fetch('/api/slack/workspaces');
    slackWorkspaces = await res.json();
    if (!slackWorkspaces.length) {
      target.innerHTML = '<p class="text-gray-500 italic">No workspaces connected yet. Click <span class="font-medium">Connect workspace</span> above.</p>';
    } else {
      target.innerHTML = slackWorkspaces
        .map((w) =>
          '<div class="flex items-center justify-between py-1.5 gap-2">' +
            '<span class="min-w-0 truncate">' +
              '<span class="font-medium text-white">' + escapeHtml(w.team_name) + '</span>' +
              ' <span class="text-gray-500">(' + escapeHtml(w.team_id) + ')</span>' +
            '</span>' +
            '<span class="flex gap-2 shrink-0">' +
              '<button type="button" data-action="open-channel-manager" data-team-id="' + escapeHtml(w.team_id) + '" data-team-name="' + escapeHtml(w.team_name) + '" ' +
                'class="text-xs px-2 py-0.5 rounded bg-accent text-white hover:bg-accent/90">Manage channels</button>' +
              '<button type="button" data-action="remove-workspace" data-team-id="' + escapeHtml(w.team_id) + '" ' +
                'class="text-xs text-red-400 hover:text-red-300">Disconnect</button>' +
            '</span>' +
          '</div>'
        )
        .join('');
    }
    populateSlackWorkspaceSelect();
  } catch (e) {
    target.innerHTML = '<p class="text-red-400">Failed to load workspaces: ' + escapeHtml(e.message) + '</p>';
  }
}

function escapeHtml(s) {
  return String(s || '')
    .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}

async function removeWorkspace(teamId) {
  if (!confirm('Disconnect workspace ' + teamId + '? Subscriptions on this workspace stop polling.')) return;
  const res = await fetch('/api/slack/workspaces/' + encodeURIComponent(teamId), { method: 'DELETE' });
  if (res.ok) { renderSlackWorkspaces(); }
  else { alert('Failed to disconnect workspace'); }
}

function populateSlackWorkspaceSelect() {
  const sel = document.getElementById('slack-workspace-select');
  if (!sel) return;
  sel.innerHTML =
    '<option value="">Select a workspace…</option>' +
    slackWorkspaces
      .map((w) => '<option value="' + escapeHtml(w.team_id) + '">' + escapeHtml(w.team_name) + '</option>')
      .join('');
}

// --- modal lifecycle ----------------------------------------------------
function openAddModal() {
  document.getElementById('add-modal').classList.remove('hidden');
  onPlatformChange(); // Reset state to current platform's flow.
}

function closeAddModal() {
  document.getElementById('add-modal').classList.add('hidden');
  document.getElementById('add-form').reset();
  document.getElementById('add-error').classList.add('hidden');
  document.getElementById('submit-btn').disabled = true;
}

// --- step orchestration -------------------------------------------------
function showStep(id, on) {
  document.getElementById(id).classList.toggle('hidden', !on);
}

function setSubmitEnabled() {
  const channel = document.getElementById('channel-select').value;
  const platform = document.getElementById('platform-select').value;
  let ready = !!channel;
  if (platform === 'slack') {
    const ws = document.getElementById('slack-workspace-select').value;
    ready = ready && !!ws;
  }
  document.getElementById('submit-btn').disabled = !ready;
}

function onPlatformChange() {
  const platform = document.getElementById('platform-select').value;
  const srcSel = document.getElementById('source-type');
  document.getElementById('add-error').classList.add('hidden');

  if (platform === 'slack') {
    // Step 2 = workspace (Slack-only).
    showStep('step-workspace', true);
    document.getElementById('source-step-num').textContent = '3';
    document.getElementById('channel-step-num').textContent = '4';
    document.getElementById('mode-step-num').textContent = '5';

    srcSel.innerHTML = [
      '<option value="slack_dm">DMs / group DMs</option>',
      '<option value="slack_channel">Public / private channels</option>',
    ].join('');

    const hasWs = slackWorkspaces.length > 0;
    showStep('no-workspaces', !hasWs);
    document.getElementById('slack-workspace-select').classList.toggle('hidden', !hasWs);
    // Defer source/channel/mode until a workspace is picked.
    showStep('step-source-type', false);
    showStep('step-channel', false);
    showStep('step-mode', false);
    showStep('guild-picker', false);
  } else {
    // Discord: workspace step skipped, but still gate on connection status.
    showStep('step-workspace', false);
    document.getElementById('source-step-num').textContent = '2';
    document.getElementById('channel-step-num').textContent = '3';
    document.getElementById('mode-step-num').textContent = '4';

    srcSel.innerHTML = [
      '<option value="dm">DM</option>',
      '<option value="guild">Guild channel</option>',
    ].join('');
    if (!discordConnected) {
      showStep('step-source-type', false);
      showStep('step-channel', false);
      showStep('step-mode', false);
      const err = document.getElementById('add-error');
      err.textContent = 'Discord is not connected yet — see the Connections panel above.';
      err.classList.remove('hidden');
    } else {
      showStep('step-source-type', true);
      showStep('step-channel', true);
      showStep('step-mode', true);
      loadSources();
    }
  }
  setSubmitEnabled();
}

function onWorkspaceChange() {
  const ws = document.getElementById('slack-workspace-select').value;
  if (!ws) {
    showStep('step-source-type', false);
    showStep('step-channel', false);
    showStep('step-mode', false);
    setSubmitEnabled();
    return;
  }
  // Workspace selected — reveal source-type → channel → mode.
  showStep('step-source-type', true);
  showStep('step-channel', true);
  showStep('step-mode', true);
  loadSources();
}

// --- channel loading ----------------------------------------------------
async function loadSources() {
  const platform = document.getElementById('platform-select').value;
  const type = document.getElementById('source-type').value;
  const guildPicker = document.getElementById('guild-picker');
  const channelSel = document.getElementById('channel-select');
  const status = document.getElementById('channel-status');

  channelSel.innerHTML = '<option value="">—</option>';
  guildPicker.classList.add('hidden');
  status.classList.remove('hidden');
  status.textContent = 'Loading channels…';
  status.className = 'text-sm text-gray-400 mb-1';
  setSubmitEnabled();

  try {
    if (platform === 'discord' && type === 'dm') {
      const res = await fetch('/api/discord/dms');
      if (!res.ok) throw new Error(await res.text());
      const dms = await res.json();
      channelState.clear();
      channelSel.innerHTML = '<option value="">Select a DM…</option>' +
        dms.map((d) => {
          const label = 'DM: ' + d.display_name;
          channelState.set(d.id, label);
          return '<option value="' + escapeHtml(d.id) + '">' + escapeHtml(label) + '</option>';
        }).join('');
      status.classList.add('hidden');
    } else if (platform === 'discord' && type === 'guild') {
      guildPicker.classList.remove('hidden');
      const res = await fetch('/api/discord/guilds');
      if (!res.ok) throw new Error(await res.text());
      const guilds = await res.json();
      const gSel = document.getElementById('guild-select');
      gSel.innerHTML = guilds
        .map((g) => '<option value="' + escapeHtml(g.id) + '" data-name="' + escapeHtml(g.name) + '">' + escapeHtml(g.name) + '</option>')
        .join('');
      await loadGuildChannels();
      status.classList.add('hidden');
    } else if (platform === 'slack') {
      const teamId = document.getElementById('slack-workspace-select').value;
      if (!teamId) {
        status.textContent = 'Pick a workspace first.';
        return;
      }
      const slackTypes = type === 'slack_dm' ? 'im,mpim' : 'public_channel,private_channel';
      const res = await fetch('/api/slack/conversations?types=' + encodeURIComponent(slackTypes) + '&team_id=' + encodeURIComponent(teamId));
      if (res.status === 409) {
        // Orphan workspace cleaned up server-side. Refresh the panel and
        // tell the user to re-OAuth.
        const body = await res.json();
        status.innerHTML = body.error +
          ' <a href="/oauth/slack/start" class="text-accent underline">Connect workspace</a>';
        status.className = 'text-sm text-yellow-300 mb-1';
        await renderSlackWorkspaces();
        return;
      }
      if (!res.ok) {
        const body = await res.text();
        throw new Error('Slack list failed: ' + body);
      }
      const convs = await res.json();
      channelState.clear();
      if (!convs.length) {
        status.textContent = 'No ' + (type === 'slack_dm' ? 'DMs' : 'channels') + ' visible to this workspace.';
      } else {
        status.classList.add('hidden');
      }
      channelSel.innerHTML = '<option value="">Select a channel…</option>' +
        convs.map((c) => {
          channelState.set(c.id, c.display_name);
          return '<option value="' + escapeHtml(c.id) + '">' + escapeHtml(c.display_name) + '</option>';
        }).join('');
    }
  } catch (e) {
    status.textContent = 'Error: ' + e.message;
    status.className = 'text-sm text-red-400 mb-1';
  } finally {
    setSubmitEnabled();
  }
}

async function loadGuildChannels() {
  const gSel = document.getElementById('guild-select');
  const guildId = gSel.value;
  const guildName = gSel.selectedOptions[0]?.dataset?.name || 'guild';
  const channelSel = document.getElementById('channel-select');
  if (!guildId) {
    channelSel.innerHTML = '<option value="">(pick a guild)</option>';
    return;
  }
  channelSel.innerHTML = '<option value="">Loading…</option>';
  try {
    const res = await fetch('/api/discord/guilds/' + guildId + '/channels');
    const channels = await res.json();
    channelState.clear();
    channelSel.innerHTML = '<option value="">Select a channel…</option>' +
      channels.map((c) => {
        const label = '#' + c.name + ' in ' + guildName;
        channelState.set(c.id, label);
        return '<option value="' + escapeHtml(c.id) + '">' + escapeHtml(label) + '</option>';
      }).join('');
  } catch (e) {
    channelSel.innerHTML = '<option>(error)</option>';
  } finally {
    setSubmitEnabled();
  }
}

function onChannelPick() {
  const sel = document.getElementById('channel-select');
  const label = channelState.get(sel.value) || sel.value;
  document.getElementById('display-name-hidden').value = label;
  setSubmitEnabled();
}

// --- submit -------------------------------------------------------------
document.getElementById('add-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const form = e.target;
  const err = document.getElementById('add-error');
  err.classList.add('hidden');
  const body = {
    platform: form.platform.value,
    channel_id: form.channel_id.value,
    display_name: form.display_name.value,
    mode: form.mode.value,
  };
  if (form.platform.value === 'slack') {
    body.account_id = document.getElementById('slack-workspace-select').value;
  }
  if (!body.channel_id || !body.display_name) {
    err.textContent = 'Pick a channel before submitting.';
    err.classList.remove('hidden');
    return;
  }
  const res = await fetch('/api/subscriptions', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    err.textContent = await res.text();
    err.classList.remove('hidden');
    return;
  }
  const html = await res.text();
  document.getElementById('sub-table-body').innerHTML = html;
  closeAddModal();
});

// ==========================================================================
// Channel manager (bulk select with checkboxes)
// ==========================================================================
let cmTeamId = null;
let cmChannels = []; // { id, display_name, is_im, is_mpim, is_private, subscribed, mode }
let cmChecked = new Set();

async function openChannelManager(teamId, teamName) {
  cmTeamId = teamId;
  cmChannels = [];
  cmChecked = new Set();
  document.getElementById('cm-workspace-name').textContent = teamName;
  document.getElementById('cm-error').classList.add('hidden');
  document.getElementById('cm-list').innerHTML =
    '<div class="p-4 text-center text-sm text-gray-400">Loading channels…</div>';
  document.getElementById('channels-modal').classList.remove('hidden');
  document.getElementById('cm-search').value = '';
  document.getElementById('cm-filter').value = 'all';

  try {
    const res = await fetch('/api/slack/workspaces/' + encodeURIComponent(teamId) + '/channels');
    if (res.status === 409) {
      const body = await res.json();
      const err = document.getElementById('cm-error');
      err.innerHTML = body.error +
        ' <a href="/oauth/slack/start" class="text-accent underline">Reconnect</a>';
      err.classList.remove('hidden');
      document.getElementById('cm-list').innerHTML = '';
      await renderSlackWorkspaces();
      return;
    }
    if (!res.ok) {
      const errBody = await res.text();
      throw new Error(errBody);
    }
    cmChannels = await res.json();
    // Pre-check anything already subscribed.
    for (const c of cmChannels) {
      if (c.subscribed) cmChecked.add(c.id);
    }
    renderCmList();
  } catch (e) {
    document.getElementById('cm-list').innerHTML = '';
    const err = document.getElementById('cm-error');
    err.textContent = 'Failed to load channels: ' + (e.message || e);
    err.classList.remove('hidden');
  }
}

function closeChannelManager() {
  document.getElementById('channels-modal').classList.add('hidden');
  cmTeamId = null;
  cmChannels = [];
  cmChecked = new Set();
}

function visibleChannels() {
  const filter = document.getElementById('cm-filter').value;
  const q = (document.getElementById('cm-search').value || '').toLowerCase().trim();
  return cmChannels.filter((c) => {
    if (filter === 'dms' && !(c.is_im || c.is_mpim)) return false;
    if (filter === 'channels' && (c.is_im || c.is_mpim)) return false;
    if (filter === 'subscribed' && !cmChecked.has(c.id)) return false;
    if (q && !(c.display_name || '').toLowerCase().includes(q)) return false;
    return true;
  });
}

function renderCmList() {
  const list = document.getElementById('cm-list');
  const visible = visibleChannels();
  if (!cmChannels.length) {
    list.innerHTML = '<div class="p-4 text-center text-sm text-gray-400">No channels visible to this workspace.</div>';
  } else if (!visible.length) {
    list.innerHTML = '<div class="p-4 text-center text-sm text-gray-400">No channels match your filter.</div>';
  } else {
    list.innerHTML = visible
      .map((c) => {
        const checked = cmChecked.has(c.id) ? 'checked' : '';
        const kind = c.is_im ? 'DM' : c.is_mpim ? 'GROUP' : c.is_private ? 'PRIV' : 'CH';
        const modeBadge = c.subscribed
          ? '<span class="text-xs px-1.5 py-0.5 rounded bg-green-900/50 text-green-300 border border-green-700/50">' + escapeHtml(c.mode || 'sub') + '</span>'
          : '';
        return (
          '<label class="flex items-center gap-3 px-3 py-2 hover:bg-gray-900 cursor-pointer">' +
            '<input type="checkbox" data-id="' + escapeHtml(c.id) + '" ' + checked +
              ' class="rounded border-gray-700 bg-gray-900 text-accent focus:ring-accent" />' +
            '<span class="text-xs text-gray-500 font-mono w-12 shrink-0">' + kind + '</span>' +
            '<span class="text-sm text-gray-200 flex-1 truncate">' + escapeHtml(c.display_name) + '</span>' +
            modeBadge +
          '</label>'
        );
      })
      .join('');
  }
  document.getElementById('cm-count').textContent =
    cmChecked.size + ' selected · ' + visible.length + ' shown · ' + cmChannels.length + ' total';
}

function cmToggle(id, on) {
  if (on) cmChecked.add(id); else cmChecked.delete(id);
  renderCmList();
}

function cmSelectAll(on) {
  for (const c of visibleChannels()) {
    if (on) cmChecked.add(c.id); else cmChecked.delete(c.id);
  }
  renderCmList();
}

async function cmApply(replace) {
  if (!cmTeamId) return;
  const mode = document.getElementById('cm-mode').value;
  const channels = cmChannels
    .filter((c) => cmChecked.has(c.id))
    .map((c) => ({ id: c.id, display_name: c.display_name }));
  const err = document.getElementById('cm-error');
  err.classList.add('hidden');
  if (!channels.length && !replace) {
    err.textContent = 'Select at least one channel.';
    err.classList.remove('hidden');
    return;
  }
  const res = await fetch('/api/slack/workspaces/' + encodeURIComponent(cmTeamId) + '/subscribe', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ mode, channels, replace }),
  });
  if (!res.ok) {
    err.textContent = 'Subscribe failed: ' + (await res.text());
    err.classList.remove('hidden');
    return;
  }
  const html = await res.text();
  document.getElementById('sub-table-body').innerHTML = html;
  closeChannelManager();
}

// Subscription-row actions (were inline in partials/subscription-rows.ejs).
async function updateMode(id, mode) {
  const res = await fetch('/api/subscriptions/' + id, {
    method: 'PUT',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ mode }),
  });
  if (!res.ok) { alert('update failed: ' + await res.text()); return; }
  document.getElementById('sub-table-body').innerHTML = await res.text();
}

async function removeSubscription(id) {
  if (!confirm('Remove this subscription?')) return;
  const res = await fetch('/api/subscriptions/' + id, { method: 'DELETE' });
  if (!res.ok) { alert('delete failed: ' + await res.text()); return; }
  document.getElementById('sub-table-body').innerHTML = await res.text();
}

// ==========================================================================
// Event wiring (the CSP blocks inline on*= handlers, #2805)
// ==========================================================================
const clickActions = {
  'open-channel-manager': (el) => openChannelManager(el.dataset.teamId, el.dataset.teamName),
  'remove-workspace': (el) => removeWorkspace(el.dataset.teamId),
  'close-channel-manager': () => closeChannelManager(),
  'cm-select-all': (el) => cmSelectAll(el.dataset.on === 'true'),
  'cm-apply': (el) => cmApply(el.dataset.replace === 'true'),
  'close-discord-connect': () => closeDiscordConnectModal(),
  'copy-discord-bookmarklet': (el) => copyDiscordBookmarklet(el),
  'close-add-modal': () => closeAddModal(),
  'remove-subscription': (el) => removeSubscription(el.dataset.subId),
};
document.addEventListener('click', (e) => {
  const el = e.target.closest('[data-action]');
  if (el && clickActions[el.dataset.action]) clickActions[el.dataset.action](el);
});
// Clicking a modal's backdrop (not its panel) closes it.
[['channels-modal', closeChannelManager],
 ['discord-connect-modal', closeDiscordConnectModal],
 ['add-modal', closeAddModal]].forEach(([id, close]) => {
  document.getElementById(id).addEventListener('click', (e) => { if (e.target === e.currentTarget) close(); });
});
document.getElementById('discord-connect-btn').addEventListener('click', openDiscordConnectModal);
document.getElementById('open-add-modal').addEventListener('click', openAddModal);
// The drag-fallback bookmarklet link must do nothing when clicked.
document.getElementById('discord-bookmarklet-link').addEventListener('click', (e) => e.preventDefault());
document.getElementById('cm-filter').addEventListener('change', renderCmList);
document.getElementById('cm-search').addEventListener('input', renderCmList);
document.getElementById('cm-list').addEventListener('change', (e) => {
  const box = e.target.closest('input[type="checkbox"][data-id]');
  if (box) cmToggle(box.dataset.id, box.checked);
});
document.getElementById('platform-select').addEventListener('change', onPlatformChange);
document.getElementById('slack-workspace-select').addEventListener('change', onWorkspaceChange);
document.getElementById('source-type').addEventListener('change', loadSources);
document.getElementById('guild-select').addEventListener('change', loadGuildChannels);
document.getElementById('channel-select').addEventListener('change', onChannelPick);
document.getElementById('sub-table-body').addEventListener('change', (e) => {
  const sel = e.target.closest('select[data-sub-mode]');
  if (sel) updateMode(sel.dataset.subMode, sel.value);
});

// Boot: load both connection panels in parallel. Modal stays closed; opening
// it triggers onPlatformChange() to set up the right step sequence based on
// current connection state.
renderSlackWorkspaces();
renderDiscordStatus();
