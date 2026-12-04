// #3096: wiki graph JSON -> the vendored brain renderer's shape.
const test = require('node:test');
const assert = require('node:assert/strict');
const {
  toBrainData, brainGroups, nodeHref, freshnessStyle, edgeStyleIndex,
  SECTION_COLORS, STALE_RING, UNKNOWN_FADE, EDGE_STYLES,
} = require('../dist/web/brain.logic');
const fixture = require('./fixtures/brain-graph.json');

const node = (id, group, extra = {}) => ({ id, title: id, group, kind: 'page', degree: 1, freshness: 'fresh', as_of_ms: 1, tags: [], ...extra });

test('nodes map to notes with folder, degree, group index and href', () => {
  const data = toBrainData({
    nodes: [node('people/ada-quill.md', 'people', { title: 'Ada Quill', degree: 3 }), node('orgs/basalt.md', 'orgs')],
    edges: [], groups: ['people', 'orgs'], generated_at_ms: 99,
  });
  assert.deepEqual(data.notes[0], {
    id: 'people/ada-quill.md', title: 'Ada Quill', folder: 'people', degree: 3, unresolved: false,
    group: 0, href: '/people/ada-quill', ring: '', fade: 1,
  });
  assert.equal(data.notes[1].group, 1);
  assert.equal(data.generatedAtMs, 99);
  assert.deepEqual(data.edgeStyles, [...EDGE_STYLES]);
});

test('ghosts are unresolved, ungrouped and unlinked', () => {
  const [g] = toBrainData({ nodes: [node('ghost/someone', 'ghost', { kind: 'ghost', freshness: 'unknown' })], edges: [] }).notes;
  assert.equal(g.unresolved, true);
  assert.equal(g.group, -1);
  assert.equal(g.href, '');
  assert.equal(g.fade, 1);
});

test('edges accept node indices or ids and drop dangling or self edges', () => {
  const nodes = [node('people/a.md', 'people'), node('people/b.md', 'people'), node('orgs/c.md', 'orgs')];
  const { edges } = toBrainData({
    nodes,
    edges: [
      { source: 0, target: 1, kind: 'link', weight: 1 },
      { source: 'people/a.md', target: 'orgs/c.md', kind: 'org', weight: 1 },
      { source: 1, target: 'people/a.md', kind: 'cosource', weight: 3 },
      { source: 0, target: 7, kind: 'link' },
      { source: 'people/a.md', target: 'nowhere.md', kind: 'link' },
      { source: 2, target: 'orgs/c.md', kind: 'link' },
      { source: 1.5, target: 0, kind: 'link' },
    ],
  });
  assert.deepEqual(edges, [[0, 1, 0], [0, 2, 1], [1, 0, 4]]);
});

test('edge kind and weight pick a style: link solid, org thicker, cosource faint and weighted', () => {
  assert.equal(edgeStyleIndex('link'), 0);
  assert.equal(edgeStyleIndex('org'), 1);
  assert.deepEqual([1, 2, 3, 9, 0].map((w) => edgeStyleIndex('cosource', w)), [2, 3, 4, 4, 2]);
  assert.equal(edgeStyleIndex('mystery'), 0);
  const [link, org, co1, co2, co3] = EDGE_STYLES;
  assert.ok(org.width > link.width);
  assert.ok(co1.alpha < link.alpha && co1.alpha < co2.alpha && co2.alpha < co3.alpha);
});

