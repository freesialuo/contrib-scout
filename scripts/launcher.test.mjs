import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { constants, tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { test } from 'node:test';
import { resolveTarget } from '../npm/bin/contrib-scout.cjs';

function stageDirectory(t) {
  const stage = mkdtempSync(join(tmpdir(), 'contrib-scout-launcher-'));
  t.after(() => rmSync(stage, { recursive: true, force: true }));
  return stage;
}

function stageLauncher(t, { withBinary = true, stage = stageDirectory(t) } = {}) {
  mkdirSync(join(stage, 'bin'), { recursive: true });
  const launcher = join(stage, 'bin', 'contrib-scout.cjs');
  copyFileSync(new URL('../npm/bin/contrib-scout.cjs', import.meta.url), launcher);
  copyFileSync(new URL('../npm/targets.json', import.meta.url), join(stage, 'targets.json'));
  if (!withBinary) return launcher;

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

// Match the staged target and let the launcher reach spawn even on a musl host.
function launcherArgs(launcher) {
  const preload = join(dirname(launcher), 'host.cjs');
  writeFileSync(preload, `
    Object.defineProperty(process, 'platform', { value: '${process.platform}' });
    process.report.getReport = () => ({ header: { glibcVersionRuntime: '2.31' } });
  `);
  return ['--require', preload, launcher];
}

test('passes through native exit codes', t => {
  const args = launcherArgs(stageLauncher(t));
  for (const code of [0, 1, 2, 7]) {
    const result = spawnSync(process.execPath, [...args, '-e', `process.exit(${code})`]);
    assert.equal(result.status, code, result.stderr?.toString());
  }
});

for (const install of ['global', '_npx']) {
  test(`short name forwards arguments and exit status (${install})`, t => {
    const manifest = JSON.parse(readFileSync(new URL('../npm-alias/package.json', import.meta.url), 'utf8'));
    assert.equal(manifest.dependencies['contrib-scout-program'], 'npm:@freesialuo/contrib-scout@latest');
    const modules = join(stageDirectory(t), install, 'node_modules');
    const program = join(modules, 'contrib-scout-program');
    stageLauncher(t, { stage: program });
    copyFileSync(new URL('../npm/package.json', import.meta.url), join(program, 'package.json'));
    const bin = manifest.bin['contrib-scout'];
    const alias = join(modules, manifest.name, bin);
    mkdirSync(dirname(alias));
    copyFileSync(new URL(`../npm-alias/${bin}`, import.meta.url), alias);

    const stub = 'console.log(JSON.stringify(process.argv.slice(1))); process.exitCode = 7';
    const args = ['search', '--query', 'two words', '--', ''];
    const result = spawnSync(process.execPath, [...launcherArgs(alias), '-e', stub, '--', ...args], { encoding: 'utf8' });
    assert.equal(result.status, 7, result.stderr);
    assert.deepEqual(JSON.parse(result.stdout), args);
    if (install === '_npx') {
      assert.match(result.stderr, /npx does not update this copy.*npx @freesialuo\/contrib-scout@latest/);
    } else {
      assert.equal(result.stderr, '');
    }
  });
}

test('reports an unsupported target', t => {
  const launcher = stageLauncher(t);
  writeFileSync(join(dirname(launcher), '..', 'targets.json'), '{}');
  const result = spawnSync(process.execPath, launcherArgs(launcher), { encoding: 'utf8' });
  assert.equal(result.status, 1);
  assert.ok(result.stderr.includes(`no bundled binary for ${process.platform}-${process.arch}`));
});

test('reports a missing bundled executable', t => {
  const args = launcherArgs(stageLauncher(t, { withBinary: false }));
  const result = spawnSync(process.execPath, args, { encoding: 'utf8' });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /could not start its .* binary: .*ENOENT/);
});

test('reports the glibc requirement on musl Linux', t => {
  const launcher = stageLauncher(t);
  const preload = join(dirname(launcher), 'musl.cjs');
  writeFileSync(preload, `
    Object.defineProperty(process, 'platform', { value: 'linux' });
    process.report.getReport = () => ({ header: {} });
  `);
  const result = spawnSync(process.execPath, ['--require', preload, launcher], { encoding: 'utf8' });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /does not run on musl systems .* Build it from source/);
});

for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  test(`forwards ${signal} to the native process and waits for its exit`, { skip: process.platform === 'win32' }, async t => {
    const args = launcherArgs(stageLauncher(t));
    const stub = "require('node:fs').writeSync(1, String(process.pid)); setTimeout(() => process.exit(99), 10000)";
    const child = spawn(process.execPath, [...args, '-e', stub], { stdio: ['ignore', 'pipe', 'inherit'] });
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
