// Action preview modal on /dashboard and /history (#2805: moved out of inline
// handlers in dashboard.ejs, history.ejs and partials/action-rows.ejs /
// draft-preview.ejs, which the CSP blocks). The modal body is swapped in by htmx,
// so every handler is delegated from the document.

// #36: dashboard recipient override. POSTs to the same v1 endpoint the
// PWA + Discord-side updates use; the API keeps status=pending.
window.saveRecipient = window.saveRecipient || async function (id) {
  var input = document.getElementById("recipient-input-" + id);
  var status = document.getElementById("recipient-status-" + id);
  if (!input || !status) return;
  var val = (input.value || "").trim();
  if (!val || val.indexOf("@") < 0) {
    status.textContent = "invalid";
    status.className = "ml-2 text-xs text-red-400";
    return;
  }
  status.textContent = "saving…";
  status.className = "ml-2 text-xs text-gray-400";
  var apiKey = localStorage.getItem("aa_api_key") || "";
  var headers = { "Content-Type": "application/json" };
  if (apiKey) headers["x-api-key"] = apiKey;
  try {
    var r = await fetch("/api/v1/actions/" + id, {
      method: "POST",
      headers: headers,
      body: JSON.stringify({
        status: "pending",
        recipientEmail: val,
        source: "dashboard_preview",
      }),
    });
    if (!r.ok) {
      var msg = "save failed (" + r.status + ")";
      try { var j = await r.json(); if (j && j.error) msg = j.error; } catch (e) {}
      status.textContent = msg;
      status.className = "ml-2 text-xs text-red-400";
      return;
    }
    status.textContent = "saved";
    status.className = "ml-2 text-xs text-green-400";
  } catch (e) {
    status.textContent = "network error";
    status.className = "ml-2 text-xs text-red-400";
  }
};

document.addEventListener('click', function (e) {
  var modal = document.getElementById('preview-modal');
  if (!modal) return;
  if (e.target === modal || e.target.closest('[data-preview-close]')) {
    modal.classList.add('hidden');
    return;
  }
  if (e.target.closest('[data-preview-open]')) {
    modal.classList.remove('hidden');
    return;
  }
  var save = e.target.closest('[data-save-recipient]');
  if (save) window.saveRecipient(save.dataset.saveRecipient);
});
