import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { expectedAssetNames, formatChecksums, makeLatest } from './github-release-decisions.mjs';
import { publishedState } from './npm-registry.mjs';
import { distTag, parseRelease, publishOnce } from './npm-release-decisions.mjs';

test('queued stable releases keep both latest versions current in either order', async () => {
  for (const versions of [['0.10.0', '0.9.1'], ['0.9.1', '0.10.0']]) {
    const tags = { latest: '0.9.0' };
    const releases = [{ tag: 'v0.9.0', latest: true }];
    for (const version of versions) {
      const release = { version, prerelease: false };
      await publishOnce({
        packageVersion: `pkg@${version}`, integrity: 'sha512-test',
        lookup: () => ({ tags: { ...tags }, integrity: null }),
        publish: currentTags => {
          tags[distTag(release, currentTags)] = version;
          return { status: 0 };
        },
      });
      const previous = releases.find(item => item.latest);
      const latest = makeLatest(release, previous.tag);
      if (latest) previous.latest = false;
      releases.push({ tag: `v${version}`, latest });
    }
    assert.equal(tags.latest, '0.10.0');
    assert.equal(tags['release-0.9'], versions[1] === '0.9.1' ? '0.9.1' : undefined);
    assert.equal(releases.find(item => item.latest).tag, 'v0.10.0');
  }
});

test('queued publications preserve the newest version of each npm channel', async t => {
  let tags;
  t.mock.method(globalThis, 'fetch', async () => Response.json({ versions: {}, 'dist-tags': tags }));
  for (const [channel, older, newer] of [
    ['next', '1.1.0-rc.2', '1.1.0-rc.10'],
    ['next', '1.1.0-alpha', '1.1.0-alpha.1'],
    ['next', '1.1.0-2', '1.1.0-alpha'],
    ['next', '1.0.9-rc.1', '1.1.0-alpha'],
    ['release-0.9', '0.9.7', '0.9.8'],
  ]) {
    for (const order of [[older, newer], [newer, older]]) {
      tags = { latest: '1.0.0' };
      for (const version of order) {
        const release = parseRelease(`v${version}`, version);
        await publishOnce({
          packageVersion: `pkg@${version}`, integrity: 'sha512-test',
          lookup: () => publishedState('pkg', version),
          publish: currentTags => {
            tags[distTag(release, currentTags)] = version;
            return { status: 0 };
          },
        });
      }
      assert.equal(tags[channel], newer, order.join(', '));
      assert.equal(tags.latest, '1.0.0');
      if (order[1] === older) assert.equal(tags[`version-${older}`], older);
    }
  }
});

test('first-release instructions publish through the verified release-assets path', () => {
  const guide = readFileSync(new URL('../docs/releasing.md', import.meta.url), 'utf8');
  const firstRelease = guide.split('## First release of a new package')[1];
  assert.match(firstRelease, /gh run download "\$run_id" -n release-assets -D "\$assets"/);
  assert.match(firstRelease, /node scripts\/github-release\.mjs publish "\$tag" "\$assets"/);
  assert.doesNotMatch(firstRelease, /gh release edit/);
});

