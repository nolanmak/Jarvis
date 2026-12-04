// Jarvis Dashboard browser glue (spec D9, D12, §5.4). Everything else is
// server-rendered HTML driven by htmx attributes. This file only handles
// shortcuts, pane switching, turn_id minting, SSE filtering, reloads and
// mounting the browser replay player.
(function () {
  "use strict";
  var body = document.body;
  var phone = window.matchMedia("(max-width: 767px)");

  // Swap error fragments too: they retarget themselves to the toast. A 401
  // means the Access session expired; reloading goes through the login.
  htmx.config.responseHandling = [
    { code: "204", swap: false },
    { code: "401", swap: false, error: true },
    { code: "[23]..", swap: true },
    { code: "[45]..", swap: true, error: true },
  ];
  body.addEventListener("htmx:responseError", function (e) {
    if (e.detail.xhr && e.detail.xhr.status === 401) location.reload();
  });

  // The toast clears itself after a while, whoever filled it.
  var toastTimer = null;
  function toastLater() {
    clearTimeout(toastTimer);
    toastTimer = setTimeout(function () { document.getElementById("j-toast").innerHTML = ""; }, 6000);
  }
  var NO_ANSWER = '<div class="j-toast-msg" role="alert"><span>Jarvis didn\u2019t answer. Try again.</span>' +
    '<button type="button" class="j-toast-close" data-action="dismiss-toast" aria-label="Dismiss">\u00d7</button></div>';
  function noAnswer() {
    document.getElementById("j-toast").innerHTML = NO_ANSWER;
    toastLater();
  }
  // Only error fragments Jarvis rendered (X-Jarvis-Error) may swap. A gateway
  // or proxy error page would replace the region and break its next request.
  body.addEventListener("htmx:beforeSwap", function (e) {
    var xhr = e.detail.xhr;
    if (xhr.status >= 400 && xhr.status !== 401 && !xhr.getResponseHeader("X-Jarvis-Error")) {
      e.detail.shouldSwap = false;
      noAnswer();
    }
  });
  body.addEventListener("htmx:sendError", noAnswer);
  body.addEventListener("htmx:timeout", noAnswer);

  // UUIDv7 (D12): 48-bit ms timestamp, version 7, RFC 4122 variant, random rest.
  function uuidv7() {
    var b = new Uint8Array(16);
    crypto.getRandomValues(b);
    var ms = Date.now();
    for (var i = 5; i >= 0; i--) { b[i] = ms % 256; ms = Math.floor(ms / 256); }
    b[6] = (b[6] & 0x0f) | 0x70;
    b[8] = (b[8] & 0x3f) | 0x80;
    var h = Array.prototype.map.call(b, function (x) { return (x + 256).toString(16).slice(1); }).join("");
    return h.slice(0, 8) + "-" + h.slice(8, 12) + "-" + h.slice(12, 16) + "-" + h.slice(16, 20) + "-" + h.slice(20);
  }
  window.jarvis = { uuidv7: uuidv7 };

  // Keep the layout the height of the visual viewport, so the bottom of the
  // app (composer, bottom bar) stays above the on-screen keyboard.
  var vv = window.visualViewport;
  function fit() {
    var h = vv ? vv.height : window.innerHeight;
    document.documentElement.style.setProperty("--app-h", h + "px");
    // The on-screen keyboard is up: give its space to the log, not the bottom bar.
    body.classList.toggle("kb-open", window.innerHeight - h > 120);
    if (vv && vv.offsetTop) window.scrollTo(0, 0);
  }
  if (vv) { vv.addEventListener("resize", fit); vv.addEventListener("scroll", fit); }
  fit();

  // Message times: the server renders its own zone as a fallback; show the
  // viewer's local time instead, with the full date and time on hover.
  function localTimes() {
    document.querySelectorAll("time.j-msg-time[datetime]").forEach(function (t) {
      var d = new Date(t.getAttribute("datetime"));
      if (isNaN(d.getTime())) return;
      t.textContent = d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
      t.setAttribute("title", d.toLocaleString([], { dateStyle: "medium", timeStyle: "short" }));
    });
  }
  localTimes();
  body.addEventListener("htmx:afterSwap", localTimes);

  // Panes (phones): one at a time; hidden panes are inert but stay mounted.
  function showPane(name) {
    body.dataset.pane = name;
    document.querySelectorAll(".j-pane").forEach(function (p) {
      p.inert = phone.matches && p.dataset.paneName !== name;
    });
    document.querySelectorAll("[data-pane-target]").forEach(function (b) {
      if (b.dataset.paneTarget === name) b.setAttribute("aria-current", "page");
      else b.removeAttribute("aria-current");
    });
  }
  phone.addEventListener("change", function () { showPane(body.dataset.pane); });
  showPane(body.dataset.pane);

  // Approvals rail. From 1200 px it sits inline and its open/closed state is
  // saved. Between 768 and 1199 px it is an overlay drawer that starts closed
  // (a rail left open on a wide screen must not cover the chat), and Esc or
  // the backdrop closes it.
  var wide = window.matchMedia("(min-width: 1200px)");
  var drawer = window.matchMedia("(min-width: 768px) and (max-width: 1199px)");
  var railDefault = body.dataset.rail;
  function savedRail() { try { return localStorage.getItem("jarvis.rail"); } catch (e) { return null; } }
  function railVisible() {
    var rail = document.querySelector(".j-rail");
    return rail && getComputedStyle(rail).display !== "none";
  }
  function headerToggle() { return document.querySelector("#thread-header .j-rail-toggle"); }
  // Mirror the open state and the approvals count onto the header toggle.
  function syncToggle() {
    var t = headerToggle();
    if (!t) return;
    t.setAttribute("aria-expanded", railVisible() ? "true" : "false");
    var count = document.getElementById("approvals-count");
    var badge = t.querySelector(".j-toggle-badge");
    if (badge && count) badge.textContent = count.textContent;
  }
  function setRail(state) {
    body.dataset.rail = state;
    if (wide.matches) { try { localStorage.setItem("jarvis.rail", state); } catch (e) {} }
    syncToggle();
  }
  function applyRail() {
    body.dataset.rail = wide.matches && railDefault === "auto" && savedRail() ? savedRail() : railDefault;
    syncToggle();
  }
  wide.addEventListener("change", applyRail);
  drawer.addEventListener("change", syncToggle);
  applyRail();

  // Live updates: refetch the sidebar and the open thread on every SSE (re)open,
  // the open thread on a matching `changed`, and reload after 3 errors in a row.
  var sseErrors = 0;
  function refresh(selector) {
    document.querySelectorAll(selector).forEach(function (el) { htmx.trigger(el, "jarvis:refresh"); });
  }
  body.addEventListener("htmx:sseOpen", function () { sseErrors = 0; refresh("#threads, #log, #approvals"); });
  body.addEventListener("htmx:sseError", function () { if (++sseErrors >= 3) location.reload(); });
  body.addEventListener("sse:changed", function (e) {
    var id = null;
    try { id = JSON.parse(e.detail.data).thread_id; } catch (err) { return; }
    if (id && id === body.dataset.thread) refresh("#log");
  });

  // Composer (D12): the turn_id survives retries of the same text. It is
  // re-minted after a 2xx, after a 4xx other than 409 turn_conflict, and on edit.
  var composer = document.getElementById("composer");
  var input = composer && composer.querySelector("textarea");
  var turnId = composer && composer.querySelector("[name=turn_id]");
  var chat = document.querySelector(".j-chat-body");
  function grow() { input.style.height = "auto"; input.style.height = input.scrollHeight + "px"; }
  if (composer) {
    turnId.value = uuidv7();
    input.addEventListener("input", function () { turnId.value = uuidv7(); grow(); });
    input.addEventListener("keydown", function (e) {
      if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); composer.requestSubmit(); }
    });
    composer.addEventListener("htmx:confirm", function (e) {
      if ((!input.value.trim() && !attachedIds().length) || input.readOnly) return e.preventDefault();
      if (pendingUploads) { e.preventDefault(); composerError("Wait for the files to finish uploading."); }
    });
    // Read-only rather than disabled while sending, so the focus and the
    // on-screen keyboard stay put.
    composer.addEventListener("htmx:beforeRequest", function () { input.readOnly = true; });
    // Tapping Send keeps focus (and the keyboard) on the textarea.
    composer.querySelector(".j-send").addEventListener("mousedown", function (e) { e.preventDefault(); });
    if (!phone.matches && !document.querySelector(".j-msg")) input.focus();
  }

  // Attachments: a file uploads as soon as it is picked, pasted or dropped,
  // and its chip carries a hidden `attachments` input with the staged id.
  var attachList = document.getElementById("attach-list");
  var attachInput = document.getElementById("attach-input");
  var pendingUploads = 0;
  var MAX_FILES = 10, MAX_BYTES = 20 * 1024 * 1024;
  function svg(d) {
    return '<svg class="j-icon" viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">' + d + "</svg>";
  }
  var FILE_ICON = svg('<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"/><path d="M14 3v5h5"/>');
  var CLOSE_ICON = svg('<path d="M6 6l12 12M18 6 6 18"/>');
  function fmtBytes(n) { return n >= 1048576 ? (n / 1048576).toFixed(1) + " MB" : n >= 1024 ? Math.round(n / 1024) + " KB" : n + " B"; }
  function attachedIds() {
    if (!attachList) return [];
    return Array.prototype.map.call(attachList.querySelectorAll("input[name=attachments]"), function (i) { return i.value; });
  }
  function composerError(message) {
    var box = document.getElementById("composer-error");
    box.innerHTML = '<div class="j-toast-msg" role="alert"><span></span><button type="button" class="j-toast-close" data-action="dismiss-toast" aria-label="Dismiss">×</button></div>';
    box.querySelector("span").textContent = message;
  }
  function dropChip(chip) {
    if (chip._abort) chip._abort.abort();
    if (chip.dataset.id) fetch("/api/web/uploads/" + chip.dataset.id, { method: "DELETE", credentials: "same-origin" }).catch(function () {});
    if (chip._url) URL.revokeObjectURL(chip._url);
    chip.remove();
  }
  function clearAttachments() {
    Array.prototype.forEach.call(attachList.querySelectorAll(".j-attach-chip"), function (chip) {
      if (chip._url) URL.revokeObjectURL(chip._url);
      chip.remove();
    });
  }
  function addFile(file) {
    if (attachList.children.length >= MAX_FILES) return composerError("At most " + MAX_FILES + " files per message.");
    var name = file.name || "pasted-image." + ((file.type.split("/")[1] || "png").replace("jpeg", "jpg"));
    var chip = document.createElement("div");
    chip.className = "j-attach-chip is-uploading";
    var thumb;
    if (/^image\//.test(file.type)) {
      thumb = document.createElement("img");
      thumb.alt = "";
      chip._url = thumb.src = URL.createObjectURL(file);
    } else {
      thumb = document.createElement("span");
      thumb.innerHTML = FILE_ICON;
    }
    thumb.className = "j-attach-thumb";
    var meta = document.createElement("div");
    meta.className = "j-attach-meta";
    var label = document.createElement("div");
    label.className = "j-attach-name";
    label.textContent = name;
    label.title = name;
    var sub = document.createElement("div");
    sub.className = "j-attach-sub";
    sub.textContent = "Uploading…";
    meta.appendChild(label);
    meta.appendChild(sub);
    var remove = document.createElement("button");
    remove.type = "button";
    remove.className = "j-attach-remove";
    remove.setAttribute("aria-label", "Remove " + name);
    remove.innerHTML = CLOSE_ICON;
    remove.addEventListener("click", function () { dropChip(chip); turnId.value = uuidv7(); input.focus(); });
    chip.appendChild(thumb);
    chip.appendChild(meta);
    chip.appendChild(remove);
    attachList.appendChild(chip);
    turnId.value = uuidv7();
    if (file.size > MAX_BYTES) {
      chip.classList.remove("is-uploading");
      chip.classList.add("is-error");
      sub.textContent = "Over 20 MB";
      return;
    }
    pendingUploads++;
    chip._abort = new AbortController();
    fetch("/api/web/uploads", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/octet-stream", "X-Filename": encodeURIComponent(name), "X-File-Type": file.type || "" },
      body: file,
      signal: chip._abort.signal,
    })
      .then(function (res) {
        return res.json().catch(function () { return {}; }).then(function (b) {
          if (!res.ok) throw new Error(b.error || "Upload failed");
          return b;
        });
      })
      .then(function (b) {
        chip.dataset.id = b.id;
        var hidden = document.createElement("input");
        hidden.type = "hidden";
        hidden.name = "attachments";
        hidden.value = b.id;
        chip.appendChild(hidden);
        sub.textContent = fmtBytes(b.size);
        chip.classList.remove("is-uploading");
      })
      .catch(function (err) {
        if (err.name === "AbortError") return;
        chip.classList.remove("is-uploading");
        chip.classList.add("is-error");
        sub.textContent = err.message || "Upload failed";
      })
      .then(function () { pendingUploads--; chip._abort = null; });
  }
  function addFiles(list) { Array.prototype.forEach.call(list || [], addFile); }
  if (composer && attachList) {
    composer.querySelector("[data-action=attach]").addEventListener("click", function () { attachInput.click(); });
    attachInput.addEventListener("change", function () { addFiles(attachInput.files); attachInput.value = ""; input.focus(); });
    input.addEventListener("paste", function (e) {
      var files = e.clipboardData && e.clipboardData.files;
      if (files && files.length) { e.preventDefault(); addFiles(files); }
    });
    var dragDepth = 0;
    composer.addEventListener("dragenter", function (e) {
      if (e.dataTransfer && Array.prototype.indexOf.call(e.dataTransfer.types, "Files") >= 0) { dragDepth++; composer.classList.add("is-dragover"); }
    });
    composer.addEventListener("dragleave", function () { if (--dragDepth <= 0) { dragDepth = 0; composer.classList.remove("is-dragover"); } });
    composer.addEventListener("dragover", function (e) { if (composer.classList.contains("is-dragover")) e.preventDefault(); });
    composer.addEventListener("drop", function (e) {
      dragDepth = 0;
      composer.classList.remove("is-dragover");
      if (e.dataTransfer && e.dataTransfer.files.length) { e.preventDefault(); addFiles(e.dataTransfer.files); input.focus(); }
    });
  }
  function scrollToEnd() { if (chat) chat.scrollTop = chat.scrollHeight; }
  scrollToEnd();
  var stick = true;
  body.addEventListener("htmx:beforeSwap", function (e) {
    if (chat && e.detail.target.id === "log") stick = chat.scrollHeight - chat.scrollTop - chat.clientHeight < 80;
  });
  body.addEventListener("htmx:afterSettle", function (e) {
    if (e.detail.target.id === "log" && stick) scrollToEnd();
  });

  // A log refetch that returns the same HTML is not swapped: redrawing an
  // unchanged log restarts its animations and reloads its lazy slots, which
  // read as a flash. Registered before the replay handler below, which skips
  // a cancelled swap.
  var lastLog = null;
  body.addEventListener("htmx:beforeSwap", function (e) {
    if (e.detail.target.id !== "log" || !e.detail.shouldSwap || e.detail.isError) return;
    var html = e.detail.serverResponse;
    if (typeof html === "string" && html === lastLog && document.getElementById("log")) e.detail.shouldSwap = false;
    lastLog = html;
  });

  // Rows already on screen do not fade in again when the log is redrawn.
  var shownKeys = null;
  body.addEventListener("htmx:beforeSwap", function (e) {
    if (e.detail.target.id !== "log" || !e.detail.shouldSwap) return;
    shownKeys = {};
    document.querySelectorAll("#log [data-key]").forEach(function (n) { shownKeys[n.dataset.key] = true; });
  });
  body.addEventListener("htmx:afterSwap", function (e) {
    if (!shownKeys || !document.getElementById("log")) return;
    document.querySelectorAll("#log [data-key]").forEach(function (n) { if (shownKeys[n.dataset.key]) n.classList.add("j-still"); });
    shownKeys = null;
  });

  // Browser replay (#2845). A log refresh keeps only settled replay slots
  // (data-final; the slots in log.ejs are hx-preserve), so an open player
  // survives and the other slots load again.
  body.addEventListener("htmx:beforeSwap", function (e) {
    if (e.detail.target.id !== "log" || !e.detail.shouldSwap) return;
    document.querySelectorAll(".j-replay-slot:not([data-final])").forEach(function (s) { s.removeAttribute("id"); });
  });
  // The player mounts when a replay is first opened.
  function mountReplay(d) {
    if (d.replayPlayer) return d.replayPlayer;
    var el = d.querySelector("[data-replay-player]");
    var data = null;
    try { data = JSON.parse(d.dataset.replay || "null"); } catch (err) {}
    if (!el || !data || !window.TabAgentReplay) {
      if (el) el.textContent = "The replay player is not available.";
      return (d.replayPlayer = Promise.resolve(null));
    }
    var base = d.dataset.replayBase;
    d.replayPlayer = window.TabAgentReplay.mount(el, {
      manifest: data.manifest,
      steps: data.steps,
      frameUrl: function (name) { return base + name.slice("frames/".length); },
    }).catch(function () { return null; });
    return d.replayPlayer;
  }
  document.addEventListener("toggle", function (e) {
    var d = e.target;
    if (d.classList && d.classList.contains("j-replay") && d.open) mountReplay(d);
  }, true);
  function seekReplay(el) {
    var d = el.closest("details.j-replay");
    var index = Number(el.dataset.index);
    d.open = true;
    mountReplay(d).then(function (player) {
      if (!player) return;
      player.pause();
      player.seek(index);
      var view = d.querySelector("[data-replay-player]");
      if (view.scrollIntoView) view.scrollIntoView({ block: "nearest", behavior: "smooth" });
    });
  }

  // Live activity (the loader while a turn runs, "Show work" after). Each
  // panel polls its turn's /activity JSON and patches its step list in place,
  // keyed by step id, so nothing already shown is redrawn. A new browser
  // frame is decoded off-screen before it replaces the old one.
  var GLYPHS = { browser: "◎", memory: "◇", file: "≡", shell: "›", web: "◍", mail: "✉", agent: "✦", tool: "◆" };
  function fmtK(n) { return n >= 1e6 ? (n / 1e6).toFixed(1) + "M" : n >= 1000 ? (n / 1000).toFixed(n >= 1e4 ? 0 : 1) + "k" : String(n); }
  function fmtDur(ms) {
    var s = Math.max(0, Math.round(ms / 1000));
    if (s < 60) return s + "s";
    return Math.floor(s / 60) + "m " + (s % 60 < 10 ? "0" : "") + (s % 60) + "s";
  }
  function stepMs(st, now) { return (st.endAt || now) - st.at; }
  // Tool calls are often sub-second: tenths under 10 s ("0.4s"), else as fmtDur.
  function fmtStep(ms) { return ms < 10000 ? (Math.max(0, ms) / 1000).toFixed(1) + "s" : fmtDur(ms); }
  function el(tag, cls, text) {
    var n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text != null) n.textContent = text;
    return n;
  }
  function stepNode(st) {
    var li = el("li", "j-step");
    li.dataset.id = st.id;
    li.appendChild(el("span", "j-step-icon")).setAttribute("aria-hidden", "true");
    var main = li.appendChild(el("div", "j-step-main"));
    var line = main.appendChild(el("div", "j-step-line"));
    line.appendChild(el("span", "j-step-title"));
    line.appendChild(el("span", "j-step-time"));
    main.appendChild(el("div", "j-step-detail"));
    var res = main.appendChild(el("details", "j-step-result"));
    res.appendChild(el("summary", null, "Result"));
    res.appendChild(el("pre"));
    return li;
  }
  function patchStep(li, st, now) {
    li.className = "j-step j-step-" + st.kind + " is-" + st.status;
    li.dataset.group = st.group || st.kind;
    li.dataset.at = st.at;
    li.dataset.end = st.endAt || "";
    li.querySelector(".j-step-icon").textContent =
      st.kind === "thought" ? "…" : st.kind === "note" ? "“" : GLYPHS[st.group] || GLYPHS.tool;
    li.querySelector(".j-step-title").textContent = st.kind === "note" ? "" : st.title;
    li.querySelector(".j-step-time").textContent = st.kind === "tool" ? fmtStep(stepMs(st, now)) : "";
    var detail = li.querySelector(".j-step-detail");
    detail.textContent = st.detail || "";
    detail.hidden = !st.detail;
    var res = li.querySelector(".j-step-result");
    res.hidden = !st.result;
    if (st.result && res.lastChild.textContent !== st.result) res.lastChild.textContent = st.result;
  }
  function chip(text, title) {
    var c = el("span", "j-live-chip", text);
    if (title) c.title = title;
    return c;
  }
  function renderActivity(panel, a) {
    var now = Date.now();
    var list = panel.querySelector(".j-steps");
    var byId = {};
    Array.prototype.forEach.call(list.children, function (li) { byId[li.dataset.id] = li; });
    var grew = false;
    a.steps.forEach(function (st) {
      var li = byId[st.id];
      if (!li) { li = stepNode(st); list.appendChild(li); grew = true; }
      patchStep(li, st, now);
    });
    var phaseEl = panel.querySelector(".j-live-phase");
    var live = a.status === "queued" || a.status === "running";
    if (phaseEl) phaseEl.textContent = a.phase;
    var tools = a.steps.filter(function (s) { return s.kind === "tool"; });
    var stats = panel.querySelector(".j-live-stats");
    stats.textContent = "";
    if (a.model) stats.appendChild(chip(a.model.replace(/^claude-/, ""), "Model"));
    if (tools.length) stats.appendChild(chip(tools.length + " tool call" + (tools.length === 1 ? "" : "s")));
    var failed = tools.filter(function (s) { return s.status === "error"; }).length;
    if (failed) stats.appendChild(chip(failed + " failed")).classList.add("is-error");
    if (a.usage) {
      stats.appendChild(chip(fmtK(a.usage.output) + " tokens out", a.usage.calls + " model calls"));
      if (a.usage.context) stats.appendChild(chip(fmtK(a.usage.context) + " context", "Prompt size of the latest model call"));
    }
    if (!live && a.finishedAt) stats.appendChild(chip("took " + fmtDur(a.finishedAt - a.createdAt)));
    if (!a.steps.length && !live) stats.appendChild(chip("No activity recorded for this turn"));
    // The browser, as of its latest frame (left alone while the live stream shows it).
    var fig = panel.querySelector(".j-live-screen");
    var b = a.browser;
    if (fig && b && b.frameUrl && !panel.querySelector(".j-stream.is-streaming")) {
      var img = fig.querySelector("img");
      if (img.dataset.src !== b.frameUrl) {
        var next = new Image();
        next.onload = function () {
          if (img.dataset.src === b.frameUrl) { img.src = b.frameUrl; fig.hidden = false; }
        };
        next.src = b.frameUrl;
        img.dataset.src = b.frameUrl;
      }
      var cap = fig.querySelector(".j-live-caption");
      cap.textContent = [b.label, b.where].filter(Boolean).join(" · ");
      fig.classList.toggle("is-live", live && b.recording);
    } else if (fig) {
      fig.hidden = true;
      delete fig.querySelector("img").dataset.src;
    }
    if (live) readyStream(panel, a);
    if (!live) {
      var meta = panel.closest(".j-trace");
      meta = meta && meta.querySelector(".j-trace-meta");
      if (meta) {
        var parts = [];
        if (a.finishedAt) parts.push(fmtDur(a.finishedAt - a.createdAt));
        if (tools.length) parts.push(tools.length + " tool" + (tools.length === 1 ? "" : "s"));
        if (b && b.steps) parts.push("browser");
        meta.textContent = parts.join(" · ");
      }
    }
    return grew;
  }
  // The browser Live panel (#3210) stays hidden with no stream open until the
  // turn uses the browser: a browser step, or a TabAgent recording.
  function readyStream(panel, a) {
    var stream = panel.querySelector(".j-stream");
    if (!stream) return;
    if (a.browser) stream.dataset.liveRecorded = "1";
    if (stream.dataset.liveReady) return;
    if (!a.browser && !a.steps.some(function (s) { return s.group === "browser"; })) return;
    stream.dataset.liveReady = "1";
    stream.hidden = false;
    if (window.jarvisLive) window.jarvisLive.attach(stream);
  }
  function loadActivity(panel) {
    var controller = new AbortController();
    var timeout = setTimeout(function () { controller.abort(); }, 10000);
    return fetch(panel.dataset.activity, {
      credentials: "same-origin", headers: { Accept: "application/json" }, signal: controller.signal
    }).then(function (r) {
      if (r.status === 401) { location.reload(); return null; }
      return r.ok ? r.json() : null;
    }).catch(function () { return null; })
      .finally(function () { clearTimeout(timeout); });
  }
  var POLL_MS = 1500;
  var turnLabels = { queued: "Queued", running: "Working", done: "Done", failed: "Failed", cancelled: "Cancelled" };
  function syncTurnStatus(panel, status) {
    var row = panel.closest(".j-turn");
    if (!row || row.dataset.status === status) return;
    var pill = row.querySelector(".j-pill");
    pill.classList.remove("j-pill-" + row.dataset.status);
    pill.classList.add("j-pill-" + status);
    pill.querySelector("[data-turn-label]").textContent = turnLabels[status];
    row.dataset.status = status;
    if (status !== "queued" && status !== "running") {
      row.querySelectorAll("[data-turn-cancel], .j-turn-clock").forEach(function (el) { el.remove(); });
      panel.querySelector(".j-live-phase").classList.remove("j-shimmer");
    }
  }
  function pollLive(panel) {
    if (panel.dataset.polling) return;
    panel.dataset.polling = "1";
    var misses = 0;
    function settle(status) {
      if (!panel.isConnected) return;
      syncTurnStatus(panel, status);
      refresh("#log");
      // A missed SSE event or failed fragment refresh must not strand the reply.
      setTimeout(function () { settle(status); }, 5000);
    }
    (function tick() {
      if (!panel.isConnected) return;
      var wasStuck = chat && chat.scrollHeight - chat.scrollTop - chat.clientHeight < 80;
      loadActivity(panel).then(function (a) {
        if (!panel.isConnected) return;
        if (!a) {
          misses++;
          if (misses >= 2) panel.querySelector(".j-live-phase").textContent = "Reconnecting to Jarvis";
          setTimeout(tick, Math.min(POLL_MS * Math.pow(2, misses), 15000));
          return;
        }
        misses = 0;
        syncTurnStatus(panel, a.status);
        if (renderActivity(panel, a) && wasStuck) scrollToEnd();
        if (a.status === "queued" || a.status === "running") setTimeout(tick, document.hidden ? POLL_MS * 4 : POLL_MS);
        else settle(a.status);
      });
    })();
  }
  function startLive() { document.querySelectorAll("[data-live]").forEach(pollLive); }
  startLive();
  body.addEventListener("htmx:afterSwap", function (e) { if (e.detail.target.id === "log") startLive(); });
  document.addEventListener("visibilitychange", function () { if (!document.hidden) refresh("#log"); });
  document.addEventListener("toggle", function (e) {
    var d = e.target;
    if (!d.classList || !d.classList.contains("j-trace") || !d.open || d.dataset.loaded) return;
    d.dataset.loaded = "1";
    var panel = d.querySelector(".j-live");
    panel.dataset.activity = d.dataset.activity;
    loadActivity(panel).then(function (a) {
      if (a) renderActivity(panel, a);
      else { delete d.dataset.loaded; d.querySelector(".j-trace-meta").textContent = "could not load"; }
    });
  }, true);
  // One clock for every running timer: the turn's elapsed time and each running tool's.
  function tickClocks() {
    var now = Date.now();
    document.querySelectorAll(".j-turn-clock[data-since]").forEach(function (c) {
      c.textContent = fmtDur(now - Number(c.dataset.since));
    });
    document.querySelectorAll(".j-live .j-step.is-running").forEach(function (li) {
      li.querySelector(".j-step-time").textContent = fmtStep(now - Number(li.dataset.at));
    });
  }
  tickClocks();
  setInterval(tickClocks, 1000);
  body.addEventListener("htmx:afterSettle", function (e) { if (e.detail.target.id === "log") tickClocks(); });

  body.addEventListener("htmx:afterRequest", function (e) {
    var xhr = e.detail.xhr;
    if (composer && e.detail.elt === composer) {
      var code = xhr.getResponseHeader("X-Jarvis-Error");
      input.readOnly = false;
      if (e.detail.successful) {
        input.value = "";
        if (attachList) clearAttachments();
        grow();
        document.getElementById("composer-error").innerHTML = "";
        stick = true;
      }
      if (e.detail.successful || (xhr.status >= 400 && xhr.status < 500 && code !== "turn_conflict")) turnId.value = uuidv7();
    }
    if (e.detail.elt.hasAttribute("data-reload") && e.detail.successful) location.reload();
    // A created thread opens at its pushed URL.
    if (e.detail.elt.id === "new-thread" && e.detail.successful && xhr.getResponseHeader("HX-Push-Url")) {
      location.assign(xhr.getResponseHeader("HX-Push-Url"));
    }
    // A submitted dialog form (rename) closes its dialog on success.
    var dialog = e.detail.elt.tagName === "FORM" && e.detail.elt.closest("dialog");
    if (dialog && e.detail.successful) dialog.close();
  });

  // The header (refreshed out of band after an auto-title or rename) carries
  // the current title; the tab title and the rename box follow it.
  function syncTitle() {
    var header = document.getElementById("thread-header");
    var title = header && header.dataset.title;
    if (!title) return;
    document.title = title + " \u00b7 Jarvis";
    var dialog = document.getElementById("rename-dialog");
    var input = document.getElementById("rename-title");
    if (input && !(dialog && dialog.open)) input.value = title;
  }
  body.addEventListener("htmx:afterSwap", syncTitle);
  body.addEventListener("htmx:oobAfterSwap", syncTitle);

  // Approvals: the 20 s refetch waits while a card is being worked on, a failed
  // resolve refetches the rail, and plain success outcomes fade after a while.
  body.addEventListener("htmx:beforeRequest", function (e) {
    var rail = e.detail.elt;
    if (rail.id === "approvals" && (rail.contains(document.activeElement) || rail.querySelector(".j-revise:not([hidden]), .j-schedule:not([hidden])"))) e.preventDefault();
  });
  // A revise redraft takes several seconds: show which button is working so
  // the card does not look frozen, and restore it if the request fails.
  body.addEventListener("htmx:beforeRequest", function (e) {
    var card = e.detail.elt;
    if (!card.classList || !card.classList.contains("j-card")) return;
    var ev = e.detail.requestConfig && e.detail.requestConfig.triggeringEvent;
    var btn = ev && ev.submitter;
    card.classList.add("is-busy");
    if (btn && btn.dataset.busyLabel) {
      btn.dataset.idleLabel = btn.textContent;
      btn.textContent = btn.dataset.busyLabel;
    }
  });
  body.addEventListener("htmx:afterRequest", function (e) {
    // Schedule chips sit inside the card, so find the card from the element.
    var card = e.detail.elt.closest && e.detail.elt.closest(".j-card");
    if (!card) return;
    card.classList.remove("is-busy");
    card.querySelectorAll("[data-idle-label]").forEach(function (b) {
      b.textContent = b.dataset.idleLabel;
      delete b.dataset.idleLabel;
    });
    if (!e.detail.successful) refresh("#approvals");
  });
  body.addEventListener("htmx:afterSwap", function (e) {
    var fresh = e.detail.target && e.detail.target.querySelector && e.detail.target.querySelector(".j-card.is-fresh");
    if (fresh) fresh.scrollIntoView({ block: "nearest", behavior: "smooth" });
  });
  // The count badges and the thread header are swapped in by htmx; keep the
  // header toggle's badge and aria-expanded in step.
  body.addEventListener("htmx:afterSettle", syncToggle);
  body.addEventListener("htmx:oobAfterSwap", function () {
    document.querySelectorAll(".j-outcome[data-autodismiss]").forEach(function (o) {
      o.removeAttribute("data-autodismiss");
      setTimeout(function () { o.remove(); }, 10000);
    });
  });

  // Thread search filters the loaded list; reapplied after each refetch.
  var search = document.getElementById("thread-search");
  function filterThreads() {
    var q = search.value.trim().toLowerCase();
    var shown = 0;
    document.querySelectorAll("#threads .j-group").forEach(function (g) {
      var any = false;
      g.querySelectorAll(".j-thread").forEach(function (a) {
        var hit = !q || a.dataset.title.indexOf(q) >= 0;
        a.hidden = !hit;
        any = any || hit;
      });
      g.hidden = !any;
      if (any) shown++;
    });
    var none = document.querySelector("#threads .j-no-match");
    if (none) none.hidden = !q || shown > 0;
  }
  search.addEventListener("input", filterThreads);
  body.addEventListener("htmx:afterSwap", function (e) {
    if (e.detail.target.id === "threads" || document.getElementById("threads") === e.detail.elt) filterThreads();
    if (e.detail.target.id === "j-toast") toastLater();
  });

  // Command palette.
  var palette = document.getElementById("palette");
  var paletteInput = palette.querySelector("input");
  function openPalette() {
    if (palette.open) return;
    paletteInput.value = "";
    palette.showModal();
    paletteInput.focus();
    htmx.trigger(paletteInput, "jarvis:open");
  }
  function options() { return Array.prototype.slice.call(palette.querySelectorAll("[role=option]")); }
  function move(delta) {
    var opts = options();
    if (!opts.length) return;
    var i = opts.findIndex(function (o) { return o.classList.contains("is-active"); });
    opts.forEach(function (o) { o.classList.remove("is-active"); });
    var next = opts[(i + delta + opts.length) % opts.length];
    next.classList.add("is-active");
    next.scrollIntoView({ block: "nearest" });
  }
  paletteInput.addEventListener("keydown", function (e) {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") { e.preventDefault(); move(e.key === "ArrowDown" ? 1 : -1); }
    if (e.key === "Enter") {
      var active = palette.querySelector(".is-active");
      if (active) { e.preventDefault(); active.click(); }
    }
  });
  palette.addEventListener("click", function (e) { if (e.target === palette) palette.close(); });

  function newThread() {
    if (palette.open) palette.close();
    document.getElementById("new-thread").click();
  }

  // #3232: subscribe this device to web push so Inbox notices reach it.
  function toast(message) {
    var box = document.getElementById("j-toast");
    box.innerHTML = '<div class="j-toast-msg" role="status"><span></span><button type="button" class="j-toast-close" data-action="dismiss-toast" aria-label="Dismiss">×</button></div>';
    box.querySelector("span").textContent = message;
    toastLater();
  }
  function keyBytes(base64url) {
    var raw = window.atob(base64url.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((base64url.length + 3) % 4));
    var out = new Uint8Array(raw.length);
    for (var i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
    return out;
  }
  async function enablePush() {
    if (!navigator.serviceWorker || !window.PushManager || !window.Notification) {
      return toast("This browser can’t show notifications. On iPhone, add Jarvis to your Home Screen and open it from there.");
    }
    try {
      var permission = await window.Notification.requestPermission();
      if (permission !== "granted") {
        return toast("Notifications are blocked for Jarvis. Allow them in this browser’s site settings, then try again.");
      }
      var reg = await navigator.serviceWorker.register("/sw.js");
      reg = (await navigator.serviceWorker.ready) || reg;
      var key = (await (await fetch("/api/push/vapid", { credentials: "same-origin" })).json()).publicKey;
      if (!key) return toast("Notifications are not set up on the server yet.");
      var sub = (await reg.pushManager.getSubscription()) ||
        (await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: keyBytes(key) }));
      var res = await fetch("/api/push/subscribe", {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(sub.toJSON ? sub.toJSON() : sub),
      });
      if (!res.ok) throw new Error("subscribe " + res.status);
      toast("Notifications are on for this device.");
    } catch (err) {
      toast("Jarvis couldn’t turn on notifications. Try again.");
    }
  }

  // Clicks on data-action buttons, pane tabs, and closing open menus.
  document.addEventListener("click", function (e) {
    var el = e.target.closest("[data-action], [data-pane-target]");
    document.querySelectorAll("details.j-menu[open]").forEach(function (d) {
      if (!d.contains(e.target) || (el && d.contains(el))) d.open = false;
    });
    if (!el) return;
    if (el.dataset.paneTarget) return showPane(el.dataset.paneTarget);
    switch (el.dataset.action) {
      case "palette": return openPalette();
      case "new-thread": return newThread();
      case "enable-push": enablePush(); return;
      case "toggle-rail": {
        var opening = !railVisible();
        setRail(opening ? "open" : "closed");
        if (drawer.matches) {
          var target = opening ? document.querySelector(".j-rail .j-rail-toggle") : headerToggle();
          if (target) target.focus();
        }
        return;
      }
      case "close-rail":
        setRail("closed");
        if (headerToggle()) headerToggle().focus();
        return;
      case "rename": {
        var d = document.getElementById("rename-dialog");
        if (d) { d.showModal(); d.querySelector("input").select(); }
        return;
      }
      case "close-dialog": return el.closest("dialog").close();
      case "dismiss-toast": document.getElementById("j-toast").innerHTML = ""; return;
      case "dismiss": el.closest(".j-outcome").remove(); return;
      case "expand": el.classList.add("is-open"); return;
      case "replay-seek": return seekReplay(el);
      case "revise": {
        var panel = el.closest("form").querySelector(".j-revise");
        el.closest("form").querySelector(".j-schedule").hidden = true;
        panel.hidden = !panel.hidden;
        if (!panel.hidden) panel.querySelector("textarea").focus();
        return;
      }
      case "schedule": {
        // No autofocus: on a phone the presets are the point, not the keyboard.
        var picker = el.closest("form").querySelector(".j-schedule");
        el.closest("form").querySelector(".j-revise").hidden = true;
        picker.hidden = !picker.hidden;
        return;
      }
      case "copy": {
        var text = el.closest(".j-outcome").querySelector(".j-copy-text");
        var done = function () { el.textContent = "Copied"; setTimeout(function () { el.textContent = "Copy text"; }, 2000); };
        if (navigator.clipboard && window.isSecureContext) navigator.clipboard.writeText(text.value).then(done);
        else { text.select(); document.execCommand("copy"); done(); }
        return;
      }
    }
  });

  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape" && drawer.matches && railVisible() && !document.querySelector("dialog[open]")) {
      setRail("closed");
      if (headerToggle()) headerToggle().focus();
      return;
    }
    // Enter in the custom send time schedules; the form's default button is Approve.
    if (e.key === "Enter" && e.target.name === "when_text") {
      e.preventDefault();
      e.target.closest(".j-schedule").querySelector('button[value="schedule"]').click();
      return;
    }
    var mod = e.metaKey || e.ctrlKey;
    if (mod && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "k") { e.preventDefault(); openPalette(); }
    else if (mod && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "n") { e.preventDefault(); newThread(); }
  });
})();
