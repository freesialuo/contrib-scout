#!/usr/bin/env node

const { spawn } = require('node:child_process');
const { constants } = require('node:os');
const { join } = require('node:path');
const targets = require('../targets.json');

function resolveTarget(platform, arch) {
  const target = `${platform}-${arch}`;
  if (target === 'win32-arm64' && !targets[target]) return 'win32-x64';
  return target;
}

// The Linux binaries link against glibc; on musl (e.g. Alpine) they fail with a bare ENOENT.
// Node reports no glibc runtime there. Any failure to read the report means "assume glibc".
function isMuslLinux() {
  if (process.platform !== 'linux') return false;
  try {
    return !process.report.getReport().header.glibcVersionRuntime;
  } catch {
    return false;
  }
}

function main() {
  const target = resolveTarget(process.platform, process.arch);
  const executable = targets[target];
  if (!executable) {
    console.error(`contrib-scout has no bundled binary for ${process.platform}-${process.arch}. Supported targets: ${Object.keys(targets).join(', ')}.`);
    process.exitCode = 1;
    return;
  }
  if (isMuslLinux()) {
    console.error('The prebuilt contrib-scout needs glibc and does not run on musl systems such as Alpine Linux. Build it from source instead: see https://github.com/freesialuo/contrib-scout#install');
    process.exitCode = 1;
    return;
  }

  const binary = join(__dirname, '..', 'native', target, executable);
  // Install handlers before spawning so even a signal during startup is forwarded.
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
    process.on(signal, () => child.kill(process.platform === 'win32' ? 'SIGTERM' : signal));
  }
  const child = spawn(binary, process.argv.slice(2), { stdio: 'inherit' });
  child.on('error', error => {
    console.error(`contrib-scout could not start its ${target} binary: ${error.message}`);
    process.exitCode = 1;
  });
  child.on('exit', (code, signal) => {
    process.exitCode = signal ? 128 + (constants.signals[signal] ?? 0) : (code ?? 1);
  });
}

module.exports = { resolveTarget };
if (require.main === module) main();
