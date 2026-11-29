// /queue page script (moved out of views/queue.ejs for the CSP, #2805).
const apiKey = localStorage.getItem("aa_api_key") || "";
const headers = apiKey ? { "x-api-key": apiKey } : {};

async function load() {
  try {
    const r = await fetch("/api/v1/actions?status=pending&limit=50", { headers });
    if (!r.ok) { document.getElementById("status").textContent = "Auth required — set aa_api_key in localStorage."; return; }
    const data = await r.json();
    render(data.actions || []);
  } catch (e) {
    document.getElementById("status").textContent = "Offline — cached shell.";
  }
}

function escHtml(s) {
  return String(s == null ? "" : s)
    .replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;").replace(/'/g, "&#39;");
}

function render(actions) {
  const q = document.getElementById("queue");
  document.getElementById("status").textContent = actions.length + " pending";
  q.innerHTML = "";
  for (const a of actions) {
    const el = document.createElement("div");
    el.className = "card";
    // #2707: read-only. Decisions go through the real approval handler
    // (Discord), never a status write from this page.
    const to = a.recipientEmail || a.fromEmail || "";
    el.innerHTML =
      "<strong>" + escHtml(a.subject || "(no subject)") + "</strong>" +
      "<div class='muted'>From: " + escHtml(a.fromEmail || "") + "</div>" +
      "<div class='muted'>To: " + escHtml(to) + "</div>" +
      "<pre style='white-space:pre-wrap'>" + escHtml(a.draftBody || "") + "</pre>";
    q.appendChild(el);
  }
}

// PWA + Web Push registration.
if ("serviceWorker" in navigator) {
  navigator.serviceWorker.register("/sw.js").then(async (reg) => {
    try {
      const { publicKey } = await (await fetch("/api/push/vapid")).json();
      if (!publicKey) return;
      const sub = await reg.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey: publicKey,
      });
      await fetch("/api/push/subscribe", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(sub),
      });
    } catch (e) { /* push optional; queue still works */ }
  });
}

load();
setInterval(load, 30000);
