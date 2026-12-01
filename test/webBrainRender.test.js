// #3096 render smoke: public/js/brain.js + the vendored keepos renderer draw the
// 200-node fixture on a fake canvas without errors, and the Jarvis patches show.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const crypto = require('node:crypto');
const { makeElement } = require('./helpers/webDom');
const { toBrainData, STALE_RING, EDGE_STYLES } = require('../dist/web/brain.logic');
const fixture = require('./fixtures/brain-graph.json');

const root = path.join(__dirname, '..');
const IDS = ['graph-wrap', 'graph', 'g-find', 'g-names', 'g-filter-btn', 'g-fit', 'g-sugg', 'g-panel', 'g-card', 'g-status', 'g-local'];

/** A 2D context that records strokes (with width, alpha and colour) and fills. */
function fakeContext(log) {
  const ctx = {
    globalAlpha: 1, lineWidth: 1, strokeStyle: '', fillStyle: '', font: '', globalCompositeOperation: 'source-over',
    createRadialGradient: () => ({ addColorStop() {} }),
    stroke() { log.strokes.push({ width: ctx.lineWidth, alpha: ctx.globalAlpha, style: ctx.strokeStyle }); },
    fill() { log.fills++; },
  };
  for (const m of ['setTransform', 'clearRect', 'fillRect', 'beginPath', 'rect', 'moveTo', 'quadraticCurveTo', 'arc', 'drawImage', 'strokeText', 'fillText']) ctx[m] = () => {};
  return ctx;
}

function loadBrain({ reducedMotion = false, beforeRenderer } = {}) {
  const log = { strokes: [], fills: 0, errors: [] };
  const byId = {};
  for (const id of IDS) byId[id] = makeElement(id);
  byId['graph-wrap'].clientWidth = 800;
  byId['graph-wrap'].clientHeight = 600;
  byId.graph.getContext = () => fakeContext(log);
  byId.graph.getBoundingClientRect = () => ({ left: 0, top: 0 });
  for (const id of ['g-sugg', 'g-panel', 'g-card']) byId[id].hidden = true;
  let now = 0;
  const frames = [];
  const timers = [];
  const document = {
    hidden: false,
    documentElement: {},
    activeElement: null,
    querySelector: (sel) => (sel[0] === '#' ? byId[sel.slice(1)] || null : null),
    querySelectorAll: () => [],
    getElementById: (id) => byId[id] || null,
    createElement: () => ({ width: 0, height: 0, getContext: () => fakeContext({ strokes: [], fills: 0 }) }),
    addEventListener() {},
  };
  const context = {
    document,
    matchMedia: (q) => ({ matches: reducedMotion && /reduced-motion/.test(q) }),
    getComputedStyle: () => ({ getPropertyValue: () => 'rgb(231 234 241)' }),
    localStorage: { getItem: () => null, setItem() {} },
    performance: { now: () => now },
    requestAnimationFrame: (fn) => { frames.push(fn); return frames.length; },
    setTimeout: (fn, ms) => { timers.push({ fn, ms }); return timers.length; },
    location: { href: '' },
    devicePixelRatio: 2,
    console: { ...console, error: (...a) => log.errors.push(a.join(' ')), warn: (...a) => log.errors.push(a.join(' ')) },
  };
  context.window = context;
  context.addEventListener = () => {};
  vm.createContext(context);
  // Globals of a vm context resolve through a slow interceptor; script-scope copies keep the
  // force layout's hot loop at browser speed. The scripts themselves see the same values.
  vm.runInContext('const { Math, Number } = globalThis;', context);
  const load = (file) => vm.runInContext(fs.readFileSync(path.join(root, file), 'utf8'), context, { filename: file });
  load('public/js/brain.js');
  if (beforeRenderer) beforeRenderer(context.Brain);
  load('public/vendor/brain-graph/graph.js');
  /** Run animation frames 16 ms apart. */
  const run = (n) => {
    for (let i = 0; i < n && frames.length; i++) {
      now += 16;
      frames.splice(0).forEach((fn) => fn(now));
    }
  };
  const evalIn = (src) => vm.runInContext(src, context);
  return { Brain: context.Brain, BRAIN: context.BRAIN, byId, log, run, timers, evalIn };
}

test('the fixture renders through window.Brain without errors', () => {
  const page = loadBrain();
  const data = toBrainData(fixture);
  assert.equal(page.Brain.setData(JSON.parse(JSON.stringify(data))), 200);
  page.run(8);
  assert.deepEqual(page.log.errors, []);
  assert.ok(page.log.fills > 0, 'drew something');
  assert.match(page.byId['g-status'].textContent, /notes, .* links/);
  // Every edge style the fixture uses is drawn as its own batch.
  const used = new Set(data.edges.map(([, , k]) => k));
  for (const k of used) {
    const st = EDGE_STYLES[k];
    assert.ok(page.log.strokes.some((s) => s.width === st.width && s.alpha === st.alpha), `edge style ${k} drawn`);
  }
  // Stale pages get the amber ring.
  assert.ok(page.log.strokes.some((s) => s.style === STALE_RING && s.width === 1.6));
  assert.equal(page.evalIn('GS.nodes.length'), 200);
});

