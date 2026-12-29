import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { createConnection, createServer } from 'node:net';
import { WebSocketServer } from 'ws';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import type { CodexMailboxAdmission } from '../src/index';
import { checkStoredDelivery } from './codexMailboxConsumption';
import { MAILBOX_DELIVERY_PROVENANCE } from '../src/mailboxPresentation';
import { mailboxSubmissionTextBudget } from '../src/codexMailboxWake';

const sdk = path.resolve(__dirname, '../..');
const threadId = '33333333-3333-3333-3333-333333333333';
const otherThread = '77777777-7777-4777-8777-777777777777';
const { BRIDGE_STATUS_URI, readCodexOwnerStatus, CodexMailboxPresentation, connectCodex, connectCodexAutojoin, runCodexMcp, runCodexMcpOwner, shutdownCommand } = require(path.join(sdk, 'dist/index.cjs')) as typeof import('../src/index');
const rows = (file: string): any[] => fs.existsSync(file) ? fs.readFileSync(file, 'utf8').split('\n').filter(Boolean).map(row => JSON.parse(row)) : [];
const hash = (file: string) => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const pause = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

async function enroll(directory: string) {
  const claim = JSON.parse(fs.readFileSync(0, 'utf8'));
  fs.appendFileSync(path.join(directory, 'enrollment.jsonl'), JSON.stringify(claim) + '\n');
  const configFile = path.join(directory, 'profile.json');
  fs.writeFileSync(configFile, JSON.stringify({ scodeArgv: [process.execPath,
    path.join(sdk, 'test/fixtures/scode-direct-a2a-agent.mjs'), 'mailbox'], workspace: claim.workspace,
    acpSessionId: 'acp-session', closeTimeoutMs: 900,
    env: { SCODE_DIRECT_FIXTURE_ACTOR: claim.actor, HYDRA_DIRECT_FIXTURE_JOURNAL: path.join(directory, 'acp.jsonl') },
  }), { flag: 'wx', mode: 0o600 });
  process.stdout.write(JSON.stringify({ actor: claim.actor, configFile }) + '\n');
}