test('requires the tested assets in the draft and matching npm integrity before publication', t => {
  const dir = mkdtempSync(join(tmpdir(), 'contrib-scout-publish-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const directory = join(dir, 'assets');
  mkdirSync(directory);
  const read = file => JSON.parse(readFileSync(new URL(`../npm/${file}`, import.meta.url), 'utf8'));
  const { name, version } = read('package.json');
  const tag = `v${version}`;
  const tarball = `${name.replace(/^@/, '').replace('/', '-')}-${version}.tgz`;
  const assets = [];
  for (const name of expectedAssetNames(tag, read('targets.json'), tarball)) {
    if (name === 'SHA256SUMS') continue;
    writeFileSync(join(directory, name), name);
    assets.push({ name, sha256: createHash('sha256').update(name).digest('hex') });
  }
  const checksums = formatChecksums(assets);
  writeFileSync(join(directory, 'SHA256SUMS'), checksums);
  assets.push({ name: 'SHA256SUMS', sha256: createHash('sha256').update(checksums).digest('hex') });
  const integrity = `sha512-${createHash('sha512').update(tarball).digest('base64')}`;

  // Run the real publish command with an in-memory release and no external calls.
  const remote = assets.map(({ name, sha256 }) => ({ name, digest: `sha256:${sha256}` }));
  const preload = join(dir, 'fake.cjs');
  writeFileSync(preload, `
    const release = { draft: process.env.DRAFT === 'true', assets: JSON.parse(process.env.ASSETS) };
    require('node:child_process').execFileSync = (command, args) => {
      if (command !== 'gh') throw new Error(command);
      if (args[1] === '--paginate') return JSON.stringify(release);
      if (args[1].endsWith('/latest')) return 'v0.0.0';
      if (args[1] !== 'edit' || !args.includes('--draft=false')) throw new Error(args);
      console.log('EDIT');
      release.draft = false;
    };
    require('node:timers/promises').setTimeout = async ms => {
      console.log('WAIT', ms);
      if (process.env.CHANGE_DRAFT === 'true') release.assets.pop();
    };
    require('node:module').syncBuiltinESMExports();
    const replies = JSON.parse(process.env.REPLIES);
    global.fetch = async () => {
      console.log('LOOKUP');
      const integrity = replies.length > 1 ? replies.shift() : replies[0];
      if (integrity === 'missing') return new Response(null, { status: 404 });
      if (integrity === 'error') return new Response(null, { status: 503 });
      const versions = integrity ? { '${version}': { dist: { integrity } } } : {};
      return Response.json({ versions, 'dist-tags': {} });
    };
  `);
  const run = (value, { draft = true, assets = remote, changeDraft = false } = {}) => spawnSync(process.execPath,
    ['--require', preload, 'scripts/github-release.mjs', 'publish', tag, directory],
    { cwd: new URL('../', import.meta.url), encoding: 'utf8', timeout: 10_000,
      env: { REPLIES: JSON.stringify([value].flat()), DRAFT: String(draft),
        ASSETS: JSON.stringify(assets), CHANGE_DRAFT: String(changeDraft) } });
  const events = result => result.stdout.match(/LOOKUP|WAIT \d+|EDIT/g);
  const [archive, ...rest] = remote;
  for (const assets of [rest, [{ ...archive, digest: `sha256:${'0'.repeat(64)}` }, ...rest]]) {
    const result = run(integrity, { assets });
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /must hold the tested assets/);
    assert.doesNotMatch(result.stdout, /LOOKUP|EDIT/);
  }
  const delayed = run(['missing', '', integrity]);
  assert.equal(delayed.status, 0, delayed.stderr);
  assert.deepEqual(events(delayed), ['LOOKUP', 'WAIT 30000', 'LOOKUP', 'WAIT 30000', 'LOOKUP', 'EDIT']);
  const unavailable = run('');
  assert.equal(unavailable.status, 1, unavailable.stderr);
  assert.match(unavailable.stderr, /not published/);
  assert.deepEqual(events(unavailable), ['LOOKUP', ...Array(10).fill(['WAIT 30000', 'LOOKUP']).flat()]);
  const conflict = run(['', 'different', integrity]);
  assert.equal(conflict.status, 1, conflict.stderr);
  assert.match(conflict.stderr, /different tarball/);
  assert.deepEqual(events(conflict), ['LOOKUP', 'WAIT 30000', 'LOOKUP']);
  const changedDraft = run(['', integrity], { changeDraft: true });
  assert.equal(changedDraft.status, 1, changedDraft.stderr);
  assert.match(changedDraft.stderr, /must hold the tested assets/);
  assert.doesNotMatch(changedDraft.stdout, /EDIT/);
  for (const [value, message] of [['different', /different tarball/], ['error', /HTTP 503/]]) {
    const result = run(value);
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, message);
    assert.deepEqual(events(result), ['LOOKUP']);
  }
  const matching = run(integrity);
  assert.equal(matching.status, 0, matching.stderr);
  assert.deepEqual(events(matching), ['LOOKUP', 'EDIT']);
  const published = run('', { draft: false });
  assert.equal(published.status, 0, published.stderr);
  assert.doesNotMatch(published.stdout, /LOOKUP|EDIT/);

  const localArchive = join(directory, archive.name);
  writeFileSync(localArchive, 'changed');
  const changed = run(integrity);
  assert.equal(changed.status, 1, changed.stderr);
  assert.match(changed.stderr, /SHA256SUMS does not match/);
  assert.doesNotMatch(changed.stdout, /LOOKUP|EDIT/);

  rmSync(localArchive);
  const missing = run(integrity);
  assert.equal(missing.status, 1, missing.stderr);
  assert.match(missing.stderr, /Unexpected release assets/);
  assert.doesNotMatch(missing.stdout, /LOOKUP|EDIT/);
});
