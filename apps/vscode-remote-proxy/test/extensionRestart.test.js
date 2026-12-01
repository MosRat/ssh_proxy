const assert = require('node:assert/strict');
const test = require('node:test');
const Module = require('node:module');

function activateWithBackend(t, backend, detectLocalProxy) {
  const messages = [];
  const showMessage = async (message) => { messages.push(message); };
  const config = { enabled: true, autoStart: false, healthCheckEnabled: true, healthCheckIntervalSeconds: 1, healthCheckFailureThreshold: 1 };
  const mocks = {
    vscode: {
      window: {
        createOutputChannel: () => ({ appendLine() {} }),
        createStatusBarItem: () => ({ show() {}, dispose() {} }),
        onDidChangeWindowState() {},
        showWarningMessage: showMessage,
        showInformationMessage: showMessage,
        showErrorMessage: showMessage,
      },
      StatusBarAlignment: { Left: 1 },
    },
    './commandRegistry': { registerRemoteProxyCommands() {} },
    './config': { readConfig: () => config, readHostProfile: () => ({}), applyHostProfile: value => value },
    './remoteContext': { getRemoteContext: () => ({ kind: 'ssh', sshHost: 'box' }) },
    './sshProxyKernelBackend': { SshProxyKernelBackend: class { constructor() { return backend; } } },
    './statusPresenter': { updateRemoteProxyStatusBar() {} },
    './proxyDetection': { detectLocalProxy, makeRemoteProxyUrl: () => 'http://localhost:8080' },
  };
  const originalLoad = Module._load;
  const entry = require.resolve('../out/extension');
  delete require.cache[entry];
  let extension;
  try {
    Module._load = function(request, parent, ...args) {
      if (request === 'vscode' || (parent?.filename === entry && Object.hasOwn(mocks, request))) {
        return mocks[request];
      }
      return originalLoad.call(this, request, parent, ...args);
    };
    extension = require(entry);
  } finally {
    Module._load = originalLoad;
  }
  const context = { subscriptions: [] };
  extension.activate(context);
  t.after(() => extension.deactivate());
  const controller = context.subscriptions.find(item => item?.restart);
  controller.ensureForwardingBackend = async () => backend;
  return { controller, messages, config };
}

function fakeBackend(calls) {
  return {
    status: 'running',
    onDidChange() {},
    fail() { this.status = 'failed'; },
    async stop() { calls.push('down'); throw new Error('daemon unavailable'); },
    async refreshStatus() { throw new Error('daemon unavailable'); },
    async startAndWait() { this.status = 'running'; calls.push('up'); },
    async dispose() {},
  };
}

test('health recovery starts after a failed down without opening dialogs', async (t) => {
  const calls = [];
  const { controller, messages, config } = activateWithBackend(t, fakeBackend(calls), async () => ({ url: 'http://localhost:8080' }));
  await controller.monitorHealth(config);
  assert.deepEqual(calls, ['down', 'up']);
  assert.deepEqual(messages, []);
});

test('restart during local proxy detection starts once and discards the stale result', async (t) => {
  const calls = [];
  const started = Promise.withResolvers();
  const pending = Promise.withResolvers();
  let first = true;
  const { controller, messages } = activateWithBackend(t, fakeBackend(calls), async () => {
    if (first) {
      first = false;
      started.resolve();
      return pending.promise;
    }
    return { url: 'http://localhost:8080' };
  });
  const previous = controller.start();
  await started.promise;
  await controller.restart({ interactive: false });
  pending.resolve(undefined);
  await previous;
  assert.deepEqual(calls, ['down', 'up']);
  assert.deepEqual(messages, []);
});

for (const terminalState of ['failed', 'cancelled', 'healthy']) {
  test('monitors waiting_retry through ' + terminalState, async (t) => {
    const calls = [];
    const backend = fakeBackend(calls);
    backend.currentSshHost = 'box';
    const states = ['waiting_retry', terminalState, terminalState];
    backend.refreshStatus = async () => {
      const state = states.shift();
      calls.push(state);
      backend.status = state === 'waiting_retry' ? 'starting' : state === 'healthy' ? 'running' : 'failed';
    };
    const { controller, config, messages } = activateWithBackend(t, backend, async () => ({ url: 'http://localhost:8080' }));
    config.autoStart = true;
    config.healthCheckFailureThreshold = 2;
    for (let i = 0; i < 3; i++) {
      controller.lastHealthCheckAt = 0;
      await controller.checkHostChange();
    }
    const expected = ['waiting_retry', terminalState, terminalState];
    if (terminalState !== 'healthy') expected.push('down', 'up');
    assert.deepEqual(calls, expected);
    assert.deepEqual(messages, []);
  });
}
