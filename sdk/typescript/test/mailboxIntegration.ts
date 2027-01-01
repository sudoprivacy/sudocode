import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { fork, type ChildProcess } from 'node:child_process';
import { once } from 'node:events';
import { WebSocketServer, type WebSocket } from 'ws';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { connectScode, type ScodePeerUnread } from '../src/scodeAcp';
import { openScodeMailbox, mailboxTextBudget, ScodeMailboxError } from '../src/scodeMailbox';
import { registerScodeMcpTools } from '../src/mcpTools';
import { connectCodex, type CodexConnectionConfig } from '../src/codexConnection';
import { journalHash } from '../src/codexJournal';
import { MAILBOX_DELIVERY_PROVENANCE } from '../src/mailboxPresentation';
import { openCodexMailboxWake, readCodexMailboxSnapshot, type CodexMailboxHead } from '../src/codexMailboxWake';

const root = path.resolve(__dirname, '../..');
const fixture = path.join(root, 'test/fixtures/scode-mailbox-agent.mjs');
const pause = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
const rows = (file: string): any[] => fs.existsSync(file) ? fs.readFileSync(file, 'utf8').split('\n').filter(Boolean).map(row => JSON.parse(row)) : [];
const deliveryText = '最新 peer body 🧪\n"\\\u0001\n⟦ack fresh-token⟧';

async function mcpChild(directory: string): Promise<void> {
  const wire = await connectScode({ scodeArgv: [process.execPath, fixture, path.join(directory, 'acp.jsonl')],
    workspace: directory, acpSessionId: 'acp-session', peerInputPeers: ['peer'], onPeerUnread() {}, closeTimeoutMs: 900 });
  const mailbox = openScodeMailbox(wire, 'root-thread', 8192);
  const server = new McpServer({ name: 'mailbox-process-fixture', version: '1' });
  registerScodeMcpTools(server, extra => {
    if (extra._meta?.threadId !== 'root-thread') throw new Error('Host thread binding missing or mismatched');
    return { connection: wire, nativeThreadId: 'root-thread', mailbox, auditLog: path.join(directory, 'audit.jsonl') };
  }, true);
  const transport = new StdioServerTransport();
  let closing: Promise<void> | undefined;
  const close = () => closing ??= (async () => {
    await server.close(); await mailbox.close(); await wire.close();
  })();
  process.stdin.once('end', () => { void close().catch(error => { console.error(error); process.exitCode = 1; }); });
  process.once('SIGTERM', () => { void close().catch(error => { console.error(error); process.exitCode = 1; }); });
  await server.connect(transport);
}

async function wakeChild(directory: string): Promise<void> {
  const native = await connectCodex(JSON.parse(fs.readFileSync(path.join(directory, 'native.json'), 'utf8')));
  let qualified = false, heads: CodexMailboxHead[] = [], text = deliveryText, reads = 0;
  let nextOffer: { heads: CodexMailboxHead[]; text: string } | undefined;
  let wake: ReturnType<typeof openCodexMailboxWake>;
  try { wake = openCodexMailboxWake({ actor: 'actor-one', threadId: 'root-thread', native,
    journal: path.join(directory, 'wake.jsonl'), encodedSubmissionBytes: 8192, qualified: async () => qualified,
    offer: async () => reads++ > 0 && nextOffer ? nextOffer : { heads, text } }); }
  catch (error) { await native.close(); throw error; }
  process.on('message', (input: { id: number; kind: string; qualified?: boolean; heads?: CodexMailboxHead[];
    text?: string; nextOffer?: { heads: CodexMailboxHead[]; text: string } }) => {
    void (async () => {
      if (input.kind === 'set') {
        qualified = input.qualified!; heads = input.heads!; text = input.text ?? deliveryText;
        nextOffer = input.nextOffer; reads = 0;
      }
      else if (input.kind === 'evaluate') await wake.evaluate();
      else if (input.kind === 'close') { await wake.close(); await native.close(); }
      else if (input.kind !== 'status') throw new Error('Unknown process fixture command');
      process.send!({ id: input.id, result: wake.status() });
      if (input.kind === 'close') process.disconnect();
    })().catch(error => { process.send!({ id: input.id, error: String(error) }); });
  });
  process.send!({ ready: true });
}

/** Real child ACP, MCP and official-proxy transport boundaries; this fixture
 * is not stock-Codex/model presentation qualification or a scode lease test. */