async function main() {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'scode-mailbox-owner-'));
  fs.chmodSync(directory, 0o700);
  const stateDirectory = path.join(directory, 'state'), wakeJournal = path.join(stateDirectory, `${threadId}.callback.jsonl.wake.jsonl`);
  fs.writeFileSync(path.join(directory, 'qualified'), 'no', { mode: 0o600 });
  const earlierInput = '11111111-1111-1111-1111-111111111111', unboundThread = '55555555-5555-5555-5555-555555555555';
  const endpoint = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await once(endpoint, 'listening');
  const address = endpoint.address(); assert.ok(address && typeof address !== 'string');
  const env: NodeJS.ProcessEnv = { ...process.env, SCODE_NATIVE_ENV_SENTINEL: 'owned-proxy' }; delete env.CODEX_THREAD_ID;
  const native = { codexArgv: [process.execPath, path.join(sdk, 'test/fixtures/codex-stdio-proxy.mjs'), String(address.port), 'normal'],
    socket: 'fixture-native.sock', env: env as Record<string, string>, closeTimeoutMs: 900 };
  let loaded = true, otherLoaded = false, failure: unknown;
  let history: ((method: string, params: any) => unknown) | undefined;
  const presentation = new CodexMailboxPresentation();
  let selectedClient: Client | undefined;
  const calls: any[] = [], queue: any[] = [];
  // Retain all submissions for restart and duplicate checks. The native
  // queue lists only entries it has yet to present.
  let presented = 0;
  let recoveryQueue: 'page-two' | 'missing-end' | 'foreign' | undefined;
  endpoint.on('connection', socket => socket.on('message', bytes => {
    try {
      const call = JSON.parse(bytes.toString()); calls.push(call);
      if (call.id === undefined) return;
      let result: unknown;
      if (call.method === 'initialize') result = { userAgent: 'unqualified-fixture' };
      else if (history) {
        result = history(call.method, call.params);
        if (result === undefined) { socket.terminate(); return; }
      }
      else if (call.method === 'mcpServerStatus/list') {
        assert.equal(call.params.serverName, 'nexus_scode');
        assert.equal(call.params.detail, 'full');
        assert.ok(selectedClient);
        result = { nextCursor: null, data: [{ name: 'nexus_scode', runtimeStatus: 'connected',
          serverInfo: selectedClient.getServerVersion(), serverCapabilities: selectedClient.getServerCapabilities(),
          tools: { scode_inbox: {} } }] };
      }
      else if (call.method === 'thread/loaded/list') result = { data: [...(loaded ? [threadId] : []), ...(otherLoaded ? [otherThread] : [])], nextCursor: null };
      else if (call.method === 'thread/read') result = { thread: { id: call.params.threadId, cwd: directory,
        status: { type: recoveryQueue ? 'active' : 'idle' }, parentThreadId: null, threadSource: 'user', ephemeral: false, canAcceptDirectInput: true, turns: [] } };
      else if (call.method === 'thread/turns/list') result = call.params.cursor ? { data: [{ id: 'old-native-turn', status: 'completed',
        items: [{ type: 'userMessage', clientId: earlierInput }] }], nextCursor: null } : { data: [], nextCursor: 'page-two' };
      else if (call.method === 'thread/queue/list' && recoveryQueue) {
        const foreign = [{id:'human',clientUserMessageId:'human-input'},
          {id:'unbound',clientUserMessageId:'scode-wake:other:unbound:1'}];
        result = call.params.cursor ? {data:queue.slice(presented),nextCursor:null}
          : recoveryQueue === 'missing-end' ? {data:foreign}
          : {data:foreign,nextCursor:recoveryQueue === 'page-two' ? 'queued-wake' : null};
      }
      else if (call.method === 'thread/queue/list') result = { data: queue.slice(presented), nextCursor: null };
      else if (call.method === 'thread/queue/add') {
        assert.equal(rows(wakeJournal).at(-1).value.clientId, call.params.clientUserMessageId);
        const presentation = rows(path.join(directory, 'acp.jsonl')).filter(row => row.method === 'peer_offer_result').at(-1).response.text;
        assert.equal(call.params.input[0].text, MAILBOX_DELIVERY_PROVENANCE + '\n' + presentation);
        assert.ok(Buffer.byteLength(JSON.stringify(call.params)) <= 4096, 'independent submission budget includes provenance');
        queue.push({ id: 'queue-item-' + queue.length, clientUserMessageId: call.params.clientUserMessageId });
        result = { queuedSubmission: queue.at(-1) };
      } else throw new Error(`Unexpected native method ${call.method}`);
      socket.send(JSON.stringify({ jsonrpc: '2.0', id: call.id, result }));
    } catch (error) { failure = error; socket.terminate(); }
  }));
  let client: Client | undefined;
  let owner: Promise<void> | undefined;
  const audit = path.join(directory, 'audit.jsonl');
  const runtime = path.join(directory, 'mcp.json');
  const reservation = createServer(); reservation.listen(0, '127.0.0.1'); await once(reservation, 'listening');
  const ownerAddress = reservation.address(); assert.ok(ownerAddress && typeof ownerAddress !== 'string');
  await new Promise<void>(resolve => reservation.close(() => resolve()));
  fs.writeFileSync(runtime, JSON.stringify({ version: 1, mode: 'codex-autojoin', native, stateDirectory, auditLog: audit,
    peers: ['peer','conversation'], peerInputVersion: 3, enrollmentArgv: [process.execPath, __filename, '--enroll', directory],
    endpoint: { port: ownerAddress.port, token: '12'.repeat(32) } }), { mode: 0o600 });
  const profile = {token: '12'.repeat(32), sha256: hash(runtime)};
  const dial = (header: object) => {
    const socket = createConnection(ownerAddress.port, '127.0.0.1');
    socket.write(JSON.stringify(header) + '\n');
    return socket;
  };
  const refused = async (header: object) => {
    const socket = dial(header);
    try {
      const bytes: Buffer[] = [];
      socket.on('data', part => bytes.push(part));
      await once(socket, 'close', {signal: AbortSignal.timeout(3000)});
      assert.equal(Buffer.concat(bytes).length, 0, 'Invalid handshakes must not receive a welcome');
    } finally { socket.destroy(); }
  };
  const attach = async (registrationId?: string) => {
    const transport = new StdioClientTransport({ command: process.execPath, stderr: 'inherit',
      args: [path.join(sdk, 'dist/server.cjs'), '--codex', '--config', runtime,
        ...(registrationId ? ['--registration-id', registrationId] : [])] });
    const attached = new Client({ name: 'mailbox-owner-client', version: '1' });
    try {
      await attached.connect(transport);
      assert.equal(attached.getServerVersion()?.description, registrationId ? 'SCode registration ' + registrationId : undefined);
      return attached;
    } catch (error) { await attached.close(); throw error; }
  };
  const open = async (existingBinding?: CodexMailboxAdmission['existingBinding'], registrationId?: string) => {
    const offset = rows(audit).length;
    // Only this private fixture supplies an artificial qualification verdict.
    owner = runCodexMcpOwner(runtime, { encodedResultBytes: 8192, encodedSubmissionBytes: 4096, existingBinding,
      qualified: async (_, id) => id === threadId && fs.readFileSync(path.join(directory, 'qualified'), 'utf8') === 'yes' }, presentation);
    const deadline = performance.now() + 5000;
    while (!rows(audit).slice(offset).some(row => row.phase === 'native_inventory')) {
      if (performance.now() >= deadline) throw new Error('Elected owner did not finish its initial inventory');
      await Promise.race([pause(20), owner.then(() => { throw new Error('Elected owner exited during startup'); })]);
    }
    client = await attach(registrationId);
    assert.deepEqual((await client.listTools()).tools.map(tool => tool.name).sort(),
      ['scode_agent_list', 'scode_inbox', 'scode_send']);
    assert.equal(client.getServerCapabilities()?.resources, undefined);
    assert.equal((await client.callTool({name:'scode_status', arguments:{}, _meta:{threadId}})).isError, true);
    await assert.rejects(client.readResource({uri: BRIDGE_STATUS_URI, _meta:{threadId, role: 'observer'}}),
      /not support|[Mm]ethod not found|[Uu]nknown method|[Nn]ot implemented/);
  };
  const close = async () => {
    try { await client?.close(); } finally {
      client = undefined;
      if (owner) { await shutdownCommand(); await owner; owner = undefined; }
    }
  };
  const call = (name: string, args: object = {}, selectedThread = threadId) => client!.callTool({ name,
    arguments: args as Record<string, unknown>, _meta: { threadId: selectedThread } });
  const status = async () => (await readCodexOwnerStatus(runtime)).agents;
  const offers = () => rows(path.join(directory, 'acp.jsonl')).filter(row => row.method === 'peer_offer');
  const waitQueue = async (size: number) => {
    const deadline = performance.now() + 5000;
    while (queue.length < size && performance.now() < deadline) await pause(20);
    assert.equal(queue.length, size);
  };
  try {
    await assert.rejects(runCodexMcp(runtime, __filename, 'broken'), /Invalid MCP registration ID/);
    await open();
    // A legacy client sends its credentials at the top level. It cannot
    // display the new recovery text, so only a matching profile earns a
    // diagnostic in the owner's private audit. All receive zero bytes.
    const incompatible = () => rows(audit).filter(row => row.phase === 'incompatible_client');
    await refused({token: '00'.repeat(32), configSha256: profile.sha256});
    await refused({token: profile.token, configSha256: '00'.repeat(32)});
    assert.equal(incompatible().length, 0);
    await refused({token: profile.token, configSha256: profile.sha256});
    assert.equal(incompatible().length, 1);
    const [legacy] = incompatible();
    assert.equal(legacy.reason, 'legacy_handshake');
    assert.match(legacy.recovery, /same package and configuration.*scode a2a update/);
    for (const value of Object.values(profile)) assert.ok(!JSON.stringify(legacy).includes(value));
    await refused({profile});
    await refused({profile, role: 'unknown'});
    await refused({profile, role: 'observer', registrationId: randomUUID()});
    await refused({profile: {...profile, token: '00'.repeat(32)}, role: 'observer'});
    await refused({profile: {...profile, sha256: '00'.repeat(32)}, role: 'observer'});
    assert.equal(incompatible().length, 1, 'malformed or unauthenticated clients are not labelled as a legacy client');
    assert.equal((await status()).length, 1, 'the native fixture supplies one valid loaded root');
    assert.equal((await status())[0].state, 'native_unqualified');
    assert.equal((await call('scode_inbox')).isError, true);
    assert.equal(rows(path.join(directory, 'enrollment.jsonl')).length, 0);
    assert.equal(rows(path.join(directory, 'acp.jsonl')).length, 0, 'unqualified native starts no receiver');
    fs.writeFileSync(path.join(directory, 'qualified'), 'yes');
    await pause(5100);
    assert.equal((await call('scode_agent_list')).isError, false);
    await waitQueue(1);
    assert.equal(rows(path.join(directory, 'enrollment.jsonl')).length, 1);
    assert.equal(rows(path.join(directory, 'acp.jsonl')).find(row => row.method === 'initialize').peerOwned, 3);
    assert.deepEqual(rows(path.join(directory, 'acp.jsonl')).find(row => row.method === 'initialize').peers, ['conversation','peer']);
    const firstSlot = rows(wakeJournal)[0].value.key;
    assert.deepEqual([firstSlot.conversation, firstSlot.start, firstSlot.epoch], ['conversation', 0, 'old-native-turn'],
      'the wake budget is keyed by the offered head and the native epoch from history page two');
    const { actor } = rows(path.join(directory, 'enrollment.jsonl'))[0];
    assert.equal(offers()[0].params.maxBytes, mailboxSubmissionTextBudget(actor, threadId, 4096),
      'the queue bound less its provenance and identity is the whole encoded text budget');
    assert.equal((await call('scode_inbox', {}, '44444444-4444-4444-4444-444444444444')).isError, true);
    // Recovery must not hand a queued manual offer to the preceding turn.
    // Include an unrelated native request and another agent's lookalike ID.
    const logged = hash(wakeJournal), ackCount = () => offers().filter(row => row.params.ack).length;
    recoveryQueue = 'page-two';
    const queuedRead = await call('scode_inbox');
    assert.equal(queuedRead.isError, true);
    assert.match(JSON.stringify(queuedRead.content), /mailbox_input_queued/);
    assert.doesNotMatch(JSON.stringify(queuedRead.content), /Peer body|fixture-ack/);
    assert.equal((await call('scode_inbox', {ack:['fixture-ack']})).isError, true);
    assert.equal(ackCount(), 0, 'no early ACK reaches scode');
    recoveryQueue = 'missing-end';
    const partial = await call('scode_inbox');
    assert.equal(partial.isError, true);
    assert.match(JSON.stringify(partial.content), /queue boundary/);
    assert.equal(hash(wakeJournal), logged);
    recoveryQueue = 'foreign';
    assert.match(JSON.stringify((await call('scode_inbox')).content), /Peer body/);
    recoveryQueue = undefined;
    console.log('PASS active manual recovery: page-two owner only, no ACK, incomplete inventory held, foreign input unaffected');
    const idleOffers = offers().length;
    for (const args of [{}, {ack:['fixture-ack']}]) {
      const held = await call('scode_inbox', args);
      assert.equal(held.isError, true);
      assert.match(JSON.stringify(held.content), /mailbox_input_queued/);
    }
    assert.equal(offers().length, idleOffers, 'no manual ACP read or ACK while this idle thread has the input queued');
    assert.equal(hash(wakeJournal), logged);
    assert.equal(queue.length, 1);
    presented = 1;
    const peer = await call('scode_inbox');
    assert.deepEqual(peer.content, [{ type: 'text', text: 'Peer body 🧪\n⟦ack fixture-ack⟧' }]);
    await call('scode_inbox', { ack: ['fixture-ack'] });
    const deadline = performance.now() + 5000;
    while ((await status())[0].mailbox?.state !== 'idle' && performance.now() < deadline) await pause(20);
    assert.equal((await status())[0].mailbox?.state, 'idle');
    assert.equal(queue.length, 1, 'dequeue, manual read and ACK cannot spend another wake slot');
    fs.writeFileSync(path.join(directory, 'qualified'), 'no');
    const before = offers().length;
    assert.equal((await call('scode_inbox', { ack: ['fixture-ack'] })).isError, true);
    assert.equal((await status())[0].state, 'native_unqualified');
    assert.equal(offers().length, before, 'changed native/settings refuse before ACK reaches scode');
    await close();
    fs.writeFileSync(path.join(directory, 'qualified'), 'yes');
    const originalBindingFile = path.join(stateDirectory, threadId + '.json');
    const ready = JSON.parse(fs.readFileSync(originalBindingFile, 'utf8'));
    const originalBindingHash = hash(originalBindingFile);
    const existingBinding = {threadId, actor: ready.actor, acpSessionId: ready.acp.sessionId};
    const otherFile = path.join(stateDirectory, otherThread + '.json');
    fs.writeFileSync(otherFile, JSON.stringify({ version: 2, origin: 'enrollment', operationId: randomUUID(),
      threadId: otherThread, actor: 'unrelated-agent', workspace: directory, canonicalWorkspace: ready.canonicalWorkspace,
      state: 'provisioning' }), {flag: 'wx', mode: 0o600});
    const otherHash = hash(otherFile);
    otherLoaded = true;
    for (const mismatch of [{ actor: 'different' }, { acpSessionId: 'different' }, { threadId: unboundThread },
      { threadId: otherThread, actor: 'unrelated-agent' }]) {
      await assert.rejects(connectCodexAutojoin({ native, stateDirectory, peers: [], peerPolicy: 'node-namespace',
        mailbox: { encodedResultBytes: 4096, encodedSubmissionBytes: 4096, existingBinding: { ...existingBinding, ...mismatch },
          qualified: async () => true }, async resolveAgent() { throw new Error('Unexpected enrollment'); } }),
      /original ready thread, actor and ACP session/);
    }
    const registrationId = randomUUID();
    const savedProfile = JSON.parse(fs.readFileSync(ready.configFile, 'utf8'));
    // Make the persisted executable an unavailable old version. The same
    // ready profile must still load its original SID through the chosen child.
    savedProfile.scodeArgv[0] = path.join(directory, 'retired-scode');
    fs.writeFileSync(ready.configFile, JSON.stringify(savedProfile));
    const scodeUpgrade = { executable: process.execPath, executableSha256: hash(process.execPath),
      profileSha256: hash(ready.configFile) };
    const countBeforeSelection = rows(path.join(directory, 'acp.jsonl')).length;
    for (const [changes, reason] of [
      [{ executableSha256: '0'.repeat(64) }, /executable digest changed/],
      [{ profileSha256: '0'.repeat(64) }, /ACP profile differs/],
    ] as const) {
      await open({ ...existingBinding, scodeUpgrade: { ...scodeUpgrade, ...changes } });
      assert.match((await status())[0].error ?? '', reason);
      assert.equal((await call('scode_inbox')).isError, true);
      assert.equal(rows(path.join(directory, 'acp.jsonl')).length, countBeforeSelection);
      await close();
    }
    await open({ ...existingBinding, scodeUpgrade }, registrationId);
    assert.equal((await status())[0].receiver?.sessionId, existingBinding.acpSessionId);
    assert.equal(hash(ready.configFile), scodeUpgrade.profileSha256, 'Scoped launch preserves the on-disk executable and options');
    const otherClient = await attach(randomUUID());
    try {
      assert.notEqual(otherClient.getServerVersion()?.description, client!.getServerVersion()?.description);
      assert.equal(client!.getServerVersion()?.description, 'SCode registration ' + registrationId);
    } finally { await otherClient.close(); }
    const replacement = await attach(registrationId);
    const reader = await connectCodex(native);
    try {
      selectedClient = client;
      await assert.rejects(presentation.prepare(reader, otherThread, registrationId, 4096), /no matching live/);
      const first = await presentation.prepare(reader, threadId, registrationId, 4096);
      selectedClient = replacement;
      assert.equal((await call('scode_inbox', {read: first.read})).isError, true);
      presentation.cancel(first.read);
      const second = await presentation.prepare(reader, threadId, registrationId, 4096);
      assert.notEqual(second.connectionId, first.connectionId);
      assert.equal((await call('scode_inbox', {read: second.read})).isError, true);
      const readOnce = () => replacement.callTool({name: 'scode_inbox', arguments: {read: second.read}, _meta: {threadId}});
      const replies = await Promise.all([readOnce(), readOnce()]);
      assert.equal(replies.filter(reply => reply.isError).length, 1);
      assert.deepEqual(replies.find(reply => !reply.isError)?.content, [{type: 'text', text: second.expectedText}]);
    } finally {
      await reader.close();
      await replacement.close();
      selectedClient = undefined;
    }
    assert.equal((await call('scode_inbox')).isError, undefined);
    assert.equal(rows(path.join(directory, 'enrollment.jsonl')).length, 1, 'ready binding retains actor, operation and ACP session');
    assert.equal(queue.length, 1, 'restart reconciles the existing native wake');
    loaded = false;
    assert.equal((await call('scode_inbox')).isError, true);
    assert.deepEqual(await status(), []);
    assert.equal((await call('scode_inbox', {}, otherThread)).isError, true);
    assert.equal(hash(otherFile), otherHash, 'Another loaded root retains its original in-flight enrollment record');
    assert.equal(hash(originalBindingFile), originalBindingHash, 'Adoption kept the original actor, operation and session');
    assert.ok(!calls.some(call => call.method === 'thread/read' && call.params.threadId === otherThread));
    assert.equal(failure, undefined);
    assert.ok(!calls.some(call => ['thread/queue/start', 'turn/start', 'turn/steer'].includes(call.method)));
    // Keep one authenticated observer open when the last frontend closes.
    // The regular five-second retirement must still complete and drain it.
    otherLoaded = false;
    const observer = dial({profile, role: 'observer'});
    const timeout = AbortSignal.timeout(10000);
    try {
      const [welcome] = await once(observer, 'data', {signal: timeout});
      assert.deepEqual(JSON.parse(welcome.toString()), {ready: true, role: 'observer'});
      const drained = once(observer, 'close', {signal: timeout});
      await client!.close();
      client = undefined;
      assert.deepEqual(await status(), []);
      await drained;
      await owner;
      owner = undefined;
      const lastStop = rows(audit).filter(row => row.phase === 'stopped').at(-1);
      assert.equal(lastStop?.reason, 'no_qualified_native_roots');
    } finally { observer.destroy(); }
    // A fresh host profile must not expose manual reads, including calls
    // naming the registered thread. Exercise the real owner and relay.
    const isolated = path.join(directory, 'host-profile');
    fs.mkdirSync(isolated, {mode:0o700});
    const original = JSON.parse(fs.readFileSync(runtime, 'utf8'));
    const fresh = {...original, version:2, stateDirectory:path.join(isolated,'state'),
      enrollmentArgv:[process.execPath, __filename, '--enroll', isolated]};
    fs.writeFileSync(runtime, JSON.stringify(fresh));
    await assert.rejects(runCodexMcpOwner(runtime, {encodedResultBytes:8192, encodedSubmissionBytes:4096,
      qualified:async () => true}, presentation), /requires a recovery profile/);
    const cursor = rows(audit).length, adds = calls.filter(c => c.method === 'thread/queue/add').length;
    loaded = true;
    queue.length = 0;
    owner = runCodexMcpOwner(runtime);
    const until = performance.now() + 9000;
    while (!rows(audit).slice(cursor).some(row => row.phase === 'native_inventory')) {
      assert.ok(performance.now() < until, 'fresh profile startup');
      await Promise.race([pause(20),owner.then(() => {throw new Error('owner stopped');})]);
    }
    client = await attach();
    assert.deepEqual((await client.listTools()).tools.map(t=>t.name).sort(), ['scode_agent_list','scode_send']);
    while ((await status())[0]?.mailbox?.state !== 'blocked') {
      assert.ok(performance.now() < until, JSON.stringify(await status()));
      await pause(20);
    }
    assert.match((await status())[0].mailbox!.error!,/mailbox_recovery_required/);
    const requests = () => rows(path.join(isolated,'acp.jsonl')).filter(row => row.method === 'peer_offer');
    const initial = requests().length;
    assert.ok(initial > 0);
    assert.equal((await call('scode_inbox', {ack:['fixture-ack']})).isError, true);
    assert.equal(requests().length, initial);
    assert.ok(requests().every(row => !row.params.ack?.length));
    assert.equal(calls.filter(c => c.method === 'thread/queue/add').length, adds);
    assert.equal(rows(path.join(fresh.stateDirectory, path.basename(wakeJournal))).length, 0);
    await close();
    loaded = false;
    console.log('PASS Codex two tools: unprovable input kept unread without queue, slot, tool or ACK');
    await checkStoredDelivery(directory, native, handle => { history = handle; });
    assert.equal(failure, undefined);
    console.log('PASS composed v3 owner/MCP process: separate authenticated observer, passive retirement, admission before enrollment/ACP, verified identity, persisted wake, revoked qualification, ready-binding restart, unload cleanup. Fixture admission is not native qualification.');
  } finally {
    await close();
    for (const socket of endpoint.clients) socket.terminate();
    await new Promise<void>((resolve, reject) => endpoint.close(error => error ? reject(error) : resolve()));
    assert.equal(path.dirname(directory), path.resolve(os.tmpdir())); assert.ok(path.basename(directory).startsWith('scode-mailbox-owner-'));
    fs.rmSync(directory, { recursive: true, force: true });
  }
}

void (process.argv[2] === '--enroll' ? enroll(process.argv[3]) : main()).catch(error => { console.error(error); process.exitCode = 1; });
