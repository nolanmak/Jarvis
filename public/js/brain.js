// Brain graph wrapper (#3096). Load this before /vendor/brain-graph/graph.js:
// the vendored renderer reads window.BRAIN when it starts. The page also needs
// the renderer's markup (#graph-wrap, #graph and the #g-* controls) and
// /brain.css + /vendor/brain-graph/graph.css.
//
// Data comes from toBrainData() in src/web/brain.logic.ts (server side, spec D9).
//   Brain.setData(data)   replace the graph; returns the note count
//   Brain.touch(id, kind) flare a note: "read" soft, "write" bright with pulses
//                         along its links, "search_hit" a ripple. Returns false
//                         when the note is not on the map.
//   Brain.focus(id)       select a note and turn the brain to face it
(function () {
  "use strict";
  var EMPTY_STYLES = [{ width: 0.75, alpha: 1 }];
  var hrefs = new Map();
  var safeHref = function (h) { return typeof h === "string" && /^\/(?!\/)/.test(h) ? h : ""; };

  window.BRAIN = { notes: [], edges: [], groups: [], edgeStyles: EMPTY_STYLES, noteHref: function (id) { return hrefs.get(id) || ""; } };

  // graph.js declares its engine as top-level bindings (GS, gSetData, ...), shared with this script.
  function engine() { return typeof GS === "object" && typeof gSetData === "function"; }
  function node(id) { return engine() ? GS.byId.get(id) || null : null; }
  function reduced() { return typeof RM !== "undefined" && RM; }

  function setData(data) {
    var d = data || {};
    var B = window.BRAIN;
    B.notes = Array.isArray(d.notes) ? d.notes : [];
    B.edges = Array.isArray(d.edges) ? d.edges : [];
    B.groups = Array.isArray(d.groups) ? d.groups : [];
    B.edgeStyles = Array.isArray(d.edgeStyles) && d.edgeStyles.length ? d.edgeStyles : EMPTY_STYLES;
    hrefs = new Map();
    B.notes.forEach(function (n) { var h = safeHref(n.href); if (h) hrefs.set(n.id, h); });
    if (engine()) gSetData(B);
    return B.notes.length;
  }

  // Signals run out from the note along up to `max` of its visible links.
  function pulse(n, max) {
    var spr = gSpark(n.i);
    (GS.adjE[n.i] || []).slice(0, max).forEach(function (be) {
      GS.parts.push({ a: n.i, b: be[0], e: be[1], u: 0, dur: 0.5 + Math.random() * 0.3, hops: 2, spr: spr });
    });
    if (GS.parts.length > 64) GS.parts.splice(0, GS.parts.length - 64);
  }

  function touch(id, kind) {
    var n = node(id);
    if (!n) return false;
    var still = reduced();
    if (kind === "write") {
      n.fl = 1.2;
      if (!still) pulse(n, 10);
    } else if (kind === "search_hit") {
      n.fl = Math.max(n.fl, 0.8);
      if (!still) gRipple(n.i);
    } else {
      n.fl = Math.min(1.2, n.fl + 0.5);
    }
    // With reduced motion the flare does not decay frame by frame: show it briefly, then clear it.
    if (still) setTimeout(function () { n.fl = 0; gKick(); }, 1500);
    gKick();
    return true;
  }

  function focus(id) {
    if (!node(id)) return false;
    gFocusId(id, false);
    return true;
  }

  window.Brain = { setData: setData, touch: touch, focus: focus };
})();