test('freshness: stale gets the amber ring, unknown is dimmed, fresh is plain', () => {
  assert.deepEqual(freshnessStyle('fresh'), { ring: '', fade: 1 });
  assert.deepEqual(freshnessStyle('stale'), { ring: STALE_RING, fade: 1 });
  assert.deepEqual(freshnessStyle('unknown'), { ring: '', fade: UNKNOWN_FADE });
  assert.ok(UNKNOWN_FADE < 1);
  assert.match(STALE_RING, /^#[0-9a-f]{6}$/i);
});

test('hrefs: people go to the person view; other pages have no viewer yet', () => {
  assert.equal(nodeHref('people/ada-quill.md'), '/people/ada-quill');
  assert.equal(nodeHref('people/ada-quill'), '/people/ada-quill');
  assert.equal(nodeHref('people/ada.quill_2.md'), '/people/ada.quill_2');
  assert.equal(nodeHref('people/nested/x.md'), '');
  assert.equal(nodeHref('people/../x.md'), '');
  assert.equal(nodeHref('people/-bad.md'), '');
  assert.equal(nodeHref('orgs/basalt.md'), '');
  assert.equal(nodeHref('people/ada.md', 'ghost'), '');
});

test('groups: known sections first in legend order with fixed colours, then extras', () => {
  const groups = brainGroups({
    nodes: [node('misc/x.md', 'misc'), node('orgs/y.md', 'orgs'), node('people/z.md', 'people'), node('ghost/q', 'ghost', { kind: 'ghost' })],
    edges: [], groups: [{ name: 'finance' }, 'ghost'],
  });
  assert.deepEqual(groups.map((g) => g.name), ['people', 'orgs', 'finance', 'misc']);
  assert.equal(groups[0].color, SECTION_COLORS.people);
  assert.deepEqual(groups[1].prefixes, ['orgs/']);
  for (const g of groups) assert.match(g.color, /^#[0-9a-f]{6}$/i);
  assert.notEqual(groups[3].color, STALE_RING);
  assert.deepEqual(Object.keys(SECTION_COLORS), ['people', 'orgs', 'threads', 'projects', 'finance', 'memory']);
  assert.equal(new Set(Object.values(SECTION_COLORS)).size, 6);
});

test('the 200-node fixture maps cleanly', () => {
  const data = toBrainData(fixture);
  assert.equal(data.notes.length, 200);
  assert.equal(data.edges.length, fixture.edges.length);
  assert.deepEqual(data.groups.map((g) => g.name), ['people', 'orgs', 'threads', 'projects', 'finance']);
  for (const [s, t, k] of data.edges) {
    assert.ok(s >= 0 && s < 200 && t >= 0 && t < 200 && s !== t);
    assert.ok(k >= 0 && k < data.edgeStyles.length);
  }
  assert.ok(data.notes.some((n) => n.ring === STALE_RING));
  assert.ok(data.notes.some((n) => n.unresolved));
  assert.equal(data.notes.filter((n) => n.href).length, 80);
  // Payload is names and links only: no tags or page content.
  assert.ok(data.notes.every((n) => !('tags' in n)));
});

test('memory nodes (#3098) get their own legend group and fixed colour after the sections', () => {
  const graph = {
    nodes: [
      node('memory/fact/first_name', 'memory', { kind: 'memory', subtype: 'fact' }),
      node('phone/calls/2026-11-30-abc.md', 'memory', { kind: 'memory', subtype: 'call', freshness: 'stale' }),
      node('people/ada.md', 'people'),
      node('misc/x.md', 'misc'),
    ],
    edges: [{ source: 'memory/fact/first_name', target: 'phone/calls/2026-11-30-abc.md', kind: 'link' }],
    groups: ['people', 'memory'],
  };
  const groups = brainGroups(graph);
  assert.deepEqual(groups.map((g) => g.name), ['people', 'memory', 'misc']);
  assert.equal(groups[1].color, SECTION_COLORS.memory);
  assert.notEqual(groups[2].color, SECTION_COLORS.memory, 'extras never reuse the memory colour');
  const data = toBrainData(graph);
  assert.deepEqual(data.notes.slice(0, 2).map((n) => [n.group, n.unresolved, n.href]), [[1, false, ''], [1, false, '']]);
  assert.equal(data.notes[1].ring, STALE_RING);
  assert.deepEqual(data.edges, [[0, 1, 0]]);
});
