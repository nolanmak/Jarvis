/* Vendored from TabAgent (https://github.com/nolanmak/tabagent), MIT License.
   @nolmak/tabagent 0.2.0, replay player 1.0.0, built from commit e1254e4929f48d10c8b6c225241fe430e935cefc
   (packages/bridge/dist/replay-player/replay-player.js). See public/vendor/VERSIONS.md. */
/* TabAgent replay player: https://github.com/nolanmak/tabagent/blob/main/docs/recording-format.md (MIT) */
"use strict";
var TabAgentReplay = (() => {
  var __defProp = Object.defineProperty;
  var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
  var __getOwnPropNames = Object.getOwnPropertyNames;
  var __hasOwnProp = Object.prototype.hasOwnProperty;
  var __export = (target, all) => {
    for (var name in all)
      __defProp(target, name, { get: all[name], enumerable: true });
  };
  var __copyProps = (to, from, except, desc) => {
    if (from && typeof from === "object" || typeof from === "function") {
      for (let key of __getOwnPropNames(from))
        if (!__hasOwnProp.call(to, key) && key !== except)
          __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
    }
    return to;
  };
  var __toCommonJS = (mod) => __copyProps(__defProp({}, "__esModule", { value: true }), mod);

  // src/replay-player/entry.ts
  var entry_exports = {};
  __export(entry_exports, {
    formatVersion: () => PLAYER_FORMAT_VERSION,
    mount: () => mount,
    parseSteps: () => parseSteps,
    version: () => PLAYER_VERSION
  });

  // src/replay-player/player.ts
  var PLAYER_FORMAT_VERSION = 1;
  var PLAYER_VERSION = "1.0.0";
  var FRAME_NAME = /^frames\/\d{6}\.jpg$/;
  function parseSteps(input) {
    const raw = typeof input === "string" ? input.split("\n").flatMap((l) => {
      if (!l.trim()) return [];
      try {
        return [JSON.parse(l)];
      } catch {
        return [];
      }
    }) : Array.isArray(input) ? input : [];
    const ok = raw.filter((s) => !!s && typeof s === "object" && typeof s.seq === "number" && typeof s.tool === "string");
    return ok.sort((a, b) => a.seq - b.seq);
  }
  function safeFrameUrl(name, frameUrl) {
    if (!name || !FRAME_NAME.test(name)) return null;
    let u;
    try {
      u = frameUrl(name);
    } catch {
      return null;
    }
    if (typeof u !== "string" || !u) return null;
    if (/^data:image\/(jpeg|png|webp);/i.test(u)) return u;
    try {
      const p = new URL(u, globalThis.location?.href);
      return p.protocol === "https:" || p.protocol === "http:" || p.protocol === "blob:" ? p.href : null;
    } catch {
      return null;
    }
  }
  function frameUrlNextTo(manifestUrl) {
    return (name) => {
      if (!manifestUrl) return null;
      try {
        const base = new URL(manifestUrl, globalThis.location?.href);
        base.search = "";
        base.hash = "";
        return new URL(name, base).href;
      } catch {
        return null;
      }
    };
  }
  var READ_TOOLS = /^(page\.(text|markdown|snapshot|screenshot)|extract\.|tabs$|auth\.status|session\.|net\.|console\.)/;
  function isAction(s) {
    if (s.tool === "tabs") return s.action === "new" || s.action === "select" || s.action === "close";
    return !READ_TOOLS.test(s.tool);
  }
  function stepTitle(s) {
    return s.action ? `${s.tool} (${s.action})` : s.tool;
  }
  function frameNote(s) {
    if (s.notRecorded) return `Not recorded: ${s.notRecorded}`;
    if (s.frame) return "";
    if (s.frameSkipped) return `No picture for this step (${s.frameSkipped}); showing the previous one`;
    if (s.outcome === "denied") return "Denied; no picture";
    return "No picture for this step";
  }
  function frameIndexFor(steps, i) {
    for (let j = Math.min(i, steps.length - 1); j >= 0; j--) if (steps[j].frame) return j;
    return -1;
  }
  function playDelay(steps, i, speed) {
    const a = steps[i]?.ts;
    const b = steps[i + 1]?.ts;
    const gap = typeof a === "number" && typeof b === "number" ? b - a : 1e3;
    return Math.round(Math.min(3e3, Math.max(300, gap)) / (speed || 1));
  }
  function fmtOffset(ms) {
    if (!Number.isFinite(ms) || ms < 0) return "";
    const s = Math.floor(ms / 1e3);
    return `+${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
  }
  var BUNDLED_CSS = true ? '/* TabAgent replay player (dist/replay-player). Bundled into replay-player.js for its shadow root; use this file\n   when mounting with {shadow: false}. Override the custom properties to theme it. */\n.tar {\n  --tar-bg: #ffffff;\n  --tar-fg: #111827;\n  --tar-muted: #6b7280;\n  --tar-line: #e5e7eb;\n  --tar-accent: #2563eb;\n  --tar-current: #eff6ff;\n  --tar-error: #b91c1c;\n  --tar-stage: #f3f4f6;\n  font: 13px/1.4 system-ui, -apple-system, "Segoe UI", sans-serif;\n  color: var(--tar-fg);\n  background: var(--tar-bg);\n  border: 1px solid var(--tar-line);\n  border-radius: 8px;\n  display: flex;\n  flex-direction: column;\n  min-width: 0;\n  max-width: 100%;\n  overflow: hidden;\n  outline: none;\n}\n@media (prefers-color-scheme: dark) {\n  .tar {\n    --tar-bg: #111827;\n    --tar-fg: #f3f4f6;\n    --tar-muted: #9ca3af;\n    --tar-line: #374151;\n    --tar-accent: #60a5fa;\n    --tar-current: #1e293b;\n    --tar-error: #f87171;\n    --tar-stage: #0b1220;\n  }\n}\n.tar-head { display: flex; flex-wrap: wrap; gap: 4px 12px; align-items: baseline; padding: 8px 12px; border-bottom: 1px solid var(--tar-line); }\n.tar-title { font-weight: 600; overflow-wrap: anywhere; }\n.tar-meta { color: var(--tar-muted); }\n.tar-note { padding: 6px 12px; color: var(--tar-muted); border-bottom: 1px solid var(--tar-line); }\n.tar-status { padding: 16px 12px; color: var(--tar-muted); }\n.tar-error { color: var(--tar-error); }\n.tar-body { display: flex; min-height: 240px; min-width: 0; }\n.tar-steps { list-style: none; margin: 0; padding: 0; width: 220px; flex: none; overflow-y: auto; max-height: 520px; border-right: 1px solid var(--tar-line); }\n.tar-step-btn { all: unset; box-sizing: border-box; display: grid; grid-template-columns: 2.5em 1fr auto; gap: 6px; width: 100%; padding: 5px 10px; cursor: pointer; }\n.tar-step-btn:focus-visible { outline: 2px solid var(--tar-accent); outline-offset: -2px; }\n.tar-current .tar-step-btn { background: var(--tar-current); }\n.tar-step-seq, .tar-step-time { color: var(--tar-muted); font-variant-numeric: tabular-nums; }\n.tar-step-tool { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }\n.tar-error .tar-step-tool, .tar-denied .tar-step-tool { color: var(--tar-error); }\n.tar-stage { flex: 1; min-width: 0; display: flex; flex-direction: column; background: var(--tar-stage); }\n.tar-frame { display: block; max-width: 100%; max-height: 480px; object-fit: contain; margin: 0 auto; }\n.tar-frame.tar-stale { opacity: 0.55; }\n.tar-frame[hidden], .tar-empty[hidden] { display: none; }\n.tar-empty { flex: 1; display: flex; align-items: center; justify-content: center; color: var(--tar-muted); padding: 24px; text-align: center; }\n.tar-caption { white-space: pre-wrap; overflow-wrap: anywhere; padding: 8px 12px; border-top: 1px solid var(--tar-line); background: var(--tar-bg); }\n.tar-bar { display: flex; align-items: center; gap: 6px; padding: 6px 8px; border-top: 1px solid var(--tar-line); }\n.tar-btn { font: inherit; min-width: 32px; height: 28px; border: 1px solid var(--tar-line); border-radius: 6px; background: var(--tar-bg); color: var(--tar-fg); cursor: pointer; }\n.tar-btn:focus-visible { outline: 2px solid var(--tar-accent); }\n.tar-scrub { flex: 1; min-width: 60px; accent-color: var(--tar-accent); }\n.tar-pos { color: var(--tar-muted); font-variant-numeric: tabular-nums; white-space: nowrap; }\n@media (max-width: 560px) {\n  .tar-body { flex-direction: column; }\n  .tar-steps { width: auto; max-height: 160px; border-right: 0; border-bottom: 1px solid var(--tar-line); }\n}\n' : "";
  function h(doc, tag, cls, text) {
    const e = doc.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }
  async function loadJson(f, url) {
    const r = await f(url, { credentials: "omit", referrerPolicy: "no-referrer" });
    if (!r.ok) throw new Error(`HTTP ${r.status} for manifest`);
    return r.json();
  }
  async function loadText(f, url) {
    const r = await f(url, { credentials: "omit", referrerPolicy: "no-referrer" });
    if (!r.ok) throw new Error(`HTTP ${r.status} for steps`);
    return r.text();
  }
  async function mount(el, opts) {
    if (!el || typeof el.appendChild !== "function") throw new TypeError("TabAgentReplay.mount needs an element");
    const doc = el.ownerDocument;
    const useShadow = opts.shadow !== false && typeof el.attachShadow === "function";
    const root = useShadow ? el.shadowRoot ?? el.attachShadow({ mode: "open" }) : el;
    while (root.firstChild) root.removeChild(root.firstChild);
    if (useShadow) {
      const css = opts.css ?? BUNDLED_CSS;
      if (css) root.appendChild(h(doc, "style", void 0, css));
    }
    const wrap = h(doc, "div", "tar");
    root.appendChild(wrap);
    const status = h(doc, "div", "tar-status", "Loading recording\u2026");
    wrap.appendChild(status);
    let manifest;
    let steps;
    try {
      const f = opts.fetch ?? globalThis.fetch?.bind(globalThis);
      const m = opts.manifest ?? (opts.manifestUrl && f ? await loadJson(f, opts.manifestUrl) : null);
      if (!m || typeof m !== "object" || typeof m.recordingId !== "string") throw new Error("No manifest (pass manifest or manifestUrl)");
      manifest = m;
      const s = opts.steps ?? (opts.stepsUrl && f ? await loadText(f, opts.stepsUrl) : null);
      if (s == null) throw new Error("No steps (pass steps or stepsUrl)");
      steps = parseSteps(s);
    } catch (e) {
      status.textContent = `Could not load the recording: ${e.message}`;
      status.classList.add("tar-error");
      throw e;
    }
    wrap.removeChild(status);
    return render(doc, wrap, manifest, steps, opts);
  }
  function render(doc, wrap, manifest, steps, opts) {
    const frameUrl = opts.frameUrl ?? frameUrlNextTo(opts.manifestUrl);
    const started = Date.parse(manifest.startedAt);
    const head = h(doc, "div", "tar-head");
    head.appendChild(h(doc, "strong", "tar-title", manifest.runLabel || manifest.sessionLabel || manifest.recordingId));
    const meta = [manifest.runId ? `run ${manifest.runId}` : "", `${steps.length} step${steps.length === 1 ? "" : "s"}`, manifest.startedAt ? new Date(manifest.startedAt).toLocaleString() : ""].filter(Boolean).join(" \xB7 ");
    head.appendChild(h(doc, "span", "tar-meta", meta));
    wrap.appendChild(head);
    const notes = [];
    if (typeof manifest.formatVersion === "number" && manifest.formatVersion > PLAYER_FORMAT_VERSION) notes.push(`This recording uses format ${manifest.formatVersion}; this player knows ${PLAYER_FORMAT_VERSION}. Some details may be missing.`);
    if (manifest.maskFailed) notes.push("Masking failed for at least one step; those steps show a placeholder.");
    if (manifest.modes?.includes("motion")) notes.push("This recording also has motion; this player shows its steps.");
    for (const n of notes) wrap.appendChild(h(doc, "div", "tar-note", n));
    const body = h(doc, "div", "tar-body");
    const list = h(doc, "ol", "tar-steps");
    list.setAttribute("aria-label", "Steps");
    const stage = h(doc, "div", "tar-stage");
    const img = h(doc, "img", "tar-frame");
    img.alt = "";
    img.referrerPolicy = "no-referrer";
    img.decoding = "async";
    const empty = h(doc, "div", "tar-empty");
    const caption = h(doc, "div", "tar-caption");
    stage.append(img, empty, caption);
    body.append(list, stage);
    wrap.appendChild(body);
    const bar = h(doc, "div", "tar-bar");
    const btn = (label, title) => {
      const b = h(doc, "button", "tar-btn", label);
      b.type = "button";
      b.title = title;
      b.setAttribute("aria-label", title);
      return b;
    };
    const prevB = btn("\u2039", "Previous step");
    const playB = btn("\u25B6", "Play");
    const nextB = btn("\u203A", "Next step");
    const actB = btn("\xBB", "Jump to next action");
    const speedB = btn("1\xD7", "Speed");
    const scrub = h(doc, "input", "tar-scrub");
    scrub.type = "range";
    scrub.min = "0";
    scrub.max = String(Math.max(0, steps.length - 1));
    scrub.setAttribute("aria-label", "Step");
    const pos = h(doc, "span", "tar-pos");
    bar.append(prevB, playB, nextB, actB, scrub, pos, speedB);
    wrap.appendChild(bar);
    const items = steps.map((s, i) => {
      const li = h(doc, "li", `tar-step tar-${s.outcome === "ok" ? "ok" : s.outcome === "denied" ? "denied" : "error"}`);
      const b = h(doc, "button", "tar-step-btn");
      b.type = "button";
      b.appendChild(h(doc, "span", "tar-step-seq", String(s.seq)));
      b.appendChild(h(doc, "span", "tar-step-tool", stepTitle(s)));
      b.appendChild(h(doc, "span", "tar-step-time", Number.isFinite(started) ? fmtOffset(s.ts - started) : ""));
      b.addEventListener("click", () => ctl.seek(i));
      li.appendChild(b);
      list.appendChild(li);
      return li;
    });
    let index = -1;
    let playing = false;
    let speed = 1;
    let timer;
    let destroyed = false;
    function show(i) {
      if (!steps.length) {
        img.hidden = true;
        empty.hidden = false;
        empty.textContent = "This recording has no steps.";
        caption.textContent = "";
        pos.textContent = "0 / 0";
        return;
      }
      const n = Math.max(0, Math.min(steps.length - 1, Math.trunc(Number(i)) || 0));
      const changed = n !== index;
      index = n;
      const s = steps[n];
      items.forEach((li, k) => li.classList.toggle("tar-current", k === n));
      items[n].setAttribute("aria-current", "step");
      items.forEach((li, k) => k !== n && li.removeAttribute("aria-current"));
      const fi = s.notRecorded ? n : frameIndexFor(steps, n);
      const src = fi >= 0 ? safeFrameUrl(steps[fi].frame, frameUrl) : null;
      if (src) {
        if (img.getAttribute("src") !== src) img.src = src;
        img.hidden = false;
        img.classList.toggle("tar-stale", fi !== n);
        empty.hidden = true;
      } else {
        img.hidden = true;
        img.removeAttribute("src");
        empty.hidden = false;
        empty.textContent = s.notRecorded ? `Not recorded (${s.notRecorded})` : "No picture yet";
      }
      const note = frameNote(s);
      caption.textContent = [`#${s.seq} ${stepTitle(s)} \xB7 ${s.outcome}${s.errorCode ? ` ${s.errorCode}` : ""} \xB7 ${s.ms} ms`, s.url, note].filter(Boolean).join("\n");
      scrub.value = String(n);
      pos.textContent = `${n + 1} / ${steps.length}`;
      if (changed) opts.onStep?.(n, s);
    }
    function tick() {
      if (!playing || destroyed) return;
      if (index >= steps.length - 1) return ctl.pause();
      timer = setTimeout(() => {
        if (!playing || destroyed) return;
        show(index + 1);
        tick();
      }, playDelay(steps, index, speed));
    }
    const ctl = {
      get manifest() {
        return manifest;
      },
      get steps() {
        return steps;
      },
      get index() {
        return index;
      },
      get playing() {
        return playing;
      },
      get speed() {
        return speed;
      },
      seek: (i) => show(i),
      next: () => show(index + 1),
      prev: () => show(index - 1),
      nextAction() {
        for (let j = index + 1; j < steps.length; j++) if (isAction(steps[j])) return show(j);
      },
      play() {
        if (playing || !steps.length) return;
        if (index >= steps.length - 1) show(0);
        playing = true;
        playB.textContent = "\u275A\u275A";
        playB.title = "Pause";
        playB.setAttribute("aria-label", "Pause");
        tick();
      },
      pause() {
        playing = false;
        clearTimeout(timer);
        playB.textContent = "\u25B6";
        playB.title = "Play";
        playB.setAttribute("aria-label", "Play");
      },
      setSpeed(v) {
        speed = v === 2 || v === 4 ? v : 1;
        speedB.textContent = `${speed}\xD7`;
        if (playing) {
          clearTimeout(timer);
          tick();
        }
      },
      destroy() {
        destroyed = true;
        ctl.pause();
        wrap.remove();
      }
    };
    prevB.addEventListener("click", () => ctl.prev());
    nextB.addEventListener("click", () => ctl.next());
    actB.addEventListener("click", () => ctl.nextAction());
    playB.addEventListener("click", () => playing ? ctl.pause() : ctl.play());
    speedB.addEventListener("click", () => ctl.setSpeed(speed === 1 ? 2 : speed === 2 ? 4 : 1));
    scrub.addEventListener("input", () => ctl.seek(Number(scrub.value)));
    wrap.tabIndex = 0;
    wrap.addEventListener("keydown", (e) => {
      if (e.target?.tagName === "INPUT") return;
      if (e.key === "ArrowRight" || e.key === "ArrowDown") ctl.next();
      else if (e.key === "ArrowLeft" || e.key === "ArrowUp") ctl.prev();
      else if (e.key === " ") playing ? ctl.pause() : ctl.play();
      else return;
      e.preventDefault();
    });
    show(opts.start ?? 0);
    return ctl;
  }
  return __toCommonJS(entry_exports);
})();
