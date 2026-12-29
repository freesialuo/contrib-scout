import { resolveTarget } from '../npm/bin/contrib-scout.cjs';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { assertNotDiverged, distTag, parseRelease, publishOnce } from './npm-release-decisions.mjs';

test('limits npm installs to the operating systems and CPUs that have bundled binaries', () => {
  const read = file => JSON.parse(readFileSync(new URL(`../npm/${file}`, import.meta.url), 'utf8'));
  const manifest = read('package.json');
  const targets = read('targets.json');
  for (const os of manifest.os) {
    for (const cpu of manifest.cpu) {
      assert.ok(targets[resolveTarget(os, cpu)], `no bundled binary for ${os}-${cpu}`);
    }
  }
  const nativeTargets = Object.keys(targets).map(target => target.split('-'));
  const unique = values => [...new Set(values)].sort();
  assert.deepEqual(unique(manifest.os), unique(nativeTargets.map(([os]) => os)));
  assert.deepEqual(unique(manifest.cpu), unique(nativeTargets.map(([, cpu]) => cpu)));
});

test('rejects malformed tags, leading zeroes, and build metadata', () => {
  for (const tag of ['1.2.3', 'v1.2', 'v01.2.3', 'v1.2.3-rc.01', 'v1.2.3+local', 'v1.2.3\n']) {
    assert.throws(() => parseRelease(tag, tag.slice(1)), /Expected a v-prefixed SemVer/);
  }
});

test('rejects a tag that differs from the package version', () => {
  assert.throws(() => parseRelease('v1.2.3', '1.2.4'), /does not match npm package version 1\.2\.4/);
});

test('selects the npm dist-tag using the latest version at publish time', () => {
  const tag = (version, latest) => distTag(parseRelease(`v${version}`, version), latest === null ? {} : { latest });
  assert.equal(tag('1.2.3', null), 'latest');
  assert.equal(tag('1.10.0', '1.9.9'), 'latest');
  assert.equal(tag('0.4.1', '0.5.0'), 'release-0.4');
  assert.equal(tag('1.2.3', '1.2.4-rc.1'), 'release-1.2');
  assert.equal(tag('1.2.3-rc.1', '1.2.2'), 'next');
  assert.equal(tag('1.2.3', '1.2.3-rc.1+build.7'), 'latest');
  assert.throws(() => tag('1.2.3', 'invalid'), /Invalid npm latest version/);
});

const packageVersion = '@freesialuo/contrib-scout@1.2.3';
const integrity = 'sha512-expected';

test('rejects an existing version with different integrity before publishing', async t => {
  const lookup = t.mock.fn(() => ({ integrity: 'sha512-conflict', tags: { latest: '1.2.3' } }));
  const publish = t.mock.fn();
  await assert.rejects(publishOnce({ packageVersion, integrity, lookup, publish }), /already exists with a different tarball/);
  assert.equal(publish.mock.callCount(), 0);
});

test('treats an existing version with the same integrity as a no-op', async t => {
  const lookup = t.mock.fn(() => ({ integrity, tags: { latest: '1.2.3' } }));
  const publish = t.mock.fn();
  assert.equal(await publishOnce({ packageVersion, integrity, lookup, publish }), 'already-published');
  assert.equal(publish.mock.callCount(), 0);
});

test('publishes an absent version once', async t => {
  const lookup = t.mock.fn(() => ({ integrity: null, tags: { latest: '2.0.0' } }));
  const publish = t.mock.fn(() => ({ status: 0 }));
  assert.equal(await publishOnce({ packageVersion, integrity, lookup, publish }), 'published');
  assert.equal(lookup.mock.callCount(), 1);
  assert.deepEqual(publish.mock.calls.map(call => call.arguments), [[{ latest: '2.0.0' }]]);
});

test('accepts a publish race only if the same bytes won', async t => {
  const publish = t.mock.fn(() => ({ status: 1 }));
  const lookup = t.mock.fn(() => ({ integrity, tags: { latest: '1.2.3' } }));
  lookup.mock.mockImplementationOnce(() => ({ integrity: null, tags: {} }));
  assert.equal(await publishOnce({ packageVersion, integrity, lookup, publish }), 'already-published');
  assert.equal(lookup.mock.callCount(), 2);
  assert.equal(publish.mock.callCount(), 1);

  const conflict = t.mock.fn(() => ({ integrity: 'sha512-conflict', tags: { latest: '1.2.3' } }));
  conflict.mock.mockImplementationOnce(() => ({ integrity: null, tags: {} }));
  await assert.rejects(publishOnce({ packageVersion, integrity, lookup: conflict, publish }), /already exists with a different tarball/);
});

test('surfaces a failed publish when the version remains absent', async t => {
  const lookup = t.mock.fn(() => ({ integrity: null, tags: { latest: '2.0.0' } }));
  const publish = t.mock.fn(() => ({ status: 42 }));
  await assert.rejects(publishOnce({ packageVersion, integrity, lookup, publish }), /npm publish failed for @freesialuo\/contrib-scout@1\.2\.3 \(exit 42\)/);
  assert.equal(lookup.mock.callCount(), 2);
  assert.equal(publish.mock.callCount(), 1);
});

test('refuses to stage GitHub assets that npm can no longer match', async () => {
  const check = existing => assertNotDiverged({ packageVersion: 'pkg@1.0.0', integrity: 'sha512-a', lookup: async () => existing });
  assert.equal(await check(null), 'unpublished');
  assert.equal(await check('sha512-a'), 'already-published');
  await assert.rejects(check('sha512-b'), /already exists with a different tarball.*manual recovery.*original SHA256SUMS.*patch version/);
});
