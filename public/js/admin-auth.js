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

  function init() {
    fetch("/api/auth/mode", { credentials: "same-origin", headers: { accept: "application/json" } })
      .then(function (res) { return res.ok ? res.json() : null; })
      .then(apply, function () {});
  }

  // Deferred page scripts have run by DOMContentLoaded, so the unlock
  // handler exists before the click.
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", init);
  else init();
})();
