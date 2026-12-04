// A tiny fake DOM for running public/web.js under node:vm. It records event
// listeners so tests can fire htmx events and inspect what web.js did.
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

function makeElement(id, extra = {}) {
  const listeners = {};
  const el = {
    id: id || "",
    tagName: (extra.tagName || "DIV").toUpperCase(),
    dataset: {},
    style: { setProperty() {} },
    attributes: {},
    innerHTML: "",
    textContent: "",
    value: "",
    hidden: false,
    open: false,
    children: [],
    classList: {
      set: new Set(),
      add(c) { this.set.add(c); },
      remove(c) { this.set.delete(c); },
      toggle(c, on) { (on === undefined ? !this.set.has(c) : on) ? this.set.add(c) : this.set.delete(c); },
      contains(c) { return this.set.has(c); },
    },
    listeners,
    addEventListener(type, fn) { (listeners[type] = listeners[type] || []).push(fn); },
    dispatch(type, detail) {
      const ev = { type, detail, target: el, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } };
      (listeners[type] || []).forEach((fn) => fn(ev));
      return ev;
    },
    getAttribute(n) { return Object.prototype.hasOwnProperty.call(this.attributes, n) ? this.attributes[n] : null; },
    hasAttribute(n) { return Object.prototype.hasOwnProperty.call(this.attributes, n); },
    setAttribute(n, v) { this.attributes[n] = String(v); },
    removeAttribute(n) { delete this.attributes[n]; },
    querySelector(sel) { return (el.query && el.query[sel]) || null; },
    querySelectorAll(sel) { return (el.queryAll && el.queryAll[sel]) || []; },
    closest() { return null; },
    contains() { return false; },
    appendChild(child) { el.children.push(child); return child; },
    focus() {}, select() {}, click() {}, remove() {}, showModal() { this.open = true; }, close() { this.open = false; },
    scrollIntoView() {}, requestSubmit() {},
    ...extra,
  };
  return el;
}

/** Load web.js against a fake document. Returns handles for tests. */
function loadWebJs(opts = {}) {
  const byId = {};
  const add = (id, extra) => (byId[id] = makeElement(id, extra));
  const body = makeElement("body", { tagName: "BODY" });
  body.dataset.pane = "threads";
  add("j-toast");
  add("threads");
  add("thread-search", { tagName: "INPUT" });
  const palette = add("palette", { tagName: "DIALOG" });
  palette.query = { input: makeElement("", { tagName: "INPUT" }) };
  (opts.setup || (() => {}))({ add, byId, body, makeElement });

  const docListeners = {};
  const document = {
    body,
    title: opts.title || "Jarvis",
    documentElement: { style: { setProperty() {} } },
    getElementById: (id) => byId[id] || null,
    createElement: (tagName) => makeElement("", { tagName }),
    querySelector: (sel) => (opts.query && opts.query[sel]) || (sel[0] === "#" ? byId[sel.slice(1)] || null : null),
    querySelectorAll: (sel) => (opts.queryAll && opts.queryAll[sel]) || [],
    addEventListener(type, fn) { (docListeners[type] = docListeners[type] || []).push(fn); },
    execCommand() {},
  };
  const timers = [];
  const window = {
    matchMedia: () => ({ matches: false, addEventListener() {} }),
    innerHeight: 900,
    scrollTo() {},
    isSecureContext: true,
    ...(opts.window || {}),
  };
  const htmx = { config: {}, trigger: opts.trigger || (() => {}) };
  const context = {
    window, document, htmx, location: { reload() {}, assign() {} },
    localStorage: { getItem: () => null, setItem() {} },
    navigator: opts.navigator || {}, crypto: require("node:crypto").webcrypto, getComputedStyle: () => ({ display: "block" }),
    setTimeout: (fn, ms) => { timers.push({ fn, ms }); return timers.length; }, clearTimeout() {},
    setInterval: (fn, ms) => { timers.push({ fn, ms, every: true }); return timers.length; }, clearInterval() {},
    fetch: opts.fetch, AbortController, Date: opts.Date || Date, Intl, console,
  };
  window.document = document;
  const src = fs.readFileSync(path.join(__dirname, "..", "..", "public", "web.js"), "utf8");
  vm.runInNewContext(src, context);
  // Fires a document-level listener (e.g. a click on a data-action button).
  const docFire = (type, event) => (docListeners[type] || []).forEach((fn) => fn(event));
  return { body, byId, document, window, htmx, timers, fire: (type, detail) => body.dispatch(type, detail), docFire, makeElement };
}

/** A fake XMLHttpRequest with a status and response headers. */
function fakeXhr(status, headers = {}, responseText = "") {
  const lower = Object.fromEntries(Object.entries(headers).map(([k, v]) => [k.toLowerCase(), v]));
  return { status, responseText, getResponseHeader: (n) => lower[n.toLowerCase()] ?? null };
}

module.exports = { loadWebJs, fakeXhr, makeElement };
