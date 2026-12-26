import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, symlinkSync } from 'node:fs';
import { constants, tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { resolveTarget } from '../npm/bin/contrib-scout.cjs';

function stageLauncher(t) {
  const stage = mkdtempSync(join(tmpdir(), 'contrib-scout-launcher-'));
  t.after(() => rmSync(stage, { recursive: true, force: true }));
  mkdirSync(join(stage, 'bin'));
  const launcher = join(stage, 'bin', 'contrib-scout.cjs');
  copyFileSync(new URL('../npm/bin/contrib-scout.cjs', import.meta.url), launcher);
  copyFileSync(new URL('../npm/targets.json', import.meta.url), join(stage, 'targets.json'));

  // Stand in for the native CLI with Node so each test can choose the child's behavior.
  const target = resolveTarget(process.platform, process.arch);
  const directory = join(stage, 'native', target);
  mkdirSync(directory, { recursive: true });
  if (process.platform === 'win32') {
    copyFileSync(process.execPath, join(directory, 'contrib-scout.exe'));
  } else {
    symlinkSync(process.execPath, join(directory, 'contrib-scout'));
  }
  return launcher;
}

test('passes through native exit codes', t => {
  const launcher = stageLauncher(t);
  for (const code of [0, 1, 2, 7]) {
    const result = spawnSync(process.execPath, [launcher, '-e', `process.exit(${code})`]);
    assert.equal(result.status, code, result.stderr?.toString());
  }
});

for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  test(`forwards ${signal} to the native process and waits for its exit`, { skip: process.platform === 'win32' }, async t => {
    const launcher = stageLauncher(t);
    const stub = "require('node:fs').writeSync(1, String(process.pid)); setTimeout(() => process.exit(99), 10000)";
    const child = spawn(process.execPath, [launcher, '-e', stub], { stdio: ['ignore', 'pipe', 'inherit'] });
    const exit = once(child, 'exit');
    for await (const chunk of child.stdout) {
      const pid = Number(chunk.toString().trim());
      assert.ok(Number.isSafeInteger(pid) && pid > 0);
      child.kill(signal);
      const [code, terminatingSignal] = await exit;
      assert.deepEqual([code, terminatingSignal], [128 + constants.signals[signal], null]);
      assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
      return;
    }
    assert.fail('native process exited before reporting its PID');
  });
}