test('touch flares notes, write pulses along links, search_hit ripples; unknown ids are ignored', () => {
  const page = loadBrain();
  const data = toBrainData(fixture);
  page.Brain.setData(data);
  page.run(15);
  const hub = data.notes.reduce((a, n) => (n.degree > a.degree && !n.unresolved ? n : a));
  assert.equal(page.Brain.touch('nope.md', 'write'), false);
  page.evalIn('GS.parts.length = 0');
  assert.equal(page.Brain.touch(hub.id, 'read'), true);
  assert.ok(page.evalIn(`GS.byId.get(${JSON.stringify(hub.id)}).fl`) > 0);
  assert.equal(page.evalIn('GS.parts.length'), 0);
  page.Brain.touch(hub.id, 'write');
  assert.equal(page.evalIn(`GS.byId.get(${JSON.stringify(hub.id)}).fl`), 1.2);
  assert.ok(page.evalIn('GS.parts.length') > 0, 'pulses along edges');
  page.Brain.touch(hub.id, 'search_hit');
  assert.ok(page.evalIn('GS.ripple && GS.ripple.depth.size') > 1);
  page.run(8);
  assert.deepEqual(page.log.errors, []);
});

test('focus selects a note and links come from the dashboard routes', () => {
  const page = loadBrain();
  const data = toBrainData(fixture);
  page.Brain.setData(data);
  const person = data.notes.find((n) => n.href);
  const org = data.notes.find((n) => n.id.startsWith('orgs/'));
  assert.equal(page.Brain.focus('nope.md'), false);
  assert.equal(page.Brain.focus(person.id), true);
  page.run(8);
  assert.equal(page.evalIn('GS.selId'), person.id);
  assert.equal(page.byId['g-card'].hidden, false);
  assert.match(page.byId['g-card'].innerHTML, new RegExp(`href="${person.href}"`));
  assert.equal(page.evalIn(`noteHref(${JSON.stringify(person.id)})`), person.href);
  assert.equal(page.evalIn(`noteHref(${JSON.stringify(org.id)})`), '');
  assert.doesNotMatch(page.byId['g-card'].innerHTML, /obsidian:/);
});

test('setData before the renderer loads is picked up when it starts; bad hrefs are dropped', () => {
  const data = toBrainData(fixture);
  data.notes[0].href = 'javascript:alert(1)';
  data.notes[1].href = '//evil.example/x';
  const page = loadBrain({ beforeRenderer: (Brain) => assert.equal(Brain.setData(data), 200) });
  assert.equal(page.evalIn('GS.nodes.length'), 200);
  assert.equal(page.evalIn(`noteHref(${JSON.stringify(data.notes[0].id)})`), '');
  assert.equal(page.evalIn(`noteHref(${JSON.stringify(data.notes[1].id)})`), '');
  // Replacing the data keeps positions for notes that stay.
  page.run(10);
  const x = page.evalIn(`GS.byId.get(${JSON.stringify(data.notes[5].id)}).x`);
  page.Brain.setData(data);
  assert.equal(page.evalIn(`GS.byId.get(${JSON.stringify(data.notes[5].id)}).x`), x);
  assert.equal(page.Brain.setData(null), 0);
  page.run(5);
  assert.deepEqual(page.log.errors, []);
});

test('with reduced motion, touch shows a still flare and clears it without pulses', () => {
  const page = loadBrain({ reducedMotion: true });
  const data = toBrainData(fixture);
  page.Brain.setData(data);
  page.run(15);
  const id = data.notes.find((n) => n.degree > 2 && !n.unresolved).id;
  page.evalIn('GS.parts.length = 0');
  page.Brain.touch(id, 'write');
  page.Brain.touch(id, 'search_hit');
  assert.equal(page.evalIn('GS.parts.length'), 0);
  assert.equal(page.evalIn('GS.ripple'), null);
  assert.ok(page.evalIn(`GS.byId.get(${JSON.stringify(id)}).fl`) > 0);
  page.timers.forEach((t) => t.fn());
  assert.equal(page.evalIn(`GS.byId.get(${JSON.stringify(id)}).fl`), 0);
  page.run(5);
  assert.deepEqual(page.log.errors, []);
});

test('vendored renderer files match the hashes and commit in VERSIONS.md', () => {
  const md = fs.readFileSync(path.join(root, 'public', 'vendor', 'VERSIONS.md'), 'utf8');
  const section = md.slice(md.indexOf('## Brain graph renderer'));
  assert.match(section, /edwardjones7\/keepos at commit `[0-9a-f]{40}`/);
  for (const file of ['graph.js', 'graph.css']) {
    const m = section.match(new RegExp('`' + file.replace('.', '\\.') + '`[^\\n]*SRI: `(sha384-[A-Za-z0-9+/=]+)`'));
    assert.ok(m, `${file} hash recorded`);
    const body = fs.readFileSync(path.join(root, 'public', 'vendor', 'brain-graph', file));
    assert.equal('sha384-' + crypto.createHash('sha384').update(body).digest('base64'), m[1], `${file} matches VERSIONS.md`);
  }
  assert.match(fs.readFileSync(path.join(root, 'public', 'vendor', 'brain-graph', 'LICENSE'), 'utf8'), /MIT License/);
  assert.match(fs.readFileSync(path.join(root, 'THIRD_PARTY_NOTICES.md'), 'utf8'), /keepos[\s\S]*MIT/);
});
