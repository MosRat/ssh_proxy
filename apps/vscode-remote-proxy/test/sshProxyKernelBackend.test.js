const assert = require('node:assert/strict');
const test = require('node:test');
const Module = require('node:module');

const originalLoad = Module._load;
let SshProxyKernelBackend;
try {
  Module._load = function(request, ...args) {
    if (request === 'vscode') {
      return {
        EventEmitter: class { fire() {} dispose() {} },
        env: { appName: 'test' },
        workspace: { workspaceFolders: [] },
      };
    }
    return originalLoad.call(this, request, ...args);
  };
  ({ SshProxyKernelBackend } = require('../out/sshProxyKernelBackend'));
} finally {
  Module._load = originalLoad;
}

test('restart awaits daemon down before publishing the next session', async () => {
  const backend = new SshProxyKernelBackend({ appendLine() {} });
  const calls = [];
  let finishDown;
  const cli = {
    async vscodeUpJson({ target }) { calls.push(target); return { ok: true }; },
    async vscodeStatusJson() { return { health: 'healthy' }; },
    downJson() { return new Promise(resolve => { finishDown = resolve; }); },
  };
  backend.availableCli = async () => cli;
  backend.cliForCurrent = () => cli;
  const proxy = { local: { url: 'http://localhost:3128' }, remoteUrl: 'http://localhost:6789', remotePort: 6789 };
  await backend.start({}, 'one', proxy);
  const stopped = backend.stop();
  const restarted = backend.start({}, 'two', proxy);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(calls, ['one']);
  finishDown({ ok: true });
  await Promise.all([stopped, restarted]);
  assert.deepEqual(calls, ['one', 'two']);
  assert.equal(backend.currentSshHost, 'two');
  assert.equal(backend.status, 'running');
});

test('daemon down failure clears the session, redacts the log, and permits disposal', async () => {
  const log = [];
  const backend = new SshProxyKernelBackend({ appendLine(line) { log.push(line); } });
  const cli = {
    async vscodeUpJson() { return { ok: true }; },
    async vscodeStatusJson() { return { health: 'healthy' }; },
    async downJson() { throw new Error('down http://user:private@host'); },
  };
  backend.availableCli = async () => cli;
  backend.cliForCurrent = () => cli;
  const proxy = { local: { url: 'http://localhost:3128' }, remoteUrl: 'http://localhost:6789', remotePort: 6789 };
  await backend.start({}, 'one', proxy);
  await assert.rejects(backend.stop(), /down/);
  assert.equal(backend.status, 'stopped');
  assert.equal(backend.currentSshHost, undefined);
  assert.equal(backend.appliedProxy, undefined);
  assert.ok(log.some(line => line.includes('<redacted>@host')));
  assert.ok(log.every(line => !line.includes('private')));
  await backend.start({}, 'two', proxy);
  await backend.dispose();
});
