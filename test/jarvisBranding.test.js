// #2807 — the UI says "Jarvis" everywhere and ships a favicon + logo.
// Technical identifiers (the `augmentagent` binary, AUGMENTAGENT_* env vars,
// ~/.local/state/augmentagent paths) are deliberately left alone.

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const ejs = require('ejs');

const root = path.join(__dirname, '..');
const views = path.join(root, 'views');
const publicDir = path.join(root, 'public');
const read = (f) => fs.readFileSync(f, 'utf8');

const OLD_NAME = /augment\s*agent/i;
const ALLOWED = [/AUGMENTAGENT_[A-Z0-9_]+/g, /\.local\/state\/augmentagent/g];

function stripComments(src) {
  return src
    .replace(/<%#[\s\S]*?%>/g, '')
    .replace(/<!--[\s\S]*?-->/g, '')
    .replace(/^\s*\/\/.*$/gm, '');
}

function offenders(src) {
  let text = stripComments(src);
  for (const re of ALLOWED) text = text.replace(re, '');
  return text.split('\n').filter((l) => OLD_NAME.test(l)).map((l) => l.trim().slice(0, 120));
}

function brandedViews() {
  return fs.readdirSync(views, { recursive: true })
    .filter((f) => f.endsWith('.ejs') && !path.basename(f).startsWith('relationship'));
}

test('no view says AugmentAgent outside comments and technical identifiers', () => {
  const bad = brandedViews().flatMap((f) => offenders(read(path.join(views, f))).map((l) => `${f}: ${l}`));
  assert.deepEqual(bad, []);
});

test('no page script in public/js says AugmentAgent outside comments and technical identifiers', () => {
  const jsDir = path.join(publicDir, 'js');
  const bad = fs.readdirSync(jsDir).filter((f) => f.endsWith('.js'))
    .flatMap((f) => offenders(read(path.join(jsDir, f))).map((l) => `js/${f}: ${l}`));
  assert.deepEqual(bad, []);
});

test('rendered legacy header is branded Jarvis and shows the logo', () => {
  const html = ejs.render(read(path.join(views, 'partials', 'header.ejs')), { page: 'dashboard' });
  assert.deepEqual(offenders(html), []);
  assert.match(html, /<title>[^<]*Jarvis[^<]*<\/title>/);
  assert.match(html, /<img[^>]*src="\/logo\.svg"/);
});

test('login page and push notifications are branded Jarvis', () => {
  const { loginPageHandler } = require('../dist/security');
  let body = '';
  const res = { status() { return this; }, type() { return this; }, send(b) { body = b; return this; }, json() { return this; } };
  loginPageHandler({ ip: '203.0.113.9', socket: { remoteAddress: '203.0.113.9' }, headers: { host: 'dash.example.com' }, header: () => undefined }, res);
  assert.match(body, /<title>Jarvis/);
  assert.deepEqual(offenders(body), []);
  assert.deepEqual(offenders(read(path.join(publicDir, 'sw.js'))), []);
});

for (const file of [path.join('partials', 'header.ejs'), path.join('web', 'app.ejs')]) {
  test(`${file} links the favicon, apple-touch-icon and theme-color`, () => {
    const src = read(path.join(views, file));
    assert.match(src, /<link rel="icon" href="\/favicon\.svg" type="image\/svg\+xml">/);
    assert.match(src, /<link rel="icon" href="\/favicon\.ico" sizes="32x32">/);
    assert.match(src, /<link rel="apple-touch-icon" href="\/apple-touch-icon\.png">/);
    assert.match(src, /<meta name="theme-color" content="#[0-9a-f]{6}"/);
    assert.match(src, /src="\/logo\.svg"/);
  });
}

function pngSize(file) {
  const buf = fs.readFileSync(file);
  assert.equal(buf.subarray(0, 8).toString('hex'), '89504e470d0a1a0a', `${file} is not a PNG`);
  return `${buf.readUInt32BE(16)}x${buf.readUInt32BE(20)}`;
}

test('icon assets exist with the right formats and sizes', () => {
  for (const f of ['logo.svg', 'favicon.svg']) {
    const svg = read(path.join(publicDir, f));
    assert.match(svg, /^<svg[^>]*viewBox="0 0 512 512"/, f);
    assert.ok(svg.length < 2048, `${f} stays small`);
  }
  assert.equal(pngSize(path.join(publicDir, 'apple-touch-icon.png')), '180x180');
  const ico = fs.readFileSync(path.join(publicDir, 'favicon.ico'));
  assert.equal(ico.readUInt16LE(2), 1, 'ICO type');
  const sizes = Array.from({ length: ico.readUInt16LE(4) }, (_, i) => ico[6 + i * 16] || 256).sort((a, b) => a - b);
  assert.deepEqual(sizes, [16, 32]);
});

test('legacy nav scrolls sideways on phones instead of widening the page', () => {
  const html = ejs.render(read(path.join(views, 'partials', 'header.ejs')), { page: 'dashboard' });
  const nav = html.match(/<div class="([^"]*)"[^>]*>\s*<a href="\/dashboard"/);
  assert.ok(nav, 'nav link row found');
  assert.match(nav[1], /\bj-navscroll\b/);
  assert.match(nav[1], /\bmin-w-0\b/);
  assert.match(html, /<a href="\/" class="[^"]*"[^>]*>\s*<img[^>]*src="\/logo\.svg"/, 'brand links to the app');
  assert.match(html, /<div class="[^"]*\bhidden md:block\b[^"]*">\s*<span[^>]*>v[\d.]+<\/span>/, 'version hidden on phones');
  const css = read(path.join(root, 'tailwind.input.css'));
  const rule = css.match(/\.j-navscroll\s*\{([^}]*)\}/);
  assert.ok(rule, '.j-navscroll rule exists');
  assert.match(rule[1], /overflow-x:\s*auto/);
  assert.match(rule[1], /scrollbar-width:\s*none/);
  assert.match(css, /\.j-navscroll::-webkit-scrollbar\s*\{\s*display:\s*none/);
  assert.match(css, /\.j-navscroll > a\s*\{[^}]*min-height:\s*44px/);
});
