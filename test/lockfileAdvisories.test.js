// Regression guard: a committed lockfile pinned cross-spawn 7.0.6, which carries
// the critical advisory GHSA-ghv9-86vm-4v8m. `npm audit --omit=dev
// --audit-level=moderate` is a required release check, so a vulnerable
// transitive pin turns main red even though nothing declares the package
// directly. Every lockfile resolution must stay outside the ranges below.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const root = path.join(__dirname, '..');

// Vulnerable range is [introduced, fixed): the first affected release up to,
// but excluding, the release that remediates the advisory.
const advisories = [
  { name: 'cross-spawn', id: 'GHSA-ghv9-86vm-4v8m', introduced: '7.0.0', fixed: '7.1.0' },
];

// Pruned so the walk never descends the installed-dependency or build trees,
// which hold vendored lockfiles and are large enough to dominate the run.
const prunedDirs = new Set(['node_modules', 'target', 'dist']);

function findLockfiles(dir) {
  const found = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      if (prunedDirs.has(entry.name) || entry.name.startsWith('.')) continue;
      found.push(...findLockfiles(path.join(dir, entry.name)));
    } else if (entry.name === 'package-lock.json') {
      found.push(path.join(dir, entry.name));
    }
  }
  return found;
}

function compareVersions(a, b) {
  const left = a.split('.').map(Number);
  const right = b.split('.').map(Number);
  for (let i = 0; i < 3; i += 1) {
    if (left[i] !== right[i]) return left[i] - right[i];
  }
  return 0;
}

// npm keys packages by install path, so the resolved package name is the
// segment after the final "node_modules/".
function packageName(lockKey) {
  const marker = lockKey.lastIndexOf('node_modules/');
  return marker === -1 ? lockKey : lockKey.slice(marker + 'node_modules/'.length);
}

test('no lockfile resolves a package inside a known vulnerable range', () => {
  const lockfiles = findLockfiles(root);
  assert.ok(lockfiles.length > 0, 'expected at least one package-lock.json');

  const offenders = [];
  for (const lockfile of lockfiles) {
    const { packages = {} } = JSON.parse(fs.readFileSync(lockfile, 'utf8'));
    for (const [lockKey, entry] of Object.entries(packages)) {
      if (!entry || typeof entry.version !== 'string') continue;
      const name = packageName(lockKey);
      for (const advisory of advisories) {
        if (name !== advisory.name) continue;
        if (
          compareVersions(entry.version, advisory.introduced) >= 0 &&
          compareVersions(entry.version, advisory.fixed) < 0
        ) {
          offenders.push(
            `${path.relative(root, lockfile)}: ${name}@${entry.version} (${advisory.id}, fixed in ${advisory.fixed})`,
          );
        }
      }
    }
  }

  assert.deepEqual(offenders, []);
});
