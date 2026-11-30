// #2805: the dashboard CSP is `script-src 'self'`, which silently blocks inline
// <script> bodies and on*= handler attributes. Legacy pages used both, so their
// interactive parts did nothing. Page scripts live in public/js/<page>.js.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const ejs = require('ejs');

const root = path.join(__dirname, '..');
const viewsDir = path.join(root, 'views');
const jsDir = path.join(root, 'public', 'js');

// relationships* is owned by another workstream.
const views = fs.readdirSync(viewsDir, { recursive: true })
  .filter((f) => f.endsWith('.ejs') && !path.basename(f).startsWith('relationship'));

const INLINE_SCRIPT = /<script\b(?![^>]*\bsrc\s*=)[^>]*>\s*\S[\s\S]*?<\/script>/i;
const HANDLER_ATTR = /\son[a-z]+\s*=/i;

test('no view has an inline <script> body', () => {
  const bad = views.filter((f) => INLINE_SCRIPT.test(fs.readFileSync(path.join(viewsDir, f), 'utf8')));
  assert.deepEqual(bad, []);
});

test('no view has an on*= handler attribute', () => {
  const bad = views.filter((f) => HANDLER_ATTR.test(fs.readFileSync(path.join(viewsDir, f), 'utf8')));
  assert.deepEqual(bad, []);
});

test('page scripts do not build HTML with on*= handlers either', () => {
  const files = fs.existsSync(jsDir) ? fs.readdirSync(jsDir).filter((f) => f.endsWith('.js')) : [];
  const bad = files.filter((f) => /['"][^'"]*\son[a-z]+=/i.test(fs.readFileSync(path.join(jsDir, f), 'utf8')));
  assert.deepEqual(bad, []);
});

// Smoke render: each legacy page renders and loads its own deferred script.
const subs = [{ id: 's1', platform: 'discord', display_name: 'General', channel_id: 'c1', mode: 'digest' }];
const action = { id: 'a1', status: 'pending', fromEmail: 'a@example.com', subject: 'Hi', createdAt: Date.now() };
const pages = {
  queue: { script: 'queue', locals: {} },
  subscriptions: { script: 'subscriptions', locals: { subs } },
  repos: { script: 'repos', locals: {} },
  sessions: { script: 'sessions', locals: {} },
  audit: { script: 'audit', locals: {} },
  resume: { script: 'resume', locals: {} },
  dashboard: {
    script: 'action-preview',
    locals: { stats: { total: 0, pending: 0, sent: 0, rejected: 0, errors: 0 }, actions: [action] },
  },
  history: {
    script: 'action-preview',
    locals: { actions: [action], currentPage: 1, totalPages: 1, currentStatus: 'all', currentPlatform: 'all', total: 1 },
  },
};

for (const [page, { script, locals }] of Object.entries(pages)) {
  test(`${page} renders, loads /js/${script}.js deferred, and has no inline script`, async () => {
    const html = await ejs.renderFile(path.join(viewsDir, `${page}.ejs`), locals);
    assert.match(html, new RegExp(`<script src="/js/${script}\\.js" defer></script>`));
    assert.ok(fs.existsSync(path.join(jsDir, `${script}.js`)), `public/js/${script}.js exists`);
    assert.doesNotMatch(html, INLINE_SCRIPT);
    assert.doesNotMatch(html, HANDLER_ATTR);
  });
}
