// Live view of a running turn's TabAgent browser (#3090). Each
// [data-live-stream] panel reads its same-origin SSE proxy: frames go into one
// <img> through object URLs (the previous one is revoked), the caption shows
// the page, the last step and the status, and on `end` the panel swaps to the
// turn's replay with htmx. Problems arrive as `note` events and show as one
// muted line. The panel stops when it leaves the page. A panel attaches only
// once web.js marks it data-live-ready, when the turn's activity shows the
// browser (#3210): other turns open no stream and show nothing.
(function () {
  "use strict";
  var RETRY_MS = 15000;
  var STATUS = {
    waiting: "Waiting for the browser",
    idle: "Idle",
    "no-tab": "No tab open",
    placeholder: "Page hidden from live view",
    "capture-failed": "Capture failed",
    offline: "Browser offline",
  };

  function decode(b64) {
    var bin = atob(b64);
    var bytes = new Uint8Array(bin.length);
    for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    return bytes;
  }
  function parse(e) {
    try { return JSON.parse(e.data); } catch (err) { return null; }
  }

  var active = [];

  function attach(panel) {
    if (panel.dataset.liveStarted || !panel.dataset.liveReady) return;
    panel.dataset.liveStarted = "1";
    var fig = panel.querySelector(".j-live-screen");
    var img = fig && fig.querySelector("img");
    var cap = fig && fig.querySelector(".j-live-caption");
    var badge = fig && fig.querySelector(".j-live-badge");
    var noteEl = panel.querySelector(".j-stream-note");
    var state = { url: null, where: "", step: "", status: "", es: null, done: false, retry: null, frames: 0 };
    if (badge) badge.textContent = "Live · " + (panel.dataset.fps || "2") + " fps";

    function caption() {
      if (!cap) return;
      cap.textContent = [state.where, state.step, state.status].filter(Boolean).join(" · ");
    }
    function note(text) {
      if (!noteEl) return;
      noteEl.textContent = text || "";
      noteEl.hidden = !text;
    }
    function revoke() {
      if (state.url) URL.revokeObjectURL(state.url);
      state.url = null;
    }
    function stop() {
      state.done = true;
      if (state.es) state.es.close();
      state.es = null;
      clearTimeout(state.retry);
      revoke();
    }
    // The rest of the page drew the panel away (the turn ended, a thread switch).
    function gone() {
      if (panel.isConnected) return false;
      stop();
      return true;
    }
    function showRecordingFrame(show) {
      var section = panel.closest(".j-live");
      if (!section) return;
      section.querySelectorAll(".j-live-screen").forEach(function (f) {
        if (!f.closest(".j-stream")) f.hidden = !show || !f.querySelector("img").getAttribute("src");
      });
    }

    function onFrame(e) {
      if (gone()) return;
      var f = parse(e);
      if (!f || typeof f.data !== "string") return;
      var blob;
      try { blob = new Blob([decode(f.data)], { type: f.format === "png" ? "image/png" : "image/jpeg" }); } catch (err) { return; }
      var old = state.url;
      state.url = URL.createObjectURL(blob);
      img.src = state.url;
      if (old) URL.revokeObjectURL(old);
      state.frames++;
      state.where = (f.origin || "") + (f.path || "");
      if (state.status === STATUS.waiting || state.status === STATUS.offline) state.status = "";
      caption();
      note("");
      fig.hidden = false;
      panel.classList.add("is-streaming");
      showRecordingFrame(false);
    }
    function onStep(e) {
      var s = parse(e);
      if (!s || gone()) return;
      state.step = [s.tool, s.action].filter(Boolean).join(" ") + (s.outcome && s.outcome !== "ok" ? " (" + s.outcome + ")" : "");
      caption();
    }
    function onStatus(e) {
      var s = parse(e);
      if (!s || gone()) return;
      state.status = STATUS[s.state] || "";
      if (s.state === "placeholder") state.where = state.where.replace(/^(https?:\/\/[^/]+).*$/, "$1");
      caption();
    }
    function onEnd(e) {
      var s = parse(e) || {};
      if (gone()) return;
      // A turn that has not reached the browser in TabAgent's 10 minutes of
      // waiting keeps watching; anything else is over: show the replay.
      if (s.reason === "timeout" && !state.frames) { reconnect(1000); return; }
      stop();
      panel.classList.remove("is-streaming");
      // No frames and no TabAgent recording: there is nothing to replay.
      if (!state.frames && !panel.dataset.liveRecorded) { panel.hidden = true; return; }
      if (window.htmx && panel.dataset.replay) {
        window.htmx.ajax("GET", panel.dataset.replay, { target: panel, swap: "outerHTML" });
      }
    }
    function onNote(e) {
      var n = parse(e);
      if (!n || gone()) return;
      if (state.es) state.es.close();
      state.es = null;
      note(n.text);
      if (n.retry) reconnect(RETRY_MS);
    }
    function reconnect(ms) {
      if (state.es) state.es.close();
      state.es = null;
      clearTimeout(state.retry);
      state.retry = setTimeout(function () { if (!gone() && !state.done) open(); }, ms);
    }
    function open() {
      var es = new EventSource(panel.dataset.liveStream);
      state.es = es;
      es.addEventListener("frame", onFrame);
      es.addEventListener("step", onStep);
      es.addEventListener("status", onStatus);
      es.addEventListener("end", onEnd);
      es.addEventListener("note", onNote);
      // EventSource retries a dropped proxy stream on its own; only stop when the panel is gone.
      es.addEventListener("error", function () { gone(); });
    }
    open();
    var handle = { stop: stop, gone: gone, state: state };
    active.push(handle);
    return handle;
  }

  function scan() {
    document.querySelectorAll("[data-live-stream][data-live-ready]").forEach(attach);
  }
  scan();
  document.body.addEventListener("htmx:afterSettle", scan);
  // A panel removed between events (a log redraw after the turn ended) still
  // closes its stream and frees its frame.
  setInterval(function () {
    active = active.filter(function (p) { return !p.gone(); });
  }, 3000);
  window.jarvisLive = { attach: attach, scan: scan };
})();
