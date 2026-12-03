// The dashboard hides elements with the `hidden` attribute, but Tailwind
// preflight puts `[hidden] { display: none }` in its base layer, so any later
// component rule that sets `display` wins and the "hidden" element shows. The
// running-turn browser frame (.j-live-screen) showed as an empty box with its
// alt text on every turn, browser or not. A class that sets a visible display
// on an element the templates render `hidden` needs its own `[hidden]` rule.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const root = path.join(__dirname, "..");
const css = fs.readFileSync(path.join(root, "tailwind.input.css"), "utf8");
const viewsDir = path.join(root, "views", "web");

// Classes of every element a template renders with the `hidden` attribute.
function hiddenClasses() {
  const out = new Map();
  for (const file of fs.readdirSync(viewsDir).filter((f) => f.endsWith(".ejs"))) {
    const src = fs.readFileSync(path.join(viewsDir, file), "utf8");
    for (const tag of src.match(/<[a-z][a-z0-9-]*\b[^<>]*>/g) || []) {
      if (!/\shidden(?=[\s>])/.test(tag)) continue;
      const cls = tag.match(/\bclass="([^"<]*)"/);
      if (!cls) continue;
      for (const c of cls[1].split(/\s+/).filter((c) => /^[a-z][\w-]*$/.test(c))) {
        if (!out.has(c)) out.set(c, file);
      }
    }
  }
  return out;
}

const esc = (s) => s.replace(/[-]/g, "\\-");

// Whether a rule whose selector ends in `.cls` sets a visible display.
function setsVisibleDisplay(cls) {
  const re = new RegExp(`(?:^|[}\\s,])\\.${esc(cls)}\\s*\\{([^}]*)\\}`, "g");
  for (const m of css.matchAll(re)) {
    const d = m[1].match(/(?:^|;)\s*display:\s*([^;]+)/);
    if (d && d[1].trim() !== "none") return true;
  }
  return false;
}

function hasHiddenRule(cls) {
  return new RegExp(`\\.${esc(cls)}\\[hidden\\][^{]*\\{[^}]*display:\\s*none`).test(css);
}

test("an element rendered hidden stays hidden when its class sets display", () => {
  const missing = [];
  for (const [cls, file] of hiddenClasses()) {
    if (setsVisibleDisplay(cls) && !hasHiddenRule(cls)) missing.push(`.${cls} (${file})`);
  }
  assert.deepEqual(missing, [], `add a .cls[hidden] { display: none; } rule for: ${missing.join(", ")}`);
});

test("the running-turn browser frame is hidden until it has a frame", () => {
  assert.ok(hiddenClasses().has("j-live-screen"), "log.ejs renders .j-live-screen hidden");
  assert.ok(setsVisibleDisplay("j-live-screen"), "the detector sees .j-live-screen's display:flex");
  assert.ok(hasHiddenRule("j-live-screen"));
});
