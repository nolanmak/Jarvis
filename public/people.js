// People / CRM pages (#2797): filters submit on change, and the page reloads
// when a person page changes on disk (SSE), unless the owner is mid-edit.
(function () {
  "use strict";
  document.querySelectorAll("form[data-autosubmit] select, form[data-autosubmit] input[type=checkbox]").forEach(function (el) {
    el.addEventListener("change", function () { el.form.submit(); });
  });
  // Ticking a tag means "use my tags".
  document.querySelectorAll('input[name="tags_user"]').forEach(function (box) {
    box.addEventListener("change", function () {
      var user = box.form.querySelector('input[name="tags_mode"][value="user"]');
      if (user) user.checked = true;
    });
  });
  var dirty = false;
  document.querySelectorAll("form[method=post]").forEach(function (f) {
    f.addEventListener("input", function () { dirty = true; });
    f.addEventListener("change", function () { dirty = true; });
  });
  if (!window.EventSource) return;
  var es = new EventSource("/api/people/events");
  es.addEventListener("people_changed", function () {
    if (dirty || (document.activeElement && /INPUT|SELECT|TEXTAREA/.test(document.activeElement.tagName))) return;
    location.reload();
  });
})();
