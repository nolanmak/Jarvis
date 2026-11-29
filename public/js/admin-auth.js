// #2806: in Access mode the owner's browser is authenticated by its Access
// JWT, so the admin pages don't need the API key. Ask the server; when the key
// isn't required, unlock the page with no key and hide the key field once the
// admin body has loaded. If the load fails, the field and its error stay.
(function () {
  "use strict";

  function apply(mode) {
    if (!mode || mode.keyRequired !== false) return;
    var gate = document.getElementById("key-gate");
    var unlock = gate && gate.querySelector("button");
    if (!unlock) return;
    var body = document.getElementById("admin-body");
    var hideGate = function () { gate.classList.add("hidden"); };
    if (body && typeof MutationObserver === "function") {
      var obs = new MutationObserver(function () {
        if (body.classList.contains("hidden")) return;
        obs.disconnect();
        hideGate();
      });
      obs.observe(body, { attributes: true, attributeFilter: ["class"] });
    } else {
      hideGate();
    }
    unlock.click();
  }

  // This tag is deferred near the top of the page, so the page's own deferred
  // scripts (which wire Unlock) run after it. They have all run by
  // DOMContentLoaded, so the fetch starts now but the click waits for it.
  function domReady() {
    return new Promise(function (resolve) {
      if (document.readyState === "complete") return resolve();
      document.addEventListener("DOMContentLoaded", resolve, { once: true });
      window.addEventListener("load", resolve, { once: true });
    });
  }

  var mode = fetch("/api/auth/mode", { credentials: "same-origin", headers: { accept: "application/json" } })
    .then(function (res) { return res.ok ? res.json() : null; });
  Promise.all([mode, domReady()]).then(function (r) { apply(r[0]); }, function () {});
})();
