import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { once } from 'node:events';
import { WebSocketServer } from 'ws';
import { spawnWindowsProxy, WindowsProxyCleanupError } from '../src/windowsProxyJob';
import { connectRecoveringCodex, CodexRequestError as RecoveryRequestError } from '../src/codexConnection';
const root = path.resolve(__dirname, '../..');
const { connectCodex, CodexRequestError } = require(process.argv[2] ?? path.join(root, 'dist/index.cjs')) as typeof import('../src/index');

async function main(): Promise<void> {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'scode-codex-connection-'));
  const server = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await once(server, 'listening');
  const address = server.address();
  assert.ok(address && typeof address !== 'string');
  const proxyEnv: NodeJS.ProcessEnv = { ...process.env, SCODE_NATIVE_ENV_SENTINEL: 'owned-proxy' };
  delete proxyEnv.CODEX_THREAD_ID;
  const config = { codexArgv: [process.execPath, path.join(root, 'test/fixtures/codex-stdio-proxy.mjs'), String(address.port), 'normal'],
    socket: 'fixture-native.sock', env: proxyEnv as Record<string, string> };
  const calls: Array<{ method: string; params?: Record<string, unknown> }> = [];
  const clientReplies: unknown[] = [];
  const original = process.env.CODEX_THREAD_ID ?? 'fixture-original';
  let connections = 0;
  server.on('connection', socket => {
    connections++;
    socket.on('message', bytes => {
      const call = JSON.parse(bytes.toString());
      if (typeof call.method !== 'string') { clientReplies.push(call); return; }
      calls.push(call);
      if (call.method === 'initialized') {
        socket.send(JSON.stringify({ jsonrpc: '2.0', method: 'thread/started', params: { thread: { id: original } } }));
        return;
      }
      if (call.method === 'fixture/drop') { socket.close(); return; }
      if (call.method === 'fixture/rpc-error') {
        socket.send(JSON.stringify({ jsonrpc: '2.0', id: call.id,
          error: { code: -32000, message: 'failed after admission', data: { mayHaveExecuted: true } } }));
        return;
      }
      if (call.method === 'fixture/observer-before-reply') {
        socket.send(JSON.stringify({ jsonrpc: '2.0', method: call.params.asynchronous ? 'fixture/async-throw' : 'fixture/sync-throw' }));
        setTimeout(() => {
          if (socket.readyState === 1) socket.send(JSON.stringify({ jsonrpc: '2.0', id: call.id, result: { alive: true } }));
        }, 40);
        return;
      }
      if (call.method === 'fixture/server-request-collision') {
        socket.send(JSON.stringify({ jsonrpc: '2.0', id: call.id,
          method: 'account/chatgptAuthTokens/refresh', params: { reason: 'unauthorized' } }));
        setTimeout(() => {
          if (socket.readyState === 1) socket.send(JSON.stringify({ jsonrpc: '2.0', id: call.id,
            result: { source: 'actual response' } }));
        }, 40);
        return;
      }
      const result = call.method === 'initialize' ? { userAgent: 'native-protocol-fixture/0.163.0' }
        : call.method === 'thread/loaded/list' ? { data: [original, 'another'], nextCursor: null } : {};
      socket.send(JSON.stringify({ jsonrpc: '2.0', id: call.id, result }));
    });
  });
  const waitFor = async (predicate: () => boolean) => {
    const deadline = Date.now() + 3000;
    while (!predicate() && Date.now() < deadline) await new Promise(resolve => setTimeout(resolve, 10));
    assert.ok(predicate(), 'native process integration did not reach the expected state');
  };
  try {
    await assert.rejects(connectCodex({ codexArgv: ['bad\0argv'] }), /configuration/);
    await assert.rejects(connectCodex({ ...config, env: { 'bad\0name': 'value' } }), /configuration/);
    await assert.rejects(connectCodex({ ...config, env: { VALUE: 1 } as unknown as Record<string, string> }), /configuration/);
    assert.equal(connections, 0);
    const events: string[] = [];
    const observerErrors: unknown[] = [];
    const native = await connectCodex({ ...config, onNotificationError(error) {
      observerErrors.push(error);
      if (observerErrors.length === 1) throw new Error('diagnostic observer also failed');
      return Promise.reject(new Error('asynchronous diagnostic observer also failed'));
    } }, event => {
      events.push(event.method);
      if (event.method === 'fixture/sync-throw') throw new Error('synchronous observer failed');
      if (event.method === 'fixture/async-throw') return Promise.reject(new Error('asynchronous observer failed'));
    });
    try {
      assert.deepEqual(native.initialized, { userAgent: 'native-protocol-fixture/0.163.0' });
      assert.deepEqual(await native.request('thread/loaded/list', {}), { data: [original, 'another'], nextCursor: null });
      await waitFor(() => events.includes('thread/started'));
      assert.equal(connections, 1, 'inventory and notifications share the same official-proxy connection');
      assert.deepEqual(await native.request('fixture/server-request-collision', {}), { source: 'actual response' },
        'a broadcast server request with the same numeric ID must not consume the pending response');
      assert.equal(clientReplies.length, 0, 'inspection must not race the frontend to answer an auth broadcast');
      assert.ok(!events.includes('account/chatgptAuthTokens/refresh'), 'server requests are not notifications');
      for (const asynchronous of [false, true]) {
        assert.deepEqual(await native.request('fixture/observer-before-reply', { asynchronous }), { alive: true },
          'neither a notification observer nor its diagnostic sink may reject pending requests');
      }
      assert.equal(observerErrors.length, 2);
      assert.equal(native.lastNotificationError, observerErrors[1]);
      assert.match(String(native.lastNotificationError), /asynchronous observer failed/);
      const circular: Record<string, unknown> = {};
      circular.self = circular;
      await assert.rejects(native.request('fixture/encode', circular), error =>
        error instanceof CodexRequestError && error.outcome === 'not_sent');
      assert.equal(calls.filter(call => call.method === 'fixture/encode').length, 0);
      await assert.rejects(native.request('fixture/rpc-error', {}), error => {
        assert.ok(error instanceof CodexRequestError);
        assert.equal(error.outcome, 'unknown', 'an RPC error alone does not prove no side effect');
        assert.deepEqual(error.rpcError, { code: -32000, message: 'failed after admission', data: { mayHaveExecuted: true } });
        return true;
      });
      await assert.rejects(native.request('fixture/drop', {}), error =>
        error instanceof CodexRequestError && error.outcome === 'unknown' && /closed|exited/.test(error.message));
      assert.equal(calls.filter(call => call.method === 'fixture/drop').length, 1, 'response loss is never retried');
    } finally { await native.close(); await native.close(); }
    await assert.rejects(native.request('thread/loaded/list', {}), error =>
      error instanceof CodexRequestError && error.outcome === 'not_sent');

    const stubborn = await connectCodex({ ...config, closeTimeoutMs: 600,
      codexArgv: [...config.codexArgv.slice(0, -1), 'ignore-close'] });
    let exited = false;
    void stubborn.exited.then(() => { exited = true; });
    const closingAt = Date.now();
    const closing = stubborn.close();
    assert.equal(stubborn.close(), closing, 'concurrent close calls share the actual child-exit barrier');
    await closing;
    assert.equal(exited, true, 'close cannot report success before its spawned proxy exits');
    assert.ok(Date.now() - closingAt < 2000, 'an uncooperative owned proxy must stop within the configured bounded phases');
    await assert.rejects(connectCodex({ codexArgv: [path.join(directory, 'missing-native-binary')] }), /ENOENT|exited/);
    await assert.rejects(connectCodex({ ...config,
      codexArgv: [...config.codexArgv.slice(0, -1), 'http-refusal'] }), /Unexpected server response: 503/);

    if (process.platform === 'win32') {
      // Resolve a bare executable against the supplied PATH and exercise the
      // native argv boundary with characters significant to both shells.
      const binary = path.join(directory, 'fixture-node.exe');
      fs.copyFileSync(process.execPath, binary);
      const output = path.join(directory, 'argv roundtrip.json');
      const selected = ['word with spaces', 'double"quote', 'trailing\\', '%PATH% & 🧪', ''];
      const proxy = await spawnWindowsProxy(['fixture-node', '-e',
        'require("fs").writeFileSync(process.argv[1],JSON.stringify(process.argv.slice(2))); process.exit(42)',
        output, ...selected], { PATH: directory, SystemRoot: process.env.SystemRoot });
      assert.equal((await proxy.exited).code, 42);
      assert.deepEqual(JSON.parse(fs.readFileSync(output, 'utf8')), selected);
      // Force the keeper itself to exit through the returned ChildProcess
      // handle. A missing drain receipt is a different case from a slow exit.
      const interrupted = await spawnWindowsProxy([process.execPath, '-e', 'setInterval(()=>{},1000)'], process.env);
      interrupted.child.kill();
      await assert.rejects(interrupted.exited, WindowsProxyCleanupError);
    }

    for (const shutdown of [false, true]) {
      const journal = path.join(directory, `recovery-${shutdown}.jsonl`);
      const snapshots: Array<number | undefined> = [];
      const recovering = await connectRecoveringCodex({ ...config, closeTimeoutMs: 300,
        codexArgv: [...config.codexArgv.slice(0, -1), 'fail-reconnect-close'],
        env: { ...config.env, SCODE_FIXTURE_RECONNECT_JOURNAL: journal } }, undefined, pid => snapshots.push(pid));
      const spawned = () => fs.readFileSync(journal, 'utf8').trim().split('\n').map(line => JSON.parse(line));
      try {
        await assert.rejects(recovering.request('fixture/drop', {}), error =>
          error instanceof RecoveryRequestError && error.outcome === 'unknown');
        const rejected = await Promise.allSettled([1, 2].map(() => recovering.request('fixture/never-send', {})));
        assert.ok(rejected.every(result => result.status === 'rejected'));
        const proxies = spawned().filter(row => row.phase === 'proxy');
        assert.equal(proxies.length, 2);
        if (process.platform !== 'win32') {
          assert.ok(rejected.every(result => result.status === 'rejected' && result.reason instanceof RecoveryRequestError
            && result.reason.outcome === 'not_sent' && result.reason.message.includes(String(proxies[1].pid))));
          assert.equal(snapshots.at(-1), proxies[1].pid);
          assert.ok(!fs.existsSync(journal + '.drained'));
        }
        if (shutdown) {
          await recovering.close();
          assert.equal(spawned().filter(row => row.phase === 'proxy').length, 2);
          await assert.rejects(recovering.request('thread/loaded/list', {}), /closed/);
        } else {
          const deadline = Date.now() + 15000;
          for (;;) {
            try { await recovering.request('thread/loaded/list', {}); break; }
            catch (error) {
              if (Date.now() >= deadline || !(error instanceof RecoveryRequestError && error.outcome === 'not_sent')) throw error;
              await new Promise(resolve => setTimeout(resolve, 50));
            }
          }
          assert.equal(spawned().filter(row => row.phase === 'proxy').length, 3);
        }
        const holders = spawned().filter(row => row.phase === 'holder');
        assert.equal(holders.length, process.platform === 'win32' ? 2 : 1);
        if (process.platform === 'win32') {
          for (const {pid} of holders) assert.throws(() => process.kill(pid, 0), {code:'ESRCH'});
          assert.ok(!fs.existsSync(journal + '.drained'), 'both descendants were stopped while sleeping');
        } else {
          assert.ok(fs.existsSync(journal + '.drained'));
          assert.equal(snapshots.at(-1), undefined);
        }
        assert.ok(!calls.some(row => row.method === 'fixture/never-send'));
      } finally { await recovering.close(); }
    }

    assert.equal(calls.filter(call => call.method === 'turn/start' || call.method === 'turn/steer' || call.method === 'thread/queue/add').length, 0);
    assert.equal((calls.find(call => call.method === 'initialize')?.params?.clientInfo as { name: string }).name, 'scode-acp-client');
    assert.ok(!calls.some(call => /thread\/(start|resume|fork)|session\/prompt/.test(call.method)),
      'transport extraction does not create a controller, resume a thread or issue an ACP task prompt');
    console.log('PASS native Codex proxy processes: shared inventory/events, request-ID and observer isolation, typed outcomes, bounded exit and proxy reconnection');
  } finally {
    for (const socket of server.clients) socket.terminate();
    await new Promise<void>(resolve => server.close(() => resolve()));
    fs.rmSync(directory, { recursive: true, force: true });
  }
}
void main().catch(error => { console.error(error); process.exitCode = 1; });
