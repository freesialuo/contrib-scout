// Run against the installed Linux npm command, with an offline stand-in for gh.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

test('cancelling the launcher PID terminates its in-flight gh search', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'scout-cancel-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const socketPath = join(dir, 'ready.sock');
  const server = createServer();
  t.after(() => server.close());
  server.listen(socketPath);
  await once(server, 'listening');

  const gh = join(dir, 'gh');
  writeFileSync(gh, `#!/usr/bin/env node
    const socket = require('node:net').connect(process.env.READY_SOCKET);
    socket.on('close', () => process.exit(0));
    socket.resume();
  `, { mode: 0o755 });
  const deadline = { signal: AbortSignal.timeout(15000) };
  const ready = once(server, 'connection', deadline);
  const launcher = spawn(process.argv[2], ['search', 'issues', 'example'], {
    env: { ...process.env, CONTRIB_SCOUT_GH: gh, CONTRIB_SCOUT_DB: join(dir, 'board.db'), READY_SOCKET: socketPath },
    stdio: 'inherit',
  });
  t.after(() => launcher.kill());
  const exit = once(launcher, 'exit', deadline);
  const [socket] = await ready;
  t.after(() => socket.destroy());
  // EOF proves that the fixture itself stopped, even if its new parent
  // has not yet reaped its PID. The test only signals the launcher.
  socket.resume();
  const closed = once(socket, 'close', deadline);
  launcher.kill('SIGTERM');
  const [status] = await Promise.all([exit, closed]);
  assert.deepEqual(status, [143, null]);
});