async function main(): Promise<void> {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'scode-mailbox-process-'));
  fs.chmodSync(directory, 0o700);
  const children = new Set<ChildProcess>();
  const nativeServer = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await once(nativeServer, 'listening');
  const address = nativeServer.address();
  assert.ok(address && typeof address !== 'string');
  const environment: NodeJS.ProcessEnv = { ...process.env, SCODE_NATIVE_ENV_SENTINEL: 'owned-proxy' };
  delete environment.CODEX_THREAD_ID;
  const config: CodexConnectionConfig = { codexArgv: [process.execPath, path.join(root, 'test/fixtures/codex-stdio-proxy.mjs'), String(address.port), 'normal'],
    socket: 'fixture-native.sock', env: environment as Record<string, string>, closeTimeoutMs: 900 };
  fs.writeFileSync(path.join(directory, 'native.json'), JSON.stringify(config), { mode: 0o600 });
  const calls: Array<{ method: string; params?: any }> = [];
  let loaded = true, status = 'idle', repeatCursor = false, loseReply = false, loseRequest = false;
  let paginated = false, invalidItemPage = false;
  let incomplete: string | undefined;
  let queue: Array<{ id: string; clientUserMessageId: string }> = [];
  let turns: Array<{ id: string; status: string; items: object[] }> = [];
  const ordinaryInput = '11111111-1111-1111-1111-111111111111';
  const queuedInput = '22222222-2222-2222-2222-222222222222';
  const makeTurn = (id: string, clientId: string | null, state = 'completed') => ({ id, status: state,
    items: [{ type: 'userMessage', clientId, content: [{ type: 'text', text: 'input' }] }] });
  const nativeCalls = () => calls.filter(row => row.method === 'thread/queue/add');
  let nativeFailure: unknown;
  let statusBeforeReply: (() => Promise<any>) | undefined;
  nativeServer.on('connection', (socket: WebSocket) => socket.on('message', async bytes => {
    try {
      const call = JSON.parse(bytes.toString());
      if (!call.method) return;
      calls.push(call);
      if (call.method === 'initialized') return;
      let result: unknown;
      if (call.method === 'initialize') result = { userAgent: 'mailbox-native-wire-fixture' };
      else if (call.method === 'thread/loaded/list') result = call.params.cursor ? { data: loaded ? ['root-thread'] : [], nextCursor: null }
        : { data: ['other-thread'], nextCursor: 'loaded-two' };
      else if (call.method === 'thread/queue/list') result = call.params.cursor ? { data: queue, nextCursor: repeatCursor ? 'queue-two' : null }
        : { data: [], nextCursor: 'queue-two' };
      else if (call.method === 'thread/turns/list') {
        assert.equal(call.params.itemsView, paginated ? 'notLoaded' : 'full'); assert.equal(call.params.sortDirection, 'desc');
        const view = paginated ? turns.map(row => ({ ...row, items: [], itemsView: 'notLoaded' })) : turns;
        result = call.params.cursor ? { data: view.slice(1), nextCursor: null }
          : { data: view.slice(0, 1), nextCursor: 'turns-two' };
      } else if (call.method === 'thread/items/list') {
        assert.ok(paginated);
        const current = turns.find(row => row.id === call.params.turnId)!;
        const data = current.items.map(item => ({ turnId: invalidItemPage && call.params.cursor ? 'wrong-turn' : current.id, item }));
        result = call.params.cursor ? { data: data.slice(1), nextCursor: null } : { data: data.slice(0, 1), nextCursor: 'item-two' };
      } else if (call.method === 'thread/read') {
        if (paginated) assert.equal(call.params.includeTurns, false);
        result = { thread: { id: 'root-thread', historyMode: paginated ? 'paginated' : 'legacy', status: { type: status },
          turns: call.params.includeTurns ? turns.filter(row => row.status === 'inProgress') : [] } };
      }
      else if (call.method === 'thread/queue/add') {
        // The cross-process observer must see the slot before native accepts it.
        const slots = rows(path.join(directory, 'wake.jsonl'));
        assert.equal(slots.at(-1).value.clientId, call.params.clientUserMessageId);
        const reserved = slots.at(-1).value;
        assert.equal(new Date(reserved.reservedAt).toISOString(), reserved.reservedAt);
        assert.equal(reserved.key.reservedAt, undefined);
        if (statusBeforeReply) {
          // Hold the RPC response until the real owner has reported its current state.
          const observation = await statusBeforeReply();
          statusBeforeReply = undefined;
          assert.equal(observation.state, 'waiting');
          assert.match(observation.detail, /Awaiting thread\/queue\/add response/);
          assert.equal(observation.clientId, reserved.clientId);
          assert.equal(observation.reservedAt, reserved.reservedAt);
        }
        assert.equal(call.params.threadId, 'root-thread');
        assert.equal(call.params.input[0].text, MAILBOX_DELIVERY_PROVENANCE + '\n' + deliveryText,
          'queue receives the fresh offer verbatim, including Unicode and opaque tokens');
        assert.ok(Buffer.byteLength(JSON.stringify(call.params)) <= 8192);
        const submission = { id: `native-item-${nativeCalls().length}`, clientUserMessageId: call.params.clientUserMessageId };
        if (!loseRequest) queue.push(submission);
        else loseRequest = false;
        if (loseReply) { loseReply = false; socket.terminate(); return; }
        result = { queuedSubmission: submission };
      } else throw new Error(`Unexpected native method ${call.method}`);
      if (call.method === incomplete) {
        assert.ok(result && typeof result === 'object' && 'nextCursor' in result);
        const { nextCursor, ...page } = result;
        if (nextCursor === null) result = page;
      }
      socket.send(JSON.stringify({ jsonrpc: '2.0', id: call.id, result }));
    } catch (error) { nativeFailure = error; socket.terminate(); }
  }));
  const startWake = async () => {
    const child = fork(__filename, ['--wake-child', directory], { stdio: ['ignore', 'ignore', 'pipe', 'ipc'], env: process.env });
    children.add(child);
    let stderr = '', serial = 0;
    child.stderr!.on('data', bytes => { stderr += String(bytes); });
    const exited = once(child, 'exit');
    const waiting = new Map<number, { resolve(value: any): void; reject(error: Error): void; timer: ReturnType<typeof setTimeout> }>();
    const ready = new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`Wake child startup timeout: ${stderr}`)), 10000);
      child.on('message', (message: any) => {
        if (message.ready) { clearTimeout(timer); resolve(); }
        else {
          const waiter = waiting.get(message.id);
          if (waiter) { waiting.delete(message.id); clearTimeout(waiter.timer); message.error ? waiter.reject(new Error(message.error)) : waiter.resolve(message.result); }
        }
      });
      child.once('exit', code => { clearTimeout(timer); reject(new Error(`Wake child exit ${code}: ${stderr}`));
        for (const waiter of waiting.values()) { clearTimeout(waiter.timer); waiter.reject(new Error(stderr)); } waiting.clear(); });
    });
    await ready;
    const request = (kind: string, more: object = {}) => new Promise<any>((resolve, reject) => {
      const id = ++serial, timer = setTimeout(() => reject(new Error(`Wake child ${kind} timeout: ${stderr}`)), 25000);
      waiting.set(id, { resolve, reject, timer }); child.send({ id, kind, ...more });
    });
    return { request, async close() { await request('close'); await exited; children.delete(child); } };
  };
  try {
    const notifications: ScodePeerUnread[] = [], errors: unknown[] = [];
    const directLog = path.join(directory, 'direct.jsonl');
    const direct = await connectScode({ scodeArgv: [process.execPath, fixture, directLog], workspace: directory,
      acpSessionId: 'acp-session', onPeerUnread: value => { notifications.push(value); }, onError: value => { errors.push(value); } });
    try {
      await direct.request('_fixture/unread', {});
      await direct.request('_fixture/unread', { sessionId: 'other-session' });
      assert.deepEqual(notifications, [{ sessionId: 'acp-session', unread: 2 }]);
      assert.equal(errors.length, 1, 'another session cannot wake this binding');
      // A caller supplying its own connection must pass the same check.
      const initialized = { ...direct.initialized, _meta: { sudocode: {
        peerInput: { version: 3, textBytes: 'json', ackEncoding: 'scode-ack-v1' },
      } } };
      assert.throws(() => openScodeMailbox({ ...direct, initialized }, 'root-thread', 8192),
        /scode-ack-v2.*update scode/);
    } finally { await direct.close(); }
    // Older scode also speaks v3 and counts JSON bytes. It cannot bind an
    // ACK to a particular send when two messages render identically.
    for (const scenario of ['unbound-ack', 'wrong-ack']) {
      for (const resume of [true, false]) {
        const log = path.join(directory, scenario + '-' + resume + '.jsonl');
        await assert.rejects(async () => {
          const incompatible = await connectScode({ scodeArgv:[process.execPath, fixture, log, scenario],
            workspace:directory, ...(resume && {acpSessionId:'original'}), onPeerUnread() {} });
          await incompatible.close();
        }, /scode-ack-v2.*update scode/);
        assert.deepEqual(rows(log).map(row => [row.method, row.version, row.ackEncoding]),
          [['initialize', 3, 'scode-ack-v2']], 'incompatible producer cannot create or load a session');
      }
    }
    console.log('PASS refusing a v3 server without ordered receipt identity before session/new and session/load');
    const oldLog = path.join(directory, 'older.jsonl');
    await assert.rejects(connectScode({ scodeArgv: [process.execPath, fixture, oldLog, 'older'], workspace: directory,
      acpSessionId: 'acp-session', onPeerUnread() {} }), /requires peerInput version 3 and this scode answered version \d+; update scode/);
    assert.equal(rows(oldLog).filter(row => row.method === 'session/load').length, 0, 'refuse before loading a session on an older scode');
    const unmeasured = await connectScode({ scodeArgv: [process.execPath, fixture, path.join(directory, 'unmeasured.jsonl'), 'unmeasured'],
      workspace: directory, acpSessionId: 'acp-session', onPeerUnread() {} });
    try {
      assert.throws(() => openScodeMailbox(unmeasured, 'root-thread', 8192), /JSON-encoded size; update scode/,
        'a scode that bounds UTF-8 text could exceed the encoded budget, so no mailbox opens on it');
    } finally { await unmeasured.close(); }
    for (const [scenario, peers] of [['unscoped', []], ['different-peers', ['peer']]] as const) {
      const log = path.join(directory, scenario + '.jsonl');
      await assert.rejects(connectScode({ scodeArgv: [process.execPath, fixture, log, scenario], workspace: directory,
        acpSessionId: 'acp-session', peerInputPeers: peers, onPeerUnread() {} }), /confirm the requested peer allowlist/);
      assert.deepEqual(rows(log).map(row => row.method), ['initialize']);
    }

    const session = async (check: (client: Client) => Promise<void>) => {
      const transport = new StdioClientTransport({ command: process.execPath, args: [__filename, '--mcp-child', directory], stderr: 'pipe' });
      let stderr = ''; transport.stderr?.on('data', bytes => { stderr += String(bytes); });
      const client = new Client({ name: 'mailbox-process-client', version: '1' });
      try { await client.connect(transport); await check(client); }
      catch (error) { throw new Error(`${String(error)}\n${stderr}`); }
      finally { await client.close(); }
    };
    const call = (client: Client, input: object, threadId: string | undefined = 'root-thread') => client.callTool({
      name: 'scode_inbox', arguments: input as Record<string, unknown>, ...(threadId === undefined ? {} : { _meta: { threadId } }),
    });
    await session(async client => {
      assert.deepEqual((await client.listTools()).tools.map(tool => tool.name).sort(),
        ['scode_agent_list', 'scode_inbox', 'scode_send']);
      assert.equal((await call(client, {}, 'wrong-root')).isError, true);
      assert.equal((await client.callTool({ name: 'scode_inbox', arguments: {} })).isError, true);
      assert.equal((await call(client, { actor: 'injected' })).isError, true);
      assert.equal(rows(path.join(directory, 'acp.jsonl')).filter(row => row.method === 'offer-start').length, 0);
      const parallel = await Promise.all([call(client, {}), call(client, {})]);
      const offered = rows(path.join(directory, 'acp.jsonl')).filter(row => row.method.startsWith('offer-'));
      assert.deepEqual(offered.map(row => row.method), ['offer-start', 'offer-end', 'offer-start', 'offer-end']);
      assert.deepEqual(parallel[0].content, [{ type: 'text', text: offered[1].response.text }], 'MCP preserves exact UTF-8 presentation');
      assert.equal(offered[3].response.frames[0].redelivery, true);
      assert.equal(offered[0].params.maxBytes, mailboxTextBudget(8192));
      assert.equal(offered[0].params.ack, undefined, 'reading does not synthesize acknowledgements');
      assert.match(JSON.stringify(await call(client, { read: 'window' })), /fixture-next/);
      assert.equal((await call(client, { read: 'window', window: 1 })).isError, true);
      assert.match(JSON.stringify(await call(client, { read: 'window', window: 1, after: 'fixture-next' })), /fixture-window-ack/);
      const minimum = await call(client, { read: 'error' });
      const diagnostic = JSON.parse((minimum.content as any[])[0].text);
      assert.equal(minimum.isError, true); assert.equal(diagnostic.outcome, 'unknown');
      assert.deepEqual(diagnostic.rpcError, { code: -32602, data: { reason: 'max_bytes_too_small', minimum: 12345 } });
      assert.equal(diagnostic.automaticRetry, false);
      assert.equal((await call(client, { read: 'oversize' })).isError, true, 'oversize presentation is refused, never cut');
      assert.equal((await call(client, { read: 'escaped-oversize' })).isError, true,
        'text within maxBytes as UTF-8 but over it once JSON-encoded is refused');
      const full = await call(client, { read: 'full' });
      const fullText = (full.content as any[])[0].text;
      assert.equal(full.isError, undefined);
      assert.equal(Buffer.byteLength(JSON.stringify(fullText)) - 2, mailboxTextBudget(8192));
      assert.equal(Buffer.byteLength(JSON.stringify({ content: [{ type: 'text', text: fullText }] })), 8192,
        'escape-heavy text at the budget fills the encoded result exactly and passes MCP unchanged');
      await call(client, { ack: ['refuse'] });
    });

    // A read can fail *after* the ACK in the same request took effect.
    // Queue competing callers before settlement to check the wire boundary.
    const retiredId = 'conversation:0-100';
    const retiredError = {reason:'frame_acknowledged', phase:'present',
      commits:[{conversation:'conversation', from:0, to:100, status:'committed'}]};
    for (const scenario of ['retired', 'invalid-report', 'excess-report', 'wrong-code', 'wrong-phase', 'unexpected-target', 'oversize']) {
      const log = path.join(directory, `immediate-${scenario}.jsonl`);
      const wire = await connectScode({ scodeArgv: [process.execPath, fixture, log, scenario],
        workspace: directory, acpSessionId: 'acp-session', onPeerUnread() {} });
      const mailbox = openScodeMailbox(wire, 'root-thread', 8192);
      try {
        const ack = ['fixture-ack'];
        const read = scenario === 'oversize' ? scenario : retiredId;
        const blocked = scenario === 'retired' ? /read the current mailbox/i : /reopen the mailbox owner/i;
        await Promise.all([
          assert.rejects(mailbox.inbox({ack, ...(scenario === 'unexpected-target' ? {} : {read})}), (error:unknown) => {
            if (scenario === 'oversize') assert.match(String(error), /exceeded its requested budget/);
            else {
              assert.ok(error instanceof ScodeMailboxError);
              if (scenario === 'retired') assert.deepEqual(error.rpcError, {code:-32602, data:retiredError});
            }
            return true;
          }),
          assert.rejects(mailbox.inbox({ack}), blocked),
          assert.rejects(mailbox.inbox({read:retiredId}), blocked),
        ]);
        const calls = () => rows(log).filter(row => row.method === 'offer-start').map(row => row.params);
        assert.equal(calls().length, 1);
        if (scenario === 'retired') {
          const current = await mailbox.inspect();
          assert.equal(current.unread, 0);
          assert.deepEqual(current.frames, []);
          assert.equal(calls().length, 2);
          assert.equal(calls()[1].ack, undefined);
          assert.equal(calls()[1].read, undefined);
          assert.equal(await mailbox.acknowledged({conversation:'conversation', start:0, deliveryId:'delivery-one'}, retiredId), true);
        } else await assert.rejects(mailbox.inspect(), blocked);
        assert.equal(calls().filter(p => p.ack).length, 1);
      } finally { await mailbox.close(); await wire.close(); }
    }

    // A syntactically successful RPC can contradict its own refresh. Neither
    // the manual hook nor an automatic caller may release the pending input.
    for (const [scenario, expected] of [
      ['empty-range', /Invalid mailbox commit outcome/],
      ['duplicate-prefix', /Duplicate mailbox commit outcome/],
      ['extra-prefix', /Invalid mailbox inventory/],
      ['missing-head', /Invalid mailbox inventory/],
      ['missing-count', /Invalid mailbox inventory/],
      ['stale-head', /Overlapping ACP frame ranges/],
      ['stale-already', /Overlapping ACP frame ranges/],
      ['unsolicited', /Invalid mailbox inventory/],
      ['bounded-next', undefined],
      ['refused-head', undefined],
      ['unmatched', undefined],
    ] as const) {
      const log = path.join(directory, `refresh-${scenario}.jsonl`);
      const wire = await connectScode({scodeArgv:[process.execPath, fixture, log, scenario],
        workspace:directory, acpSessionId:'acp-session', onPeerUnread() {}});
      const results: unknown[] = [];
      const mailbox = openScodeMailbox(wire, 'root-thread', 8192, undefined, undefined, 'utf8', {
        beforeAck() {}, manualResult(result) { results.push(result); },
      });
      try {
        const token = scenario === 'refused-head' ? 'refuse' : scenario === 'unmatched' ? 'unknown' : 'fixture-ack';
        const ack = scenario === 'extra-prefix' ? [token, token] : [token];
        const first = scenario === 'unsolicited' ? mailbox.inspect()
          : scenario === 'stale-already' ? mailbox.commit(ack, () => true) : mailbox.inbox({ack});
        if (expected) {
          await assert.rejects(first, expected);
          if (scenario !== 'unsolicited') {
            await assert.rejects(mailbox.inspect(), /reopen the mailbox owner/i);
            await assert.rejects(mailbox.commit(ack, () => true), /reopen the mailbox owner/i);
          }
          assert.deepEqual(results, []);
        } else {
          await first;
          const commits = scenario === 'unmatched' ? [] : scenario === 'bounded-next' ? retiredError.commits
            : [{conversation:'conversation', from:0, to:100, status:'refused', reason:'lease_lost'}];
          assert.deepEqual(results, [{commits, unread:scenario === 'bounded-next' ? 2 : 1}]);
        }
        assert.equal(rows(log).filter(row => row.method === 'offer-start').length, 1);
      } finally { await mailbox.close(); await wire.close(); }
    }

    // Hold the original ACP response beyond its deadline, then settle that same
    // request. An independently issued read must never replay its ACK.
    const lateOffers = await Promise.allSettled((['read', 'ack', 'refused', 'invalid', 'closed',
      'commit-error', 'refresh-error', 'unrelated-error', 'retired', 'stale-head'] as const).map(async scenario => {
      const log = path.join(directory, `late-${scenario}.jsonl`);
      const wire = await connectScode({ scodeArgv: [process.execPath, fixture, log, 'hold-first-offer', scenario],
        workspace: directory, acpSessionId: 'acp-session', onPeerUnread() {} });
      const mailbox = openScodeMailbox(wire, 'root-thread', 8192);
      try {
        const expected = scenario === 'read' ? /read timed out/ : /ACK outcome unknown/;
        const ack = scenario === 'refused' ? ['refuse'] : ['fixture-ack'];
        const target = scenario === 'retired' ? retiredId
          : scenario === 'invalid' ? 'oversize' : scenario.endsWith('-error') ? scenario : undefined;
        const original = scenario === 'read' ? mailbox.inspect()
          : mailbox.inbox({ ack, ...(target && {read:target}) });
        await assert.rejects(original, expected);
        await assert.rejects(mailbox.inspect(), expected);
        assert.equal(rows(log).filter(row => row.method === 'offer-start').length, 1);
        if (scenario === 'closed') await mailbox.close();
        await wire.request('_fixture/release_offer', {});
        const deadline = performance.now() + 5000;
        while (!rows(log).some(row => row.method === 'offer-end')) {
          if (performance.now() >= deadline) throw new Error('The held offer did not finish');
          await pause(10);
        }
        // The ACP round trip orders the assertions after the original reply.
        await wire.request('_fixture/unread', {});
        assert.equal(rows(log).filter(row => row.method === 'offer-start').length, 1);
        if (scenario === 'invalid' || scenario === 'closed' || scenario === 'unrelated-error' || scenario === 'stale-head') {
          await assert.rejects(mailbox.inspect(), scenario === 'closed' ? /closed/ : expected);
          assert.equal(rows(log).filter(row => row.method === 'offer-start').length, 1);
        } else {
          if (scenario === 'retired') assert.deepEqual(rows(log).find(row => row.method === 'offer-end').error, retiredError);
          if (scenario === 'commit-error' || scenario === 'refresh-error' || scenario === 'retired') {
            // The original error can include a partial commit. Nothing
            // besides a new unfiltered read may leave the bridge first.
            await assert.rejects(mailbox.inbox({ack}), /read the current mailbox/i);
            await assert.rejects(mailbox.inbox({read:'window'}), /read the current mailbox/i);
          }
          if (scenario === 'commit-error') {
            // A malformed inventory must not allow a stale ACK to escape.
            await assert.rejects(mailbox.inspect(), /Invalid mailbox recovery inventory/);
            await assert.rejects(mailbox.inbox({ack}), /read the current mailbox/i);
          }
          const offer = await mailbox.inspect();
          const requests = rows(log).filter(row => row.method === 'offer-start');
          assert.equal(requests.length, scenario === 'commit-error' ? 3 : 2);
          for (const {params} of requests.slice(1)) {
            assert.equal(params.ack, undefined);
            assert.equal(params.read, undefined);
          }
          assert.equal(offer.frames.length, scenario === 'ack' || scenario === 'refresh-error' || scenario === 'retired' ? 0 : 1);
        }
      } finally { await mailbox.close(); await wire.close(); }
    }));
    for (const result of lateOffers) if (result.status === 'rejected') throw result.reason;
    console.log('ACK_PRESENTATION_RECOVERY_OK immediate=scan late=scan malformed=blocked replay=0');
    console.log('ACK_REFRESH_OK invalid=8 late-stale=blocked bounded=ok refused=ok unmatched=ok replay=0');

    // A lost ACP reply never causes an automatic replay; a timed-out live
    // transport is poisoned so a second call cannot overlap its unknown ACK.
    for (const failure of ['lost', 'timeout']) {
      const log = path.join(directory, `${failure}.jsonl`);
      const wire = await connectScode({ scodeArgv: [process.execPath, fixture, log], workspace: directory,
        acpSessionId: 'acp-session', onPeerUnread() {} });
      const mailbox = openScodeMailbox(wire, 'root-thread', 8192);
      try {
        await assert.rejects(mailbox.inbox({ read: failure, ack: ['fixture-ack'] }));
        await assert.rejects(mailbox.inbox({}));
        assert.equal(rows(log).filter(row => row.method === 'offer-start').length, 1);
      } finally { await mailbox.close(); await wire.close(); }
    }

    // A completed goal continuation can contain only tool calls. A later user
    // input within another turn can be absent from that turn's first item.
    paginated = true;
    turns = [{ id: 'continued', status: 'completed', items: [{ type: 'commandExecution' }] },
      { id: 'mixed', status: 'completed', items: [makeTurn('unused', 'scode-wake:fixture').items[0], makeTurn('unused', null).items[0]] },
      makeTurn('terminal', ordinaryInput), makeTurn('orphan', 'scode-wake:running', 'inProgress'), makeTurn('older', 'old-id')];
    const reader = await connectCodex(config);
    try {
      const start = calls.length;
      const selected = await readCodexMailboxSnapshot(reader, 'root-thread', () => new Set([ordinaryInput]));
      assert.equal(selected.epoch, 'mixed');
      assert.deepEqual([...selected.running], ['scode-wake:running']);
      assert.equal(selected.recoveryIdle, false, 'an older unfinished wake still blocks recovery');
      assert.deepEqual([...selected.finished], [ordinaryInput]);
      assert.ok(!calls.slice(start).some(row => row.params?.turnId === 'older'));
      const absent = await readCodexMailboxSnapshot(reader, 'root-thread', () => new Set(['absent']));
      assert.equal(absent.finished.size, 0);
      assert.ok(calls.slice(start).some(row => row.params?.turnId === 'older' && row.params.cursor === 'item-two'));
      invalidItemPage = true;
      await assert.rejects(readCodexMailboxSnapshot(reader, 'root-thread', () => new Set()), /requested turn/);
      invalidItemPage = false;
      const ordinary = makeTurn('ordinary', ordinaryInput, 'inProgress');
      const completed = makeTurn('human', null);
      const snapshot = () => readCodexMailboxSnapshot(reader, 'root-thread', () => new Set());
      status = 'idle'; queue = []; turns = [ordinary];
      assert.equal((await snapshot()).recoveryIdle, false, 'no completed human epoch');
      turns = [ordinary, completed];
      assert.equal((await snapshot()).recoveryIdle, false, 'newer unfinished input');
      turns = [completed, ordinary];
      const historical = await snapshot();
      assert.ok(historical.running.has(ordinaryInput) && !historical.finished.has(ordinaryInput));
      assert.equal(historical.recoveryIdle, true, 'older ordinary input is retained while the thread is idle');
      queue = [{ id: 'item', clientUserMessageId: queuedInput }];
      assert.equal((await snapshot()).recoveryIdle, false, 'nonempty queue');
      queue = []; status = 'active';
      assert.equal((await snapshot()).recoveryIdle, false, 'active native thread');
    } finally { await reader.close(); invalidItemPage = false; paginated = false; }
    queue = []; turns = []; const head = { conversation: 'c1', start: 10, deliveryId: 'head-one' };
    let owner = await startWake();
    await owner.request('set', { qualified: false, heads: [head] });
    assert.equal((await owner.request('evaluate')).state, 'native_unqualified'); assert.equal(nativeCalls().length, 0);
    await owner.request('set', { qualified: true, heads: [head] });
    loaded = false; assert.equal((await owner.request('evaluate')).state, 'waiting'); assert.equal(nativeCalls().length, 0);
    loaded = true; repeatCursor = true;
    assert.equal((await owner.request('evaluate')).state, 'blocked'); assert.equal(nativeCalls().length, 0);
    repeatCursor = false; status = 'systemError';
    assert.equal((await owner.request('evaluate')).state, 'blocked'); assert.equal(nativeCalls().length, 0);
    status = 'active';
    await owner.request('set', { qualified: true, heads: [head], text: '\u0001'.repeat(2000) });
    const tooLarge = await owner.request('evaluate');
    assert.equal(tooLarge.state, 'blocked'); assert.match(tooLarge.error, /exceeded its qualified budget/);
    assert.equal(nativeCalls().length, 0); assert.equal(rows(path.join(directory, 'wake.jsonl')).length, 0,
      'JSON escaping and provenance are bounded before reserving a submission; no token is cut');
    // Untagged legacy item views cannot attest automatic consumption.
    // A manual submission still needs every terminal inventory boundary.
    await owner.request('set', { qualified: true, heads: [head] });
    for (const method of ['thread/loaded/list', 'thread/queue/list', 'thread/turns/list']) {
      incomplete = method;
      const partial = await owner.request('evaluate');
      assert.equal(partial.state, 'blocked', method);
      assert.match(partial.error, /Missing native mailbox .* boundary/);
      assert.ok(partial.error.includes(method));
    }
    incomplete = undefined;
    const planned = 'scode-wake:actor-one:' + journalHash({conversation:head.conversation,start:head.start,epoch:'none'}) + ':1';
    queue = [{id:'unaccounted',clientUserMessageId:planned}];
    const collision = await owner.request('evaluate');
    assert.equal(collision.state, 'blocked');
    assert.match(collision.error, /next unreserved wake ID/);
    queue = [];
    turns = [makeTurn('unaccounted-running', planned, 'inProgress')];
    assert.match((await owner.request('evaluate')).error, /next unreserved wake ID/);
    assert.equal(nativeCalls().length, 0);
    assert.equal(rows(path.join(directory, 'wake.jsonl')).length, 0);
    turns = [];
    await owner.request('set', { qualified: true, heads: [head], text: 'stale-body', nextOffer: { heads: [], text: '' } });
    assert.equal((await owner.request('evaluate')).state, 'waiting');
    assert.equal(nativeCalls().length, 0); assert.equal(rows(path.join(directory, 'wake.jsonl')).length, 0,
      'a head retired during native observation consumes no submission');
    await owner.request('set', { qualified: true, heads: [head], text: 'stale-body', nextOffer: { heads: [head], text: deliveryText } });
    const foreign = {id:'other-writer',clientUserMessageId:'scode-wake:someone-else:' + 'a'.repeat(64) + ':1'};
    queue = [foreign];
    statusBeforeReply = () => owner.request('status');
    assert.equal((await owner.request('evaluate')).state, 'submitted', 'active thread uses its queue, never steering');
    assert.equal(statusBeforeReply, undefined);
    const firstId = nativeCalls()[0].params.clientUserMessageId;
    assert.equal(firstId, planned);
    assert.deepEqual(queue, [foreign, {id:'native-item-1',clientUserMessageId:firstId}],
      'a foreign wake cannot block our submission or be displaced by it');
    assert.equal((await owner.request('evaluate')).state, 'waiting', 'queue page two blocks duplicate wakes');
    const queued = await owner.request('status');
    assert.equal(queued.detail, 'Mailbox input queued in Codex');
    assert.equal(queued.clientId, firstId);
    assert.equal(queued.reservedAt, rows(path.join(directory, 'wake.jsonl'))[0].value.reservedAt);
    await owner.close(); owner = await startWake(); await owner.request('set', { qualified: true, heads: [head] });
    assert.equal((await owner.request('evaluate')).state, 'waiting'); assert.equal(nativeCalls().length, 1);
    assert.deepEqual(await owner.request('status'), queued);
    queue = []; turns = [makeTurn('wake-running', firstId, 'inProgress')];
    assert.equal((await owner.request('evaluate')).state, 'waiting'); assert.equal(nativeCalls().length, 1);
    assert.deepEqual(await owner.request('status'), { ...queued, detail:'Mailbox input in active turn' });
    turns = [makeTurn('wake-finished', firstId)]; status = 'idle'; loseReply = true;
    assert.equal((await owner.request('evaluate')).state, 'blocked'); assert.equal(nativeCalls().length, 2);
    assert.equal((await owner.request('status')).detail, undefined, 'lost response ends the in-flight observation');
    await owner.close(); owner = await startWake(); await owner.request('set', { qualified: true, heads: [head] });
    assert.equal((await owner.request('evaluate')).state, 'waiting', 'lost reply is reconciled from native queue after restart');
    const secondId = nativeCalls()[1].params.clientUserMessageId;
    queue = []; turns.unshift(makeTurn('wake-two', secondId));
    assert.equal((await owner.request('evaluate')).state, 'submitted'); const thirdId = nativeCalls()[2].params.clientUserMessageId;
    queue = []; turns.unshift(makeTurn('wake-three', thirdId));
    assert.equal((await owner.request('evaluate')).state, 'delivery_exhausted'); assert.equal(nativeCalls().length, 3);
    await owner.close(); owner = await startWake(); await owner.request('set', { qualified: true, heads: [head] });
    assert.equal((await owner.request('evaluate')).state, 'delivery_exhausted'); assert.equal(nativeCalls().length, 3);
    const exhausted = await owner.request('status');
    assert.equal(exhausted.clientId, thirdId);
    assert.equal(exhausted.reservedAt, rows(path.join(directory, 'wake.jsonl'))[2].value.reservedAt);
    assert.match(exhausted.detail, /new non-wake turn/);
    turns.unshift(makeTurn('fresh-human-turn', null));
    assert.equal((await owner.request('evaluate')).state, 'submitted'); assert.equal(nativeCalls().length, 4);
    const fourthId = nativeCalls()[3].params.clientUserMessageId;
    assert.notEqual(fourthId, firstId); assert.ok(fourthId.endsWith(':1'), 'a new native non-wake epoch opens one new key');
    queue = []; turns.unshift(makeTurn('wake-four', fourthId));
    // Official paginated history can retain an ordinary inProgress input even
    // after a newer human turn completed and the thread returned to idle.
    paginated = true;
    turns.push(makeTurn('historical-input', ordinaryInput, 'inProgress'));
    turns.push(makeTurn('historical-foreign', foreign.clientUserMessageId, 'inProgress'));
    await owner.request('set', { qualified: true, heads: [{ ...head, start: 100, deliveryId: 'head-two' }] });
    loseRequest = true;
    assert.equal((await owner.request('evaluate')).state, 'submitted'); assert.equal(nativeCalls().length, 5);
    const unresolvedAt = performance.now();
    assert.equal((await owner.request('evaluate')).state, 'waiting');
    await pause(60500);
    await owner.request('evaluate');
    assert.ok(performance.now() - unresolvedAt >= 60000, 'use the real policy delay, not a fake clock');
    assert.equal(nativeCalls().length, 6, 'unresolved submission spends the next number after 60 s idle');
    assert.notEqual(nativeCalls()[5].params.clientUserMessageId, nativeCalls()[4].params.clientUserMessageId);
    assert.ok(nativeCalls()[5].params.clientUserMessageId.endsWith(':2'));
    console.log('PASS Codex wake ownership: three incomplete inventories and two ID collisions refused, foreign queue and stale turn do not block delivery or recovery');
    await owner.request('set', { qualified: false, heads: [head] });
    assert.equal((await owner.request('evaluate')).state, 'native_unqualified'); assert.equal(nativeCalls().length, 6);
    await owner.close();
    assert.ok(calls.every(row => !['turn/start', 'turn/steer', 'thread/queue/start', 'thread/start', 'thread/resume'].includes(row.method)));
    assert.equal(new Set(nativeCalls().map(row => row.params.clientUserMessageId)).size, nativeCalls().length);
    assert.ok(!fs.readFileSync(path.join(directory, 'wake.jsonl'), 'utf8').includes('fresh-token'),
      'submission journal persists identity and budget, not peer presentation');
    assert.equal(nativeFailure, undefined);
    fs.appendFileSync(path.join(directory, 'wake.jsonl'), '{torn');
    await assert.rejects(startWake(), /incomplete tail/);
    assert.equal(nativeCalls().length, 6, 'a damaged log cannot reuse a previously sent number');
    console.log('CODEX_WAKE_TIMELINE_OK inflight=waiting queued=1 running=1 exhausted=3 reopened=1');
    console.log('PASS mailbox process boundaries: exact v3 ACP/MCP, strict host selection, serialized opaque ACKs/windows, typed errors, response loss, paged native reconciliation, persisted three-slot wake cap, actual 60 s delay. Native/model qualification remains separate.');
  } finally {
    for (const child of children) if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
    await Promise.allSettled([...children].filter(child => child.exitCode === null && child.signalCode === null).map(child => once(child, 'exit')));
    for (const socket of nativeServer.clients) socket.terminate();
    await new Promise<void>((resolve, reject) => nativeServer.close(error => error ? reject(error) : resolve()));
    assert.equal(path.dirname(directory), path.resolve(os.tmpdir())); assert.ok(path.basename(directory).startsWith('scode-mailbox-process-'));
    fs.rmSync(directory, { recursive: true, force: true });
  }
}

const run = process.argv[2] === '--mcp-child' ? mcpChild(process.argv[3])
  : process.argv[2] === '--wake-child' ? wakeChild(process.argv[3]) : main();
void run.catch(error => { console.error(error); process.exitCode = 1;
  // Startup refusal has no active controller; end the fixture process so its
  // parent can record failure and join it, instead of masking a refused log.
  if (process.argv[2] === '--wake-child') process.exit(1);
});
