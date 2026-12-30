import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const targets = JSON.parse(readFileSync(new URL('../npm/targets.json', import.meta.url)));
const passed = Object.fromEntries(Object.keys(targets).map(target => [target, 'passed']));

function check({ tested = passed, release = false, ...overrides } = {}) {
  const results = {
    quality: { result: 'success' },
    msrv: { result: 'success' },
    policy: { result: 'success' },
    native: { result: 'success', outputs: { tested: JSON.stringify(tested) } },
    ...overrides,
  };
  return spawnSync(process.execPath, ['scripts/check-ci.mjs'], {
    cwd: new URL('../', import.meta.url),
    env: { ...process.env, RESULTS: JSON.stringify(results), RELEASE_BUILDS_NATIVE: String(release) },
    encoding: 'utf8',
  });
}

test('the CI gate requires every job and every published platform', () => {
  const complete = check();
  assert.equal(complete.status, 0, complete.stderr);
  for (const [job, result] of [['quality', 'failure'], ['msrv', 'cancelled'], ['policy', 'skipped'], ['native', 'failure']]) {
    const failed = check({ [job]: { result } });
    assert.equal(failed.status, 1);
    assert.match(failed.stderr, new RegExp(job));
  }
  const partial = { ...passed };
  delete partial['darwin-x64'];
  assert.equal(check({ tested: partial }).status, 1);
  assert.equal(check({ tested: { ...passed, 'linux-arm64': 'skipped' } }).status, 1);
});

test('only a release running its own native matrix can skip the CI matrix', () => {
  const native = { result: 'skipped' };
  assert.equal(check({ native }).status, 1);
  const tag = check({ native, release: true });
  assert.equal(tag.status, 0, tag.stderr);
  assert.equal(check({ native, release: true, policy: { result: 'failure' } }).status, 1);
});
