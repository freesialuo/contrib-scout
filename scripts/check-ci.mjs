import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const jobs = JSON.parse(process.env.RESULTS);
for (const job of ['quality', 'msrv', 'policy']) {
  assert.equal(jobs[job]?.result, 'success', `${job} did not pass`);
}

if (process.env.RELEASE_BUILDS_NATIVE === 'true') {
  // release.yml requires its own optimized matrix before it can pack.
  assert.equal(jobs.native?.result, 'skipped', 'expected the release to run the native build');
} else {
  assert.equal(jobs.native?.result, 'success', 'native build did not pass');
  const targets = JSON.parse(readFileSync(new URL('../npm/targets.json', import.meta.url)));
  const tested = JSON.parse(jobs.native.outputs.tested);
  for (const target of Object.keys(targets)) {
    assert.equal(tested[target], 'passed', `missing successful native tests for ${target}`);
  }
}
