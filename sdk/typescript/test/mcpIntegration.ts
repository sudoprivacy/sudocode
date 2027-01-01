import { randomUUID } from 'node:crypto';
import { spawn } from 'node:child_process';
import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { MAILBOX_DELIVERY_PROVENANCE, MAILBOX_HOST_RECEIPT } from '../src/mailboxPresentation';
import { beforeClaudeSubmission, claudeStoredInputs, claudeSubmission } from '../src/claudeTranscript';
import { journalHash } from '../src/codexJournal';
const root = path.resolve(__dirname, '../..');
const { BRIDGE_STATUS_URI, readBridgeStatus, connectScode, verifyScodeNodeIdentity, listScodeAgents, sendScodeMessage, scodeNativeA2aAudit } = require(path.join(root, 'dist/index.cjs')) as typeof import('../src/index');
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'scode-acp-mcp-'));
const fixture = path.join(root, 'test/fixtures/scode-direct-a2a-agent.mjs');
const journal = (file: string) => fs.existsSync(file)
  ? fs.readFileSync(file, 'utf8').trim().split('\n').filter(Boolean).map(line => JSON.parse(line) as Record<string, unknown>) : [];

async function ready(client: Client): Promise<void> {
  const deadline = Date.now() + 12000;
  while (Date.now() < deadline) {
    if ((await readBridgeStatus(client)).closed === false) return;
    await new Promise(resolve => setTimeout(resolve, 30));
  }
  throw new Error('Original ACP session did not become ready');
}

const ordinary = {to:'peer', message:'exact text', summary:'preview'};
const invalidSendFields = [
  {delivery:null}, {delivery:{queue:null}}, {delivery:'interrupt'},
  {to:'*', summary:'  '}, {summary:'\t'}, {summary:null}, {message:''},
  {sender:'someone-else'}, {context:'task'}, {kind:'shutdown_request'},
];

async function checkMcp(scenario: string): Promise<void> {
  const config = path.join(directory, `${scenario}.json`);
  const log = path.join(directory, `${scenario}-fixture.jsonl`);
  const auditLog = path.join(directory, `${scenario}-audit.jsonl`);
  if (scenario === 'loss') fs.writeFileSync(`${log}.revision`, 'abc123def');
  fs.writeFileSync(config, JSON.stringify({ version: 1, scodeArgv: [process.execPath, fixture, scenario],
    workspace: directory, acpSessionId: 'same-native-session', auditLog, closeTimeoutMs: 200,
    env: { HYDRA_DIRECT_FIXTURE_JOURNAL: log },
  }), { mode: 0o600 });
  const transport = new StdioClientTransport({ command: process.execPath,
    args: process.argv[2] ? [process.argv[2], '--config', config]
      : scenario === 'packaged'
        ? [path.join(root, 'test/fixtures/scode-mcp-bundle.cjs'), path.join(root, 'dist/index.cjs'), config]
        : [path.join(root, 'dist/server.cjs'), '--config', config],
    env: { ...process.env, NODE_PATH: '' } as Record<string, string>, stderr: 'pipe',
  });
  let stderr = '';
  transport.stderr?.on('data', bytes => { stderr += String(bytes); });
  const client = new Client({ name: 'direct-smoke', version: '1' });
  try {
    await client.connect(transport, { timeout: 5000 });
    const published = (await client.listTools()).tools;
    const tools = published.map(tool => tool.name).sort();
    assert.deepEqual(tools, ['scode_agent_list', 'scode_send']);
    const sendSchema = published.find(tool => tool.name === 'scode_send')!.inputSchema;
    assert.deepEqual([...(sendSchema.required ?? [])].sort(), ['message', 'summary', 'to']);
    assert.deepEqual(Object.keys(sendSchema.properties ?? {}).sort(), ['delivery', 'message', 'summary', 'to']);
    assert.equal(sendSchema.additionalProperties, false);
    assert.deepEqual((await client.listResources()).resources.map(item => item.uri), [BRIDGE_STATUS_URI]);
    const removed = await client.callTool({ name: 'scode_status', arguments: {} });
    assert.equal(removed.isError, true);
    assert.match(JSON.stringify(removed), /Tool scode_status not found/);
    if (['delayed-initialize', 'closing-initialize'].includes(scenario)) {
      const deadline = Date.now() + 5000;
      while (!journal(log).some(row => row.method === 'initialize-pending') && Date.now() < deadline)
        await new Promise(resolve => setTimeout(resolve, 20));
      assert.equal(journal(log).filter(row => row.method === 'initialize-pending').length, 1);
      assert.equal(journal(log).filter(row => row.method === 'session/load').length, 0);
      const refused = await client.callTool({ name: 'scode_send', arguments: {
        to: 'fixture-peer', message: 'must not queue during startup', summary: 'not ready',
      } });
      assert.match(JSON.stringify(refused), /not_submitted/);
      assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/send').length, 0);
      if (scenario === 'closing-initialize') return;
      fs.writeFileSync(`${log}.initialize`, 'allow original initialization');
      await ready(client);
      const sent = await client.callTool({ name: 'scode_send', arguments: {
        to: 'fixture-peer', message: 'new explicit send after readiness', summary: 'ready',
      } });
      assert.equal(sent.isError, false);
      assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/send').length, 1);
      assert.equal(journal(log).filter(row => row.method === 'session/load').length, 1);
      assert.equal(journal(log).filter(row => row.method === 'session/new').length, 0);
      assert.equal(new Set(journal(log).map(row => row.pid)).size, 1);
      return;
    }
    if (scenario !== 'cold-recovery') await ready(client);
    if (['normal', 'legacy', 'legacy-delivery', 'loss'].includes(scenario)) {
      if (scenario === 'loss') fs.writeFileSync(`${log}.revision`, '987fedcba');
      const status = await readBridgeStatus(client);
      const expected = scenario === 'legacy' ? undefined : scenario === 'legacy-delivery'
        ? { version: '1.2.3' } : { version: '1.2.3', gitSha: 'abc123def' };
      assert.deepEqual(status.build, expected);
    }
    if (scenario === 'task') {
      const task = await client.callTool({ name: 'scode_prompt', arguments: { text: 'Do a task' } });
      assert.equal(task.isError, true);
      assert.match(JSON.stringify(task), /Tool scode_prompt not found/);
      assert.equal(journal(log).filter(row => row.method === 'session/prompt').length, 0);
      assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/send').length, 0);
      return;
    }
    const text = 'exact 零模型 🧪 text\nsecond\u0000line  ';
    if (scenario === 'cold-recovery') {
      const firstAttemptDeadline = Date.now() + 5000;
      while (!journal(log).some(row => row.method === 'initialize-offline') && Date.now() < firstAttemptDeadline)
        await new Promise(resolve => setTimeout(resolve, 20));
      assert.ok(journal(log).some(row => row.method === 'initialize-offline'));
      const refused = await client.callTool({ name: 'scode_send', arguments: { to: 'fixture-peer', message: text, summary: 'offline' } });
      assert.match(JSON.stringify(refused), /not_submitted/);
      fs.writeFileSync(`${log}.online`, 'ready');
      const deadline = Date.now() + 12000;
      while (journal(log).filter(row => row.method === 'session/load').length < 1 && Date.now() < deadline)
        await new Promise(resolve => setTimeout(resolve, 30));
      assert.equal(journal(log).filter(row => row.method === 'session/load').length, 1);
      await ready(client);
      const recovered = await client.callTool({ name: 'scode_send', arguments: { to: 'fixture-peer', message: text, summary: 'online' } });
      assert.equal(recovered.isError, false);
      assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/send').length, 1);
      assert.equal(journal(log).filter(row => row.method === 'session/new').length, 0);
      return;
    }
    if (scenario === 'delivery' || scenario === 'legacy-delivery') {
      for (const delivery of ['steer', 'queue']) {
        const output = await client.callTool({ name: 'scode_send', arguments: {
          to: 'fixture-peer', message: text, summary: 'explicit delivery', delivery,
        } });
        if (scenario === 'legacy-delivery') {
          assert.match(JSON.stringify(output), /not_submitted/);
        } else {
          assert.equal(output.isError, false, JSON.stringify(output));
        }
      }
      const invalid = await client.callTool({ name: 'scode_send', arguments: {
        to: 'fixture-peer', message: text, summary: 'invalid delivery', delivery: 'interrupt',
      } });
      assert.equal(invalid.isError, true, 'ordinary peer send cannot acquire cancellation authority');
      const sends = journal(log).filter(row => row.method === '_sudocode/a2a/send');
      assert.deepEqual(sends.map(row => (row.input as {delivery: string}).delivery),
        scenario === 'legacy-delivery' ? [] : ['steer', 'queue']);
      assert.equal(journal(log).filter(row => row.method === 'session/prompt').length, 0);
      assert.equal(journal(auditLog).filter(row => row.phase === 'returned').length, sends.length);
      return;
    }
    const output = await client.callTool({ name: 'scode_send', arguments: { to: 'fixture-peer', message: text, summary: 'exact controller text' } });
    if (scenario === 'normal' || scenario === 'packaged') {
      assert.equal(output.isError, false);
      assert.ok(JSON.stringify(output).includes('bound-fixture-actor'));
      assert.equal(JSON.parse((output.content as Array<{text: string}>)[0].text).text, text,
        'MCP wraps the native string once without rewriting or double encoding');
      assert.equal((journal(log).find(row => row.method === '_sudocode/a2a/send')?.input as {message: string}).message, text);
      await client.callTool({ name: 'scode_agent_list', arguments: {} });
      const activeOnly = await client.callTool({ name: 'scode_agent_list', arguments: { activeOnly: true } });
      assert.equal(activeOnly.isError, true, 'agent_list has no filtering parameter');
      const forged = await client.callTool({ name: 'scode_send', arguments: { to: 'peer', message: 'bad', summary: 'bad sender', sender: 'other' } });
      assert.equal(forged.isError, true, 'unknown sender field must fail before forwarding');
      const structured = await client.callTool({ name: 'scode_send', arguments: { to: 'peer', message: { type: 'shutdown' }, summary: 'bad shape' } });
      assert.equal(structured.isError, true);
      const empty = await client.callTool({ name: 'scode_send', arguments: { to: 'peer', message: '', summary: 'empty' } });
      assert.equal(empty.isError, true, 'empty messages cannot reach a peer');
      const missingSummary = await client.callTool({ name: 'scode_send', arguments: { to: 'peer', message: 'missing summary' } });
      assert.equal(missingSummary.isError, true);
      for (const fields of invalidSendFields) {
        const response = await client.callTool({name:'scode_send', arguments:{...ordinary, ...fields}});
        assert.equal(response.isError, true, JSON.stringify(fields));
      }
      const status = await readBridgeStatus(client);
      assert.match(JSON.stringify(status), /same-native-session/);
      assert.equal(new Set(journal(log).map(row => row.pid)).size, 1, 'all tools share one CLI');
      assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/send').length, 1);
      assert.equal(journal(auditLog).filter(row => row.phase === 'returned').length, 2);
      const audit = journal(auditLog).find(row => row.phase === 'returned')?.nativeAudit as Record<string, unknown>;
      assert.equal(audit.actor, 'bound-fixture-actor');
      assert.equal(audit.sessionId, 'same-native-session');
      assert.match(String(audit.commandId), /^external-a2a-/);
      assert.equal((output._meta as {sudocode: {directA2a: {audit: unknown}}}).sudocode.directA2a.audit !== undefined, true);
    } else {
      assert.equal(output.isError, true);
      assert.match(JSON.stringify(output), ['legacy', 'typed-refusal'].includes(scenario) ? /not_submitted/ : /unknown/);
      assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/send').length,
        scenario === 'legacy' ? 0 : 1, 'no fallback, duplicate request or blind retry');
      if (scenario === 'loss') {
        const status = await readBridgeStatus(client);
        assert.equal(status.closed, true,
          'a dead ACP child preserves its pending Unknown response during backoff');
        assert.equal(status.build, undefined);
        const unavailable = await client.callTool({ name: 'scode_send', arguments: { to: 'fixture-peer', message: 'not sent', summary: 'offline' } });
        assert.match(JSON.stringify(unavailable), /not_submitted/);
        // The child journals session/load before its reply reaches the MCP
        // supervisor. Wait for public readiness, under the same 12 s bound.
        await ready(client);
        const recovered = await readBridgeStatus(client);
        assert.equal(recovered.closed, false);
        assert.deepEqual(recovered.build, { version: '1.2.3', gitSha: '987fedcba' });
        assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/send').length, 1, 'recovery never retries the ambiguous send');
        assert.equal(journal(log).filter(row => row.method === 'session/new').length, 0);
      }
    }
    assert.equal(journal(log).filter(row => row.method === 'session/prompt').length, 0);
    assert.equal(journal(log).filter(row => row.method === 'session/load').length, scenario === 'loss' ? 2 : 1);
  } catch (error) { throw new Error(`${String(error)}\n${stderr}`); }
  finally {
    await client.close();
    if (scenario === 'closing-initialize') {
      const pid = Number(journal(log).find(row => row.method === 'initialize-pending')?.pid);
      assert.ok(Number.isSafeInteger(pid) && pid > 0);
      const deadline = Date.now() + 5000;
      let exited = false;
      while (Date.now() < deadline) {
        try { process.kill(pid, 0); }
        catch (error) {
          if ((error as NodeJS.ErrnoException).code !== 'ESRCH') throw error;
          exited = true; break;
        }
        await new Promise(resolve => setTimeout(resolve, 20));
      }
      assert.ok(exited, 'Closing MCP during initialization must reap its ACP child');
      assert.equal(journal(log).filter(row => row.method === 'session/load').length, 0);
    }
  }
}

const pause = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
async function until(predicate: () => boolean | Promise<boolean>, ms: number, failure: string): Promise<void> {
  const deadline = Date.now() + ms;
  while (!await predicate()) {
    if (Date.now() > deadline) throw new assert.AssertionError({ message: failure });
    await pause(20);
  }
}
const toolText = (result: unknown) => (result as { content: Array<{ text: string }> }).content[0].text;
interface Delivery { delivery: string; heads: unknown[]; text: string }

/** One Claude Code autojoin installation over the mailbox fixture: its bridges
 * are real `--claude` processes and its hooks real hook processes. Bridges run
 * on a test monotonic clock, so ten minutes pass without waiting. */
function claudeInstallation(name: string, structured = false, version = 1) {
  const native = path.join(directory, name + '-native');
  const state = path.join(directory, `${name}-state`), issuer = path.join(directory, `${name}-issuer`);
  fs.mkdirSync(issuer, { mode: 0o700 });
  const config = path.join(directory, `${name}.json`);
  fs.writeFileSync(config, JSON.stringify({ version, mode: 'claude-autojoin', stateDirectory: state,
    auditLog: path.join(directory, `${name}-audit.jsonl`), peerPolicy: 'node-namespace',
    enrollmentArgv: [process.execPath, path.join(root, 'test/fixtures/codexAgentEnrollment.cjs'), issuer, structured ? 'mailbox-receipt' : 'mailbox'],
  }), { mode: 0o600 });
  const server = process.argv[2] ?? path.join(root, 'dist/server.cjs');
  const unread = path.join(issuer, 'unread'), clock = path.join(issuer, 'clock');
  fs.writeFileSync(clock, '0');
  return {
    state, issuer, config, native,
    spool: (sessionId: string) => path.join(state, `${sessionId}.wake.jsonl`),
    deliveries: (sessionId: string) => journal(path.join(state, `${sessionId}.wake.jsonl`)) as unknown as Delivery[],
    claims: () => journal(path.join(issuer, 'claims.jsonl')) as Array<{ actor: string; threadId: string; workspace: string }>,
    acp: () => journal(path.join(issuer, 'acp.jsonl')) as Array<{ method: string; params?: any; response?: any; attachment?: any }>,
    /** scode reports the unread count again, as on a new peer frame. */
    unread: () => fs.appendFileSync(unread, '.'),
    /** scode's polled count reads zero for a moment while the frame stays unread. */
    flicker: () => fs.appendFileSync(unread, '0'),
    advance: (ms: number) => fs.writeFileSync(clock, String(Number(fs.readFileSync(clock, 'utf8')) + ms)),
    async bridge(sessionId: string, entrypoint = 'cli') {
      const transport = new StdioClientTransport({ command: process.execPath,
        args: ['--require', path.join(root, 'test/fixtures/monotonicClock.cjs'), server, '--claude', '--config', config],
        env: { ...process.env, NODE_PATH: '', CLAUDE_CODE_ENTRYPOINT: entrypoint, CLAUDE_CODE_SESSION_ID: sessionId,
          CLAUDE_CONFIG_DIR: native, CLAUDE_PROJECT_DIR: directory, SCODE_FIXTURE_CLOCK: clock, SCODE_DIRECT_FIXTURE_UNREAD: unread } as Record<string, string>,
        stderr: 'pipe' });
      let stderr = ''; transport.stderr?.on('data', bytes => { stderr += String(bytes); });
      const client = new Client({ name: `claude-${name}`, version: '1' });
      await client.connect(transport);
      return { client, transport, stderr: () => stderr,
        status: async (): Promise<Record<string, any>> => readBridgeStatus(client) };
    },
    hook: (flag: '--claude-watch' | '--claude-deliver', input: object, entrypoint = 'cli') =>
      new Promise<{ code: number | null; stdout: string; stderr: string }>(resolve => {
        const child = spawn(process.execPath, [server, flag, '--config', config], { stdio: ['pipe', 'pipe', 'pipe'],
          env: { ...process.env, CLAUDE_CODE_ENTRYPOINT: entrypoint } });
        let stdout = '', stderr = '';
        child.stdout!.on('data', bytes => { stdout += String(bytes); });
        child.stderr!.on('data', bytes => { stderr += String(bytes); });
        child.on('close', code => resolve({ code, stdout, stderr }));
        child.stdin!.end(JSON.stringify(input));
      }),
  };
}

/** An older bridge may have written a manual offer before its hook was
 * restarted on the host-receipt profile. Do not spend the claim on it. */
async function checkClaudePendingRecovery(): Promise<void> {
  const cc = claudeInstallation('claude-pending-profile'), sessionId = randomUUID();
  const legacy = await cc.bridge(sessionId);
  try {
    await ready(legacy.client);
    await until(() => cc.deliveries(sessionId).length === 1, 6000, 'legacy owner must issue a manual wake');
  } finally { await legacy.client.close(); }
  const spool = cc.spool(sessionId);
  const hook = () => cc.hook('--claude-deliver', { session_id:sessionId, hook_event_name:'FileChanged', event:'change', file_path:spool });
  const legacyBytes = fs.readFileSync(cc.config);
  const wake = fs.readFileSync(spool);
  const entry = cc.deliveries(sessionId)[0];
  assert.match(entry.text, /Acknowledge with scode_inbox/);
  fs.writeFileSync(cc.config, JSON.stringify({...JSON.parse(legacyBytes.toString()), version:2}));
  const outcome = await hook();
  assert.equal(outcome.code, 1, 'a host-only hook must refuse a pending manual wake before claiming it');
  assert.match(outcome.stderr, /mailbox_recovery_required/);
  assert.doesNotMatch(outcome.stderr, /fixture-ack|Acknowledge with scode_inbox/);
  assert.equal(outcome.stdout, '');
  assert.deepEqual(fs.readFileSync(spool), wake);
  assert.ok(!fs.existsSync(spool + '.cursor') && !fs.existsSync(path.join(spool + '.delivered','0')));
  fs.writeFileSync(cc.config, legacyBytes);
  assert.deepEqual(await hook(), { code:2, stdout:'', stderr:entry.text + '\n' });
  assert.deepEqual(await hook(), { code:0, stdout:'', stderr:'' });
  assert.equal(cc.acp().filter(row => row.method === 'peer_offer' && row.params.ack?.length).length, 0);
  assert.equal(cc.claims().length, 1);
  console.log('PASS Claude profile transition: pending manual offer withheld, original hook recovered once without an ACK');
}

async function checkClaudeNativeProfile(): Promise<void> {
  const cc = claudeInstallation('claude-needs-recovery', false, 2), sessionId = randomUUID();
  const bridge = await cc.bridge(sessionId);
  try {
    await ready(bridge.client);
    await until(async () => (await bridge.status()).delivery?.state === 'blocked', 6000, 'unstructured input must block');
    assert.match((await bridge.status()).delivery.error, /mailbox_recovery_required/);
    assert.deepEqual((await bridge.client.listTools()).tools.map(t => t.name).sort(), ['scode_agent_list','scode_send']);
    const offers = () => cc.acp().filter(entry => entry.method === 'peer_offer');
    const before = offers().length;
    assert.ok(before > 0);
    assert.equal((await bridge.client.callTool({name:'scode_inbox', arguments:{ack:['fixture-ack']}})).isError, true);
    assert.equal(offers().length, before);
    assert.ok(offers().every(entry => !entry.params.ack?.length));
    assert.deepEqual(cc.deliveries(sessionId), []);
    assert.equal(journal(path.join(cc.state, sessionId + '.delivery.jsonl')).length, 0);
  } finally { await bridge.client.close(); }
  // Same binding and same unread offer can still be handled by a recovery client.
  const runtime = JSON.parse(fs.readFileSync(cc.config,'utf8'));
  fs.writeFileSync(cc.config, JSON.stringify({...runtime, version:1}));
  const legacy = await cc.bridge(sessionId);
  try {
    await ready(legacy.client);
    const read = await legacy.client.callTool({name:'scode_inbox', arguments:{}});
    assert.match(toolText(read), /fixture-ack/);
    assert.equal(toolText(await legacy.client.callTool({name:'scode_inbox',arguments:{ack:['fixture-ack']}})), 'No unread mailbox frames');
    assert.equal(cc.acp().filter(r => r.method === 'peer_offer' && r.params.ack?.length).length, 1);
    assert.equal(cc.claims().length, 1);
    console.log('PASS Claude two tools: unprovable input kept unread, zero submissions, original binding recovered once');
  } finally { await legacy.client.close(); }
}

async function checkClaudeRanges(): Promise<void> {
  const cc = claudeInstallation('claude-ranges', true, 2), sessionId = randomUUID();
  const marker = path.join(cc.issuer, 'acp.jsonl');
  fs.writeFileSync(marker + '.two', '');
  fs.writeFileSync(marker + '.range', '199');
  const bridge = await cc.bridge(sessionId);
  try {
    await ready(bridge.client);
    cc.unread();
    await until(async () => ['submitted', 'blocked'].includes((await bridge.status()).delivery?.state), 5000, 'interleaved ranges');
    const blocked = (await bridge.status()).delivery;
    assert.equal(blocked.state, 'blocked', 'invalid interleaved range reached Claude');
    assert.match(blocked.error, /Overlapping ACP frame ranges/);
    assert.deepEqual(cc.deliveries(sessionId), []);
    assert.deepEqual(journal(path.join(cc.state, sessionId + '.delivery.jsonl')), []);
    fs.writeFileSync(marker + '.range', '225');
    cc.unread();
    await until(() => cc.deliveries(sessionId).length > 0, 5000, 'corrected stream positions');
    const [first] = cc.deliveries(sessionId);
    assert.ok(first.delivery.endsWith(':1'), 'no attempt spent on malformed input');
    assert.match(first.text, /first-only[\s\S]*third-only/);
    assert.doesNotMatch(first.text, /second-only/);
    assert.ok(cc.acp().every(r => !r.params?.ack?.length));
    console.log('PASS Claude interleaved ranges: overlap withheld before spool, corrected offer used first submission');
  } finally { await bridge.client.close(); }
}

async function checkClaudeProgress(scenario: 'independent' | 'unstable' | 'early' | 'burst' | 'windowed' | 'fragments' | 'torn' | 'split-peers' | 'late-refresh' | 'receipt-loss' | 'receipt-suffix'): Promise<void> {
  const suffix = scenario === 'receipt-suffix';
  const recovery = scenario === 'windowed' || scenario === 'receipt-loss' || suffix;
  const cc = claudeInstallation('claude-' + scenario, true, recovery ? 1 : 2), sessionId = randomUUID();
  const watched = path.join(cc.native, 'projects', 'owner', sessionId + '.jsonl');
  fs.mkdirSync(path.dirname(watched), {recursive:true, mode:0o700});
  fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.two'), '');
  if (suffix) fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.range'), '225');
  if (scenario === 'fragments') fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.parts'), '');
  if (scenario === 'windowed') fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.windowed'), '');
  if (scenario === 'burst') fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.burst'), '');
  if (scenario === 'split-peers') fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.split-peers'), '');
  const presented = () => cc.deliveries(sessionId);
  const acks = () => cc.acp().filter(r => r.method === 'peer_offer' && r.params.ack?.length).map(r => r.params.ack);
  const claim = async (index: number, included: string, excluded: string) => {
    const entry = presented()[index];
    assert.ok(entry.text.includes(included) && !entry.text.includes(excluded), 'one conversation per hook');
    assert.equal(entry.heads.length, 1);
    const result = await cc.hook('--claude-deliver', { session_id:sessionId, hook_event_name:'FileChanged',
      file_path:cc.spool(sessionId), event:'change' });
    assert.deepEqual(result, {code:2, stdout:'', stderr:entry.text + '\n'});
    return { sessionId, isSidechain:false, uuid:randomUUID(), type:'user',
      origin:{kind:'task-notification', producer:'session-task'},
      message:{role:'user', content:'<task-notification>\n<summary>Stop hook feedback</summary>\n</task-notification>\n'
        + '<system-reminder>\nStop hook blocking error from command "FileChanged": ' + result.stderr + '\n</system-reminder>'} };
  };
  let bridge = await cc.bridge(sessionId);
  try {
    await ready(bridge.client);
    cc.unread();
    await until(() => presented().length > 0, 5000, 'first independent delivery');
    assert.ok(!presented()[0].text.includes('second-only'), 'do not spend another head on the first delivery');
    if (scenario === 'receipt-loss' || suffix) {
      const a = await claim(0, 'first-only', 'second-only');
      const remaining = suffix ? 'trusted-three' : 'trusted-one';
      const log = () => journal(path.join(cc.state, sessionId + '.delivery.jsonl'));
      const slot = log()[0].value as {reservedAt:string; key:object; n:number};
      assert.equal(new Date(slot.reservedAt).toISOString(), slot.reservedAt);
      assert.equal('reservedAt' in slot.key, false);
      assert.equal(presented()[0].delivery, `${journalHash(slot.key)}:${slot.n}`);
      assert.doesNotMatch(presented()[0].text, /scode_inbox/);
      await bridge.client.close();
      if (suffix) {
        assert.match(presented()[0].text, /first-only[\s\S]*third-only/);
        fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.retired-one'), '');
      }
      fs.writeFileSync(watched, JSON.stringify(a) + '\n');
      const missing = path.join(cc.issuer, 'acp.jsonl.no-spans');
      fs.writeFileSync(missing, '');
      bridge = await cc.bridge(sessionId);
      await ready(bridge.client);
      cc.unread();
      await until(async () => presented().length > 1 || (await bridge.status()).delivery.state === 'blocked',
        5000, 'detect degraded presentation');
      assert.equal(presented().length, 1, 'a degraded inventory cannot repeat an automatic input as manual');
      assert.match((await bridge.status()).delivery.error, /mailbox_recovery_required/);
      assert.deepEqual(log()[0].value, slot);
      if (!suffix) console.log('CLAUDE_WAKE_TIMELINE_OK reserved=1 identity=stable reopened=1');
      fs.writeFileSync(missing, 'other-first');
      await bridge.client.close();
      bridge = await cc.bridge(sessionId);
      await ready(bridge.client);
      cc.unread();
      await until(async () => presented().length > 1 || (await bridge.status()).delivery.state === 'blocked',
        5000, 'check all heads after the inventory order changes');
      assert.equal(presented().length, 1, 'B must not carry an unverified copy of A');
      assert.match((await bridge.status()).delivery.error, /mailbox_recovery_required/);
      const snapshot = cc.acp().filter(row => row.method === 'peer_offer_result').at(-1)!.response;
      assert.deepEqual(snapshot.frames.map((f: {conversation:string}) => f.conversation), ['independent', 'conversation']);
      if (suffix) assert.equal(snapshot.frames[1].frameId, 'conversation:225-325');
      assert.ok(snapshot.frames.every((f: {body?:unknown}) => !f.body));
      assert.deepEqual(acks(), []);
      assert.equal(log().length, 1);
      fs.unlinkSync(missing);
      cc.unread();
      await until(() => presented().length >= 2, 5000, 'restore the original receipt before B');
      assert.deepEqual(acks(), [[remaining]]);
      const b = await claim(1, 'second-only', 'first-only');
      assert.doesNotMatch(presented()[1].text, /third-only/);
      fs.appendFileSync(watched, JSON.stringify(b) + '\n');
      cc.unread();
      await until(() => acks().length >= 2, 5000, 'confirm only B');
      assert.deepEqual(acks(), [[remaining], ['trusted-two']]);
      assert.equal(presented().length, 2);
      assert.equal(log().length, 2);
      assert.equal(cc.claims().length, 1);
      console.log(suffix ? 'PASS Claude receipt suffix: original second frame confirmed without replay after prefix retirement'
        : 'PASS Claude receipt downgrade: no manual replay after reopen, original A confirmed, B alone submitted');
      return;
    }
    if (scenario === 'late-refresh') {
      const barrier = path.join(cc.issuer, 'acp.jsonl.hold-refresh');
      fs.writeFileSync(barrier, '');
      const a = await claim(0, 'first-only', 'second-only');
      fs.writeFileSync(watched, JSON.stringify(a) + '\n');
      cc.unread();
      await until(() => cc.acp().some(row => row.method === 'held-refresh'), 5000, 'A retired before refresh');
      const offers = () => cc.acp().filter(row => row.method === 'peer_offer');
      const before = offers().length;
      await until(async () => (await bridge.status()).delivery.state === 'blocked', 20000, 'ACK deadline');
      assert.match((await bridge.status()).delivery.error, /ACK outcome unknown/);
      assert.equal(offers().length, before, 'no request overtook the outstanding ACK');
      assert.deepEqual(acks(), [['trusted-one']]);
      assert.equal(presented().length, 1);
      fs.unlinkSync(barrier);
      await until(() => cc.acp().some(row => row.method === 'failed-refresh'), 5000, 'late refresh reply');
      cc.unread();
      await until(() => presented().length >= 2, 5000, 'B follows a fresh read on the same bridge');
      assert.equal(offers()[before].params.ack, undefined);
      assert.deepEqual(acks(), [['trusted-one']], 'never resend a retired ACK');
      const b = await claim(1, 'second-only', 'first-only');
      fs.appendFileSync(watched, JSON.stringify(b) + '\n');
      cc.unread();
      await until(async () => (await bridge.status()).delivery.state === 'idle', 5000, 'B retired');
      assert.deepEqual(acks(), [['trusted-one'], ['trusted-two']]);
      assert.equal(presented().length, 2);
      assert.equal(cc.claims().length, 1);
      console.log('PASS Claude late ACK: A already retired, fresh read, only B submitted and committed');
      return;
    }
    if (scenario === 'split-peers') {
      const reads = () => cc.acp().filter(row => row.method === 'peer_offer_result').length;
      const advance = async () => {
        const before = reads();
        cc.unread();
        await until(() => reads() > before, 5000, 'fresh partial inventory');
      };
      await advance();
      await until(async () => (await bridge.status()).delivery.state === 'waiting', 5000, 'keep unclaimed hook');
      assert.equal(presented().length, 1);
      const a = await claim(0, 'first-only', 'second-only');
      fs.writeFileSync(watched, JSON.stringify(a) + '\n' + JSON.stringify({...a, uuid:randomUUID()}) + '\n');
      for (let pass=0; pass<2 && presented().length === 1; pass++) await advance();
      await until(() => presented().length > 1, 5000, 'Claude held first head hid the other conversation');
      assert.deepEqual(acks(), []);
      const b = await claim(1, 'second-only', 'first-only');
      fs.appendFileSync(watched, JSON.stringify(b) + '\n');
      for (let pass=0; pass<2 && !acks().length; pass++) await advance();
      await until(() => acks().length > 0, 5000, 'commit B only');
      assert.deepEqual(acks(), [['trusted-two']]);
      fs.writeFileSync(watched, JSON.stringify(a) + '\n' + JSON.stringify(b) + '\n');
      await advance();
      await until(() => acks().length === 2, 5000, 'recover A');
      assert.deepEqual(acks(), [['trusted-two'], ['trusted-one']]);
      assert.equal(presented().length, 2);
      console.log('PASS Claude split peers: unclaimed hook protected, duplicate A held, B alone consumed then recovered A');
      return;
    }
    if (scenario === 'torn') {
      const spool = cc.spool(sessionId), log = path.join(cc.state, sessionId + '.delivery.jsonl');
      const a = await claim(0, 'first-only', 'second-only');
      const prefix = fs.readFileSync(spool), presentedFirst = presented()[0];
      fs.writeFileSync(watched, JSON.stringify(a) + '\n');
      cc.unread();
      await until(() => presented().length === 2, 5000, 'next conversation after the complete input');
      await bridge.client.close();
      const old = presented()[1], original = fs.readFileSync(spool);
      const bytes = original.subarray(prefix.length);
      const cut = bytes.indexOf(Buffer.from('\u{1f9ea}'));
      assert.ok(cut > 0 && old.delivery.endsWith(':1'));
      // Simulate a stopped writer after its budget sync and in the middle of
      // a UTF-8 character. Only the private, disposable spool is interrupted.
      const incomplete = original.subarray(0, prefix.length + cut + 2);
      fs.writeFileSync(spool, incomplete);
      const hook = () => cc.hook('--claude-deliver', {session_id:sessionId, hook_event_name:'FileChanged',
        file_path:spool, event:'change'});
      const nothing = {code:0, stdout:'', stderr:''};
      assert.deepEqual(await hook(), nothing);
      assert.deepEqual(fs.readFileSync(spool), incomplete, 'the reader never repairs a live write');
      const oldLog = fs.readFileSync(log);
      const reopen = async () => {
        bridge = await cc.bridge(sessionId);
        await ready(bridge.client);
        cc.unread();
        await until(async () => journal(log).length > 2 || (await bridge.status()).delivery.state === 'blocked',
          5000, 'reconcile the interrupted delivery');
      };
      // Recovery must not alter a different submission, a completed
      // malformed line, a linked file, or the synced budget journal.
      const refuse = async (damaged: Buffer, reason: RegExp) => {
        fs.writeFileSync(spool, damaged);
        await reopen();
        const status = (await bridge.status()).delivery;
        await bridge.client.close();
        assert.equal(status.state, 'blocked');
        assert.match(status.error, reason);
        assert.deepEqual(fs.readFileSync(log), oldLog);
        assert.deepEqual(fs.readFileSync(spool), damaged);
        assert.deepEqual(acks(), [['trusted-one']]);
      };
      await refuse(Buffer.concat([prefix, Buffer.from('{"delivery":"' + presentedFirst.delivery + '","heads":[')]),
        /differs from the last logged delivery/);
      await refuse(Buffer.concat([incomplete, Buffer.from('\n')]), /SyntaxError/);
      const other = path.join(cc.state, 'linked-spool');
      fs.writeFileSync(spool, incomplete);
      fs.linkSync(spool, other);
      try { await refuse(incomplete, /one regular spool file/); }
      finally { fs.unlinkSync(other); }
      console.log('PASS Claude spool recovery refuses foreign identity, malformed complete row and multiple links without charging a slot');
      await reopen();
      assert.equal(journal(log).length, 3);
      const delivered = await hook();
      assert.equal(delivered.code, 2, 'the new hook must not parse a torn row joined to its retry: ' + delivered.stderr.slice(0, 120));
      assert.deepEqual(fs.readFileSync(spool).subarray(0, prefix.length), prefix);
      assert.deepEqual(fs.readFileSync(log).subarray(0, oldLog.length), oldLog);
      assert.deepEqual(journal(log).map(row => (row.value as {n:number}).n), [1,1,2]);
      assert.equal(presented().length, 2);
      const retry = presented()[1];
      assert.equal(retry.delivery, old.delivery.replace(/:1$/, ':2'));
      assert.notEqual(retry.text, old.text, 'retry uses a fresh presentation ID');
      assert.equal(delivered.stderr, retry.text + '\n');
      assert.deepEqual(await hook(), nothing);
      assert.deepEqual(acks(), [['trusted-one']], 'repair and hook claim do not confirm B');
      const b = {...a, uuid:randomUUID(), message:{...a.message, content:a.message.content.replace(presented()[0].text, retry.text)}};
      fs.appendFileSync(watched, JSON.stringify(b) + '\n');
      cc.unread();
      await until(() => acks().length === 2, 5000, 'only complete persisted retry can retire B');
      assert.deepEqual(acks(), [['trusted-one'], ['trusted-two']]);
      assert.equal(journal(log).length, 3);
      assert.equal(cc.claims().length, 1);
      console.log('PASS Claude torn spool: UTF-8 cut, first prefix intact, slot 2, one durable receipt per head');
      return;
    }
    if (scenario === 'fragments') {
      assert.deepEqual((await bridge.client.listTools()).tools.map(t => t.name).sort(), ['scode_agent_list','scode_send']);
      assert.equal((await bridge.client.callTool({name:'scode_inbox',arguments:{ack:['trusted-parts']}})).isError, true);
      for (let i = 0; i < 4; i++) {
        await until(() => presented().length === i + 1, 9000, 'fragment ' + i);
        assert.deepEqual(acks(), []);
        const entry = presented()[i];
        assert.ok(entry.text.includes('part ' + (i+1) + '/4'));
        assert.ok(entry.text.endsWith('part-body-' + i + ':' + 'p'.repeat(70000) + 'end-' + i));
        assert.ok(Buffer.byteLength(entry.text) + 1 <= 98304);
        assert.doesNotMatch(entry.text, /trusted-parts|next-[0-9]|scode_inbox/);
        const item = await claim(i, 'part-body-' + i, 'part-body-' + (i+1));
        fs.appendFileSync(watched, JSON.stringify(item) + '\n');
      }
      await until(() => acks().length > 0, 9000, 'fragment completion');
      assert.deepEqual(acks(), [['trusted-parts']]);
      assert.equal(presented().length, 4);
      console.log('PASS Claude fragments: four persisted hook inputs and one frame commit');
      return;
    }
    if (scenario === 'windowed') {
      assert.ok(presented()[0].text.includes('first-window'));
      fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.short'), '');
      cc.unread();
      await until(async () => presented().length > 1 || (await bridge.status()).delivery.state === 'waiting',
        5000, 'a partial inventory must preserve the outstanding hook');
      assert.equal(presented().length, 1, 'omitted pending input overwritten');
      await claim(0, 'first-window', 'second-only');
      cc.unread();
      await until(() => presented().length === 2, 5000, 'a different conversation can progress');
      const b = await claim(1, 'second-only', 'first-only');
      fs.writeFileSync(watched, JSON.stringify(b) + '\n');
      await until(() => acks().length > 0, 9000, 'only the complete conversation can commit');
      assert.deepEqual(acks(), [['trusted-two']]);
      assert.equal(presented().length, 2);
      assert.match(toolText(await bridge.client.callTool({name:'scode_inbox', arguments:{}})), /first-window/);
      assert.deepEqual(acks(), [['trusted-two']]);
      console.log('PASS Claude window: pending input preserved, independent receipt, first window recoverable');
      return;
    }
    if (scenario === 'burst') {
      const expected: string[][] = [];
      for (let part = 0; part < 5; part++) {
        await until(() => presented().length === part + 1, 9000, 'next same-conversation frame after commit ' + part);
        assert.deepEqual(acks(), expected);
        const item = await claim(part, 'part-' + part + ':' + 'x'.repeat(5300), 'trusted-part-');
        assert.deepEqual(presented()[part].heads, [
          {conversation: 'conversation', start: part * 100, deliveryId: 'delivery-part-' + part},
        ]);
        fs.appendFileSync(watched, JSON.stringify(item) + '\n');
        expected.push(['trusted-part-' + part]);
      }
      await until(() => acks().length === 5, 9000, 'last burst receipt');
      assert.deepEqual(acks(), expected);
      assert.equal(presented().length, 5);
      const counts = cc.acp().filter(r => r.method === 'peer_offer_result' && r.response.commits.length)
        .map(r => r.response.unread);
      assert.deepEqual(counts, [4,3,2,1,0]);
      console.log('PASS Claude same conversation: five bounded inputs and commits, one initial hint');
      return;
    }
    if (scenario === 'unstable') {
      const a = await claim(0, 'first-only', 'second-only');
      const log = () => journal(path.join(cc.state, sessionId + '.delivery.jsonl'));
      // A really reached the original native session. An interrupted write of
      // an unrelated record prevents a complete duplicate check after reopen.
      fs.writeFileSync(watched, JSON.stringify(a) + '\n' + JSON.stringify({type:'system', sessionId}));
      await bridge.client.close();
      bridge = await cc.bridge(sessionId);
      await ready(bridge.client);
      cc.unread();
      await until(() => presented().length >= 2, 5000, 'fresh conversation during partial native history');
      assert.ok(presented()[1].text.includes('second-only'), 'unstable history must not replay the first hook on reopen');
      await claim(1, 'second-only', 'first-only');
      assert.deepEqual(acks(), [], 'partial history cannot prove any input');
      cc.advance(10 * 60_000);
      cc.unread();
      await until(async () => presented().length > 2 || /history/.test((await bridge.status()).delivery.detail ?? ''),
        5000, 'report the pending history check');
      assert.equal(presented().length, 2);
      assert.equal(log().length, 2, 'unknown history spends no retry slot');
      assert.deepEqual(acks(), []);
      // The second hook was claimed but never stored. Once the read is
      // stable only that attempt can be retried, on its original budget.
      fs.appendFileSync(watched, '\n');
      cc.unread();
      await until(() => presented().length >= 3, 5000, 'retry after a complete negative observation');
      assert.deepEqual(acks(), [['trusted-one']]);
      assert.equal(presented()[2].delivery, presented()[1].delivery.replace(/:1$/, ':2'));
      const b = await claim(2, 'second-only', 'first-only');
      fs.appendFileSync(watched, JSON.stringify(b) + '\n');
      cc.unread();
      await until(() => acks().length >= 2, 5000, 'complete second input after recovery');
      assert.deepEqual(acks(), [['trusted-one'], ['trusted-two']]);
      assert.equal(log().length, 3);
      assert.equal(presented().length, 3);
      assert.equal(cc.claims().length, 1, 'resume kept the original binding');
      console.log('PASS Claude restart: unstable history holds A, B advances, only the absent input retries');
      return;
    }
    if (scenario === 'early') {
      const a = await claim(0, 'first-only', 'second-only');
      // The first early check has no native evidence. It must never spend
      // another slot on a hook claim. Use a real unread signal to recover.
      await until(async () => (await bridge.status()).delivery.state === 'waiting',
        9000, 'receipt-only pass after a claimed hook');
      assert.deepEqual(acks(), []);
      assert.equal(presented().length, 1, 'no native proof, no short-interval resubmission');
      fs.writeFileSync(watched, JSON.stringify(a) + '\n');
      cc.unread();
      await until(() => presented().length === 2, 5000, 'fresh pass after first commit');
      assert.deepEqual(acks(), [['trusted-one']]);
      const b = await claim(1, 'second-only', 'first-only');
      fs.appendFileSync(watched, JSON.stringify(b) + '\n');
      await until(() => acks().length === 2, 9000, 'automatic confirmation without a further hint');
      assert.deepEqual(acks(), [['trusted-one'], ['trusted-two']]);
      assert.equal(presented().length, 2);
      console.log('PASS Claude early receipt: no new slot on claim alone, second commit without new input');
      return;
    }
    cc.unread();
    await until(async () => presented().length > 1 || (await bridge.status()).delivery.state === 'waiting',
      5000, 'a second hint cannot supersede a pending hook');
    assert.equal(presented().length, 1);
    const a = await claim(0, 'first-only', 'second-only');
    fs.writeFileSync(watched, JSON.stringify(a) + '\n' + JSON.stringify({...a, uuid:randomUUID()}) + '\n');
    cc.unread();
    await until(() => presented().length > 1, 5000, 'the duplicate must not stall the other conversation');
    assert.deepEqual(acks(), []);
    const b = await claim(1, 'second-only', 'first-only');
    fs.appendFileSync(watched, JSON.stringify(b) + '\n');
    cc.unread();
    await until(() => acks().length > 0, 5000, 'independent commit despite duplicate');
    assert.deepEqual(acks(), [['trusted-two']]);
    cc.unread();
    await until(async () => (await bridge.status()).delivery.state === 'blocked', 5000, 'only duplicate remains');
    assert.equal(presented().length, 2);
    assert.deepEqual(acks(), [['trusted-two']]);
    console.log('PASS Claude independent conversations: pending hook preserved, duplicate A, B alone committed');
  } finally { await bridge.client.close(); }
}

/** Exercise persistent native-input evidence separately from the legacy,
 * explicit-inbox fixture. No hook result or peer string alone can commit. */
async function checkClaudeConsumption(wide = false, escaped = false, long?: 'duplicate' | 'buried', hookBytes?: number): Promise<void> {
  const cc = claudeInstallation(hookBytes ? 'claude-hook-' + hookBytes : long ? 'claude-long-' + long : escaped ? 'claude-escaped-receipt' : wide ? 'claude-wide-receipt' : 'claude-receipt', true);
  if (escaped) fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.escaped'), '');
  if (wide) fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.wide'), '');
  if (hookBytes) fs.writeFileSync(path.join(cc.issuer, 'acp.jsonl.body-bytes'),
    String(hookBytes - Buffer.byteLength(claudeSubmission('')) - 1));
  const sessionId = randomUUID(), projects = path.join(cc.native, 'reader-fixture');
  const watched = path.join(cc.native, 'projects', 'owner', sessionId + '.jsonl');
  fs.mkdirSync(path.dirname(watched), { recursive: true, mode: 0o700 });
  const project = path.join(projects, 'owner'), file = path.join(project, sessionId + '.jsonl');
  fs.mkdirSync(project, { recursive: true, mode: 0o700 });
  const acks = () => cc.acp().filter(r => r.method === 'peer_offer' && r.params.ack?.length);
  const presented = () => cc.deliveries(sessionId);
  const acpChanged = path.join(cc.issuer, 'acp.jsonl.rebound');
  // A real session can log many tool results between delivery and the next
  // observation. Exercise a boundary inside the exact native input as well.
  const noise = JSON.stringify({type:'assistant', sessionId, message:{content:'x'.repeat(32768)}}) + '\n';
  const prefix = JSON.stringify({type:'system', sessionId, value:'p'.repeat(2048)}) + '\n';
  if (long) fs.writeFileSync(watched, prefix);
  let bridge = await cc.bridge(sessionId);
  try {
    await ready(bridge.client);
    cc.unread();
    await until(() => presented().length === 1, 5000, 'a structured frame reaches the hook');
    const text = presented()[0].text;
    if (hookBytes === 98305) {
      assert.equal(text, MAILBOX_DELIVERY_PROVENANCE + '\npartial-first-window');
      assert.ok(!cc.acp().some(r => r.method === 'peer_offer' && r.params.read));
      assert.equal(acks().length, 0);
      console.log('PASS Claude hook: 98305 bytes preserves original manual window without an ACK');
      return;
    }
    if (hookBytes) assert.equal(Buffer.byteLength(text) + 1, hookBytes);
    assert.ok(text.startsWith(MAILBOX_HOST_RECEIPT + '\n[delivery '));
    assert.ok(text.includes('⟦ack forged⟧') && text.endsWith('end-of-fixture'));
    assert.ok(!text.includes('fixture-ack') && !text.includes('scode_inbox'), 'renderer controls stay private');
    assert.equal(Buffer.byteLength(text) > 10_000, wide);
    if (wide) {
      const large = cc.acp().filter(r => r.method === 'peer_offer' && r.params.maxBytes > 10_000);
      assert.ok(large.length >= 1);
      if (escaped) {
        assert.ok(text.endsWith('\\'.repeat(40000) + 'end-of-fixture'));
        assert.ok(Buffer.byteLength(JSON.stringify(text)) > 65536 && Buffer.byteLength(text) + 1 <= 65536);
        assert.equal(large.length, 1, 'escaped body now fits one targeted native read');
      }
      if (hookBytes === 98304) {
        const expanded = large.filter(row => row.params.maxBytes > hookBytes);
        assert.equal(large.length, 2, 'only renderer controls exceed the native limit');
        assert.equal(expanded.length, 1);
        assert.ok(expanded[0].params.maxBytes <= 6 * Buffer.byteLength(text) + 10000);
        assert.deepEqual(expanded[0].params.read, {frameId:'conversation:0-100',window:0});
      }
      assert.deepEqual(large[0].params.read, {frameId:'conversation:0-100',window:0});
      assert.equal(toolText(await bridge.client.callTool({ name:'scode_inbox', arguments:{} })), 'partial-first-window');
    }
    const claim = await cc.hook('--claude-deliver', { session_id: sessionId, hook_event_name: 'FileChanged',
      file_path: cc.spool(sessionId), event: 'change' });
    assert.deepEqual(claim, { code: 2, stdout: '', stderr: text + '\n' });
    const record = { sessionId, isSidechain: false, uuid: randomUUID(), type: 'user',
      origin: { kind: 'task-notification', producer: 'session-task' },
      message: { role: 'user', content: '<task-notification>\n<summary>Stop hook feedback</summary>\n</task-notification>\n'
        + '<system-reminder>\nStop hook blocking error from command "FileChanged": ' + claim.stderr + '\n</system-reminder>' } };
    const key = journalHash(text);
    let beforeInput: Awaited<ReturnType<typeof beforeClaudeSubmission>>;
    const seen = async () => (await claudeStoredInputs(projects, sessionId,
      new Set([{textHash:key, before:beforeInput}]), () => true))?.matches.has(key) ?? false;
    const write = (value: unknown) => fs.writeFileSync(file, JSON.stringify(value) + '\n', { mode: 0o600 });
    assert.equal(await seen(), false, 'a claimed spool and successful hook do not attest consumption');
    const body = record.message.content;
    const busy = { type: 'attachment', sessionId, isSidechain: false, uuid: randomUUID(),
      attachment: { type: 'queued_command', commandMode: 'task-notification', prompt: body.slice(body.indexOf('<system-reminder>')) } };
    for (const row of [
      { ...record, type: 'queue-operation' }, { ...record, type: 'api-request-blob' }, { ...record, type: 'assistant' },
      { ...record, sessionId: randomUUID() }, { ...record, agentId: 'other' }, { ...record, isSidechain: true },
      { ...record, teamName: 'group' }, { ...record, agentName: 'another' }, { ...record, agentId: null },
      { ...record, uuid: '' }, { ...record, origin: undefined }, { ...record, origin: { kind: 'prompt' } },
      { ...record, origin: { ...record.origin, producer: 'other' } },
      ...[body.slice(0, -1), body.replace('end-of-fixture', ''), body.replace('FileChanged', 'Stop'),
        body.slice(0, 600) + body.slice(625), // both ends survive a clipped middle
        body.replace(/\[delivery [^\]]+\]/, '[delivery another]'), body + 'extra'].map(content => ({
        ...record, message: { role: 'user', content } })),
      { ...busy, attachment: { ...busy.attachment, commandMode: 'prompt' } },
    ]) {
      write(row); assert.equal(await seen(), false);
    }
    write(busy); assert.equal(await seen(), true);
    write(record); assert.equal(await seen(), true);
    fs.linkSync(file, file + '.link');
    assert.equal(await seen(), false, 'a linked session file');
    fs.unlinkSync(file + '.link');
    beforeInput = await beforeClaudeSubmission(projects, sessionId);
    assert.equal(beforeInput?.offset, fs.statSync(file).size);
    fs.appendFileSync(file, 'x'.repeat(2 * 1024 * 1024) + '\n');
    assert.equal(await seen(), false, 'outside the bounded tail');
    fs.appendFileSync(file, JSON.stringify(record) + '\n');
    assert.equal(await seen(), true, 'complete record following a partial first line');
    // Replace the original at the same path and original boundary size.
    // The previous file's hint must never hide a match in its replacement.
    fs.renameSync(file, file + '.previous');
    write(record);
    assert.equal(await seen(), true, 'replacement requires inspecting from the beginning');
    fs.appendFileSync(file, JSON.stringify({type:'assistant', data:'x'.repeat(3 * 1024 * 1024)}) + '\n');
    assert.equal(await seen(), true, 'multi-page unrelated record does not hide the input');
    const escapedDuplicate = JSON.stringify({...record, uuid:randomUUID()}).replace('[scode mailbox', '\\u005bscode mailbox');
    fs.appendFileSync(file, escapedDuplicate + '\n');
    assert.equal(await seen(), false, 'escaped duplicate invalidates the first match');
    write(record);
    const proof = new Set([{textHash:key, before:beforeInput}]);
    let checked = false;
    const unstable = await claudeStoredInputs(projects, sessionId, proof, () => {
      if (!checked) fs.appendFileSync(file, noise);
      checked = true; return true;
    });
    assert.ok(checked && !unstable, 'append during inspection cannot produce a receipt');
    assert.equal(await claudeStoredInputs(projects, sessionId, proof, () => false), undefined, 'owner lost during scan');
    fs.appendFileSync(file, JSON.stringify({data:'x'.repeat(2 * 1024 * 1024 + 32768) + MAILBOX_HOST_RECEIPT}) + '\n');
    assert.equal(await seen(), false, 'unreadable potential receipt anywhere in a large record');
    beforeInput = undefined;
    write(record);
    // A real JSON encoder escapes colour codes. The old reader held every
    // proof indefinitely when such an unrelated trace exceeded its line cap.
    const trace = long ? JSON.stringify({type:'assistant', sessionId,
      data:'\x1b[32m' + 'x'.repeat(3 * 1024 * 1024) + '\x1b[0m'}) + '\n' : '';
    if (long === 'buried') {
      assert.match(MAILBOX_HOST_RECEIPT, /^[a-z .,;\[\]]+$/i, 'plain ASCII with no JSON short escapes');
      assert.ok(trace.includes('\\u001b') && Buffer.byteLength(trace) > 2 * 1024 * 1024);
      fs.appendFileSync(file, trace);
      assert.equal(await seen(), true, 'a later colour escape is unrelated');
      const original = JSON.stringify(record);
      const encoded = [...MAILBOX_HOST_RECEIPT].map(c =>
        '\\u' + c.charCodeAt(0).toString(16).padStart(4, '0').toUpperCase()).join('');
      const escapedLine = original.replace(MAILBOX_HOST_RECEIPT, encoded);
      assert.notEqual(escapedLine, original);
      assert.deepEqual(JSON.parse(escapedLine), record);
      fs.writeFileSync(file, trace + escapedLine + '\n');
      assert.equal(await seen(), true, 'a fully escaped receipt after a large tool result');
      fs.appendFileSync(file, original + '\n');
      assert.equal(await seen(), false, 'the escaped and raw spelling count as duplicates');
      // Page nine discards the start of the oversized line. Split the last
      // escape after its fifth byte so the next page needs the full overlap.
      const head = original + '\n{"data":"';
      const base = 9 * 256 * 1024;
      for (const spelling of [MAILBOX_HOST_RECEIPT, encoded, encoded.slice(0, 6) + MAILBOX_HOST_RECEIPT.slice(1)]) {
        const start = base - spelling.length + 1;
        const padding = 'x'.repeat(start - Buffer.byteLength(head));
        const line = head + padding + spelling + '"}\n';
        assert.equal(Buffer.byteLength(line.slice(0, -4)), base);
        fs.writeFileSync(file, line);
        assert.equal(await claudeStoredInputs(projects, sessionId, new Set([{textHash:key}]), () => true),
          undefined, 'a split oversized candidate makes the entire observation incomplete');
      }
      write(record);
      console.log('CLAUDE_ESCAPED_SCAN_OK unrelated=2 duplicate=1 split=3');
    }
    const other = path.join(projects, 'duplicate'); fs.mkdirSync(other);
    fs.copyFileSync(file, path.join(other, path.basename(file)));
    assert.equal(await seen(), false, 'two possible roots');
    fs.renameSync(path.join(other, path.basename(file)), path.join(other, 'other.jsonl'));
    fs.appendFileSync(file, JSON.stringify(record) + '\n');
    assert.equal(await seen(), false, 'duplicate input identity');
    fs.writeFileSync(file, JSON.stringify(record));
    assert.equal(await seen(), false, 'unterminated record');
    fs.copyFileSync(file, watched);
    const before = cc.acp().length;
    cc.unread();
    await until(() => cc.acp().length > before, 5000, 'inspect after hook');
    await bridge.client.close();
    assert.equal(acks().length, 0);
    write(record);
    fs.copyFileSync(file, watched);
    fs.writeFileSync(acpChanged, '');
    bridge = await cc.bridge(sessionId);
    await ready(bridge.client);
    await until(() => presented().length === 2, 5000, 'a changed proof cannot consume the original');
    assert.notEqual(presented()[1].text, text, 'every native submission has its own identity');
    assert.equal(acks().length, 0);
    if (long) {
      const original = journal(path.join(cc.state, sessionId + '.delivery.jsonl'))[0].value as any;
      assert.equal(original.delivery.before.offset, Buffer.byteLength(prefix));
      assert.match(original.delivery.before.stamp, /^[0-9a-f]{64}$/);
      const line = JSON.stringify(record) + '\n';
      const fill = 256 * 1024 - 60;
      const head = JSON.stringify({type:'system', value:''});
      const pad = JSON.stringify({type:'system', value:'y'.repeat(fill - head.length - 1)}) + '\n';
      assert.equal(Buffer.byteLength(pad), fill);
      fs.writeFileSync(watched, prefix + pad + line + noise.repeat(83) + trace
        + (long === 'duplicate' ? JSON.stringify({...record,uuid:randomUUID()}) + '\n' : ''));
    }
    fs.unlinkSync(acpChanged);
    cc.unread();
    if (long === 'duplicate') {
      await until(async () => acks().length > 0 || (await bridge.status()).delivery.state === 'blocked',
        5000, 'duplicate across transcript pages must be reported');
      assert.equal(acks().length, 0, 'an older duplicate outside the recent tail invalidates the apparent receipt');
      assert.equal(presented().length, 2, 'ambiguous input cannot spend another slot');
      assert.match((await bridge.status()).delivery.error, /duplicate/i);
      console.log('PASS Claude history: duplicate outside the last 2 MiB refused without another submission');
      return;
    }
    await until(() => acks().length > 0, 5000, 'the original session reconciles across owner restart');
    assert.deepEqual(acks().map(r => r.params.ack), [['fixture-ack']]);
    assert.ok(cc.acp().some(r => r.method === 'peer_offer_result' && r.response.commits[0]?.status === 'committed'));
    assert.equal(cc.acp().some(r => r.method === 'session/prompt'), false);
    if (!wide && !long) {
      await until(async () => (await bridge.status()).delivery.state === 'idle', 5000, 'finish automatic retirement');
      assert.equal(presented().length, 2);
      const late = await cc.hook('--claude-deliver', {session_id:sessionId, hook_event_name:'FileChanged',
        file_path:cc.spool(sessionId), event:'change'});
      assert.deepEqual(late, {code:0, stdout:'', stderr:''}, 'the earlier durable input retires its unclaimed retry');
      console.log('PASS Claude late hook: native receipt suppresses pending retry after owner reopen');
    }
    const log = fs.readFileSync(path.join(cc.state, sessionId + '.delivery.jsonl'), 'utf8');
    assert.ok(log.includes(key) && !log.includes('fixture-ack') && !log.includes('end-of-fixture'));
    if (long) {
      assert.equal(presented().length, 2);
      console.log('PASS Claude history: older input across a page boundary, no duplicate delivery, one ACK');
    }
    else if (hookBytes) console.log('PASS Claude hook: 98304 bytes, clipped middle refused, one exact ACP ACK');
    else console.log('PASS Claude receipt: complete task input, wrong root, malformed/partial, reopen, rotated proof, one ACP ACK');
  } finally { await bridge.client.close(); }
}

/** The SessionStart hook names the session's spool; the FileChanged hook hands
 * each complete entry over exactly once and ignores every other change. */
async function checkClaudeHooks(): Promise<void> {
  const claude = claudeInstallation('claude-hooks');
  const sessionId = randomUUID(), spool = claude.spool(sessionId);
  const nothing = { code: 0, stdout: '', stderr: '' };
  assert.deepEqual(await claude.hook('--claude-watch', { session_id: sessionId, hook_event_name: 'SessionStart', source: 'startup' }),
    { code: 0, stdout: JSON.stringify({ hookSpecificOutput: { hookEventName: 'SessionStart', watchPaths: [spool] } }) + '\n', stderr: '' });
  assert.equal(fs.readFileSync(spool, 'utf8'), '', 'the watched spool exists before the first delivery');
  if (process.platform !== 'win32') assert.equal(fs.statSync(spool).mode & 0o777, 0o600, 'the spool is private');
  // Claude Code rebuilds its watch list from CwdChanged output on every working-directory change.
  assert.deepEqual(await claude.hook('--claude-watch', { session_id: sessionId, hook_event_name: 'CwdChanged',
    old_cwd: directory, new_cwd: root }),
    { code: 0, stdout: JSON.stringify({ hookSpecificOutput: { hookEventName: 'CwdChanged', watchPaths: [spool] } }) + '\n', stderr: '' },
    'a working-directory change names the same spool again');
  const misplaced = await claude.hook('--claude-watch', { session_id: sessionId, hook_event_name: 'FileChanged' });
  assert.equal(misplaced.code, 1, 'another event gets no watch list it would misread');
  assert.match(misplaced.stderr, /serves the SessionStart and CwdChanged hooks/);
  const other = randomUUID();
  assert.deepEqual(await claude.hook('--claude-watch', { session_id: other }, 'sdk-cli'), nothing, 'a session without an Agent watches nothing');
  assert.ok(!fs.existsSync(claude.spool(other)));
  const changed = (event = 'change', file = spool) => ({ session_id: sessionId, hook_event_name: 'FileChanged', file_path: file, event });
  const deliver = (input: object = changed(), entrypoint?: string) => claude.hook('--claude-deliver', input, entrypoint);
  const entry = (text: string) => fs.appendFileSync(spool, JSON.stringify({ delivery: `${'0'.repeat(64)}:1`, heads: [], text }) + '\n');
  assert.deepEqual(await deliver(), nothing, 'a change without a new entry hands nothing over');
  // Overlapping runs for one change hand each entry over exactly once.
  for (let round = 0; round < 5; round += 1) {
    entry(`delivery ${round} 🧪`);
    const runs = await Promise.all([deliver(), deliver(), deliver()]);
    assert.deepEqual(runs.filter(run => run.code === 2).map(run => run.stderr), [`delivery ${round} 🧪\n`], `round ${round}: one claim`);
    assert.ok(runs.every(run => run.code === 2 || (run.code === 0 && !run.stderr && !run.stdout)), JSON.stringify(runs));
  }
  entry('second'); entry('third');
  fs.appendFileSync(spool, '{"delivery":"partial');
  assert.deepEqual(await deliver(changed('unlink')), nothing, 'a removal hands nothing over');
  assert.deepEqual(await deliver(changed('change', spool + '.cursor')), nothing, 'another path hands nothing over');
  assert.deepEqual(await deliver(changed(), 'sdk-cli'), nothing, 'a session without an Agent hands nothing over');
  assert.deepEqual(await deliver(changed('add')), { code: 2, stdout: '', stderr: 'third\n' },
    'the newest complete new entry, which supersedes the others, and no entry still being written');
  fs.appendFileSync(spool, ':1","heads":[],"text":"completed"}\n');
  assert.deepEqual(await deliver(), { code: 2, stdout: '', stderr: 'completed\n' });
  assert.deepEqual(await deliver(), nothing);
  // Entries of a full text budget, claimed by one run, stay within Claude Code's hook output cap.
  entry('a'.repeat(9_900)); entry('b'.repeat(9_900));
  assert.deepEqual(await deliver(), { code: 2, stdout: '', stderr: 'b'.repeat(9_900) + '\n' });
  // Mailbox offers are not filtered by sender: an allowlist is refused.
  const allowlist = path.join(directory, 'claude-allowlist.json');
  fs.writeFileSync(allowlist, JSON.stringify({ ...JSON.parse(fs.readFileSync(claude.config, 'utf8')), peerPolicy: 'allowlist',
    peers: ['fixture-peer'] }), { mode: 0o600 });
  const refused = await new Promise<{ code: number | null; stderr: string }>(resolve => {
    const child = spawn(process.execPath, [process.argv[2] ?? path.join(root, 'dist/server.cjs'), '--claude-watch', '--config', allowlist],
      { stdio: ['pipe', 'ignore', 'pipe'], env: { ...process.env, CLAUDE_CODE_ENTRYPOINT: 'cli' } });
    let stderr = ''; child.stderr!.on('data', bytes => { stderr += String(bytes); });
    child.on('close', code => resolve({ code, stderr }));
    child.stdin!.end(JSON.stringify({ session_id: sessionId }));
  });
  assert.equal(refused.code, 1);
  assert.match(refused.stderr, /peerPolicy node-namespace/);
}

/** An ACK for one contact invalidates the mixed hook text. Only the
 * remaining contact may appear on the next FileChanged notification. */
async function checkClaudeMixedRetirement(): Promise<void> {
  const cc = claudeInstallation('claude-mixed-retirement', true, 1), sessionId = randomUUID();
  const spool = cc.spool(sessionId), marker = path.join(cc.issuer, 'acp.jsonl');
  fs.writeFileSync(marker + '.two', '');
  fs.writeFileSync(marker + '.no-spans', '');
  const deliveries = () => cc.deliveries(sessionId);
  const hook = () => cc.hook('--claude-deliver', {session_id:sessionId, hook_event_name:'FileChanged',
    file_path:spool, event:'change'});
  const bridge = await cc.bridge(sessionId);
  try {
    await ready(bridge.client);
    cc.unread();
    await until(() => deliveries().length === 1, 5000, 'mixed recovery wake');
    const [batch] = deliveries();
    assert.match(batch.text, /first-only[\s\S]*second-only/);
    assert.equal(batch.heads.length, 2);
    const cut = fs.statSync(spool).size;
    const ack = (token:string) => bridge.client.callTool({name:'scode_inbox',arguments:{ack:[token]}});
    assert.match(toolText(await ack('forged')), /first-only/);
    assert.ok(!fs.existsSync(path.join(spool + '.delivered', '0')), 'an unmatched ACK cannot claim anything');
    assert.match(toolText(await ack('trusted-one')), /second-only/);
    assert.equal(fs.readFileSync(path.join(spool + '.delivered', '0'), 'utf8'), String(cut));
    await until(() => deliveries().length === 2, 5000, 'rebuild pending B from the fresh unread set');
    const next = deliveries()[1];
    assert.match(next.text, /second-only/);
    assert.doesNotMatch(next.text, /first-only/);
    assert.deepEqual(await hook(), {code:2, stdout:'', stderr:next.text + '\n'});
    assert.deepEqual(await hook(), {code:0, stdout:'', stderr:''});
    assert.deepEqual(cc.acp().filter(row => row.method === 'peer_offer_result')
      .flatMap(row => row.response.commits), [{conversation:'conversation',from:0,to:100,status:'committed'}]);
    assert.equal(deliveries().length, 2);
    console.log('PASS Claude mixed hook: unmatched ACK kept both, A retired, only B delivered, no implicit ACK');
  } finally { await bridge.client.close(); }
}

/** Stop the actual bridge while its ACP request is in flight. The hook
 * runs with no owner. It must never expose the old mixed text, even before
 * a successor has the opportunity to inspect the read position. */
async function checkClaudeInterruptedCommit(moved: boolean): Promise<void> {
  const cc = claudeInstallation('claude-interrupted-ack-' + moved, true), sessionId = randomUUID();
  const spool = cc.spool(sessionId), marker = path.join(cc.issuer, 'acp.jsonl');
  const barrier = marker + (moved ? '.hold-refresh' : '.hold-prepare');
  for (const file of [marker + '.two', marker + '.no-spans', marker + '.interrupted-ack', barrier]) fs.writeFileSync(file, '');
  const hook = () => cc.hook('--claude-deliver', {session_id:sessionId, hook_event_name:'FileChanged',
    file_path:spool, event:'change'});
  const deliveries = () => cc.deliveries(sessionId);
  const acks = () => cc.acp().filter(row => row.method === 'peer_offer' && row.params.ack?.length);
  const first = await cc.bridge(sessionId);
  let next: Awaited<ReturnType<typeof cc.bridge>> | undefined;
  try {
    await ready(first.client);
    cc.unread();
    await until(() => deliveries().length === 1, 5000, 'pending mixed wake before interruption');
    const original = fs.readFileSync(spool);
    assert.match(deliveries()[0].text, /first-only[\s\S]*second-only/);
    const lost = first.client.callTool({name:'scode_inbox',arguments:{ack:['trusted-one']}})
      .then(() => false, () => true);
    await until(() => cc.acp().some(row => row.method === (moved ? 'held-refresh' : 'held-prepare')),
      5000, 'ACP reached the requested boundary');
    assert.equal(fs.existsSync(marker + '.retired-one'), moved);
    assert.equal(acks().length, 1);
    process.kill(first.transport.pid!, 'SIGKILL');
    assert.equal(await lost, true, 'no reply reached the original MCP client');
    fs.unlinkSync(barrier);
    assert.deepEqual(await hook(), {code:0, stdout:'', stderr:''}, 'an interrupted ACK must fence the offline hook');
    assert.deepEqual(fs.readFileSync(spool), original);
    if (moved) fs.writeFileSync(marker + '.unknown-frame', '');
    next = await cc.bridge(sessionId);
    await ready(next.client);
    if (moved) {
      await until(() => cc.acp().some(row => row.method === 'unknown_frame'), 5000, 'deferred contact');
      assert.deepEqual(await hook(), {code:0, stdout:'', stderr:''}, 'unknown is not acknowledged');
      assert.equal(deliveries().length, 1);
      assert.ok(!fs.existsSync(spool + '.cursor'));
      fs.unlinkSync(marker + '.unknown-frame');
      cc.unread();
      await until(() => deliveries().length === 2, 5000, 'fresh B after read position confirmation');
      assert.ok(cc.acp().some(row => row.method === 'frame_acknowledged'));
      assert.match(deliveries()[1].text, /second-only/);
      assert.doesNotMatch(deliveries()[1].text, /first-only/);
      assert.deepEqual(fs.readFileSync(spool).subarray(0, original.length), original);
    } else {
      await until(() => !fs.existsSync(path.join(spool + '.delivered','0')), 5000, 'original wake released');
      assert.deepEqual(fs.readFileSync(spool), original, 'no extra submission on a pre-commit crash');
    }
    assert.deepEqual(await hook(), {code:2, stdout:'', stderr:deliveries().at(-1)!.text + '\n'});
    assert.deepEqual(await hook(), {code:0, stdout:'', stderr:''});
    assert.equal(deliveries().length, moved ? 2 : 1);
    assert.equal(acks().length, 1, 'the successor never retries the ACK');
    assert.equal(fs.existsSync(marker + '.retired-two'), false);
    assert.equal(cc.claims().length, 1);
    console.log('PASS Claude interrupted ACK: ' + (moved
      ? 'retired before crash, offline hook silent, unknown held, only B reoffered'
      : 'pre-commit crash, original wake recovered once without a new submission'));
  } finally {
    if (fs.existsSync(barrier)) fs.unlinkSync(barrier);
    await first.client.close().catch(() => {});
    await next?.client.close();
  }
}

/** The bridge delivers an unread frame under its budget: one spool entry per
 * delivery, at most three per key, ten minutes apart, a new key when the
 * session calls a bridge tool, and nothing after the model's acknowledgement. */
async function checkClaudeDelivery(): Promise<void> {
  const claude = claudeInstallation('claude-delivery');
  const sessionId = randomUUID();
  const entries = () => claude.deliveries(sessionId);
  const quiet = async (count: number, failure: string) => { await pause(500); assert.equal(entries().length, count, failure); };
  const bridge = await claude.bridge(sessionId);
  try {
    // No bridge tool has been called yet.
    await until(() => entries().length === 1, 10000, 'an unread frame is delivered once the bridge attaches');
    const [first] = entries();
    assert.equal(first.text, `${MAILBOX_DELIVERY_PROVENANCE}\nPeer body 🧪\n⟦ack fixture-ack⟧`);
    assert.deepEqual(first.heads, [{ conversation: 'conversation', start: 0, deliveryId: 'delivery-one' }]);
    assert.match(first.delivery, /^[0-9a-f]{64}:1$/);
    const offers = claude.acp().filter(row => row.method === 'peer_offer');
    assert.ok(offers.length && offers.every(row => row.params.threadId === sessionId && !row.params.ack),
      'the session is the mailbox thread, and a delivery acknowledges nothing');
    assert.ok(offers[0].params.maxBytes + MAILBOX_DELIVERY_PROVENANCE.length + 1 <= 10000,
      'a delivery fits the hook output Claude Code adds to its context');
    assert.deepEqual(await claude.hook('--claude-deliver', { session_id: sessionId, hook_event_name: 'FileChanged',
      file_path: claude.spool(sessionId), event: 'change' }), { code: 2, stdout: '', stderr: first.text + '\n' });
    claude.advance(9 * 60_000); claude.unread();
    await quiet(1, 'no redelivery within ten minutes');
    claude.flicker(); await pause(200); claude.unread();
    await quiet(1, 'a momentary unread count of zero keeps the ten-minute spacing');
    for (const n of [2, 3]) {
      claude.advance(n === 2 ? 60_000 : 10 * 60_000); claude.unread();
      await until(() => entries().length === n, 5000, `delivery ${n} follows ten minutes after the previous one`);
      assert.deepEqual(entries()[n - 1], { ...first, delivery: first.delivery.replace(/:1$/, `:${n}`) }, 'the same key spends its next number');
    }
    claude.advance(10 * 60_000); claude.unread();
    await quiet(3, 'three deliveries exhaust the key');
    // Reading diagnostics and listing agents must leave the budget exhausted.
    const exhausted = (await bridge.status()).delivery;
    assert.deepEqual(exhausted, { state: 'delivery_exhausted', deliveryId: 'delivery-one', submissions: 3 });
    const listing = await bridge.client.callTool({ name: 'scode_agent_list', arguments: {} });
    assert.equal(listing.isError, false);
    claude.unread();
    await quiet(3, 'status and directory reads must not renew the epoch');
    assert.deepEqual((await bridge.status()).delivery, exhausted);
    const read = await bridge.client.callTool({ name: 'scode_inbox', arguments: {} });
    assert.notEqual(read.isError, true);
    claude.unread();
    await until(() => entries().length === 4, 5000, 'an inbox call renews the epoch');
    const renewed = entries()[3];
    assert.match(renewed.delivery, /^[0-9a-f]{64}:1$/);
    assert.notEqual(renewed.delivery.split(':')[0], first.delivery.split(':')[0], 'a new epoch makes a new key');
    assert.equal(journal(path.join(claude.state, `${sessionId}.delivery.jsonl`)).length, 4, 'each delivery was logged');
    // Only the model's acknowledgement retires the frame.
    const beforeAck = fs.readFileSync(claude.spool(sessionId));
    assert.equal(toolText(await bridge.client.callTool({ name: 'scode_inbox', arguments: { ack: ['fixture-ack'] } })),
      'No unread mailbox frames');
    assert.deepEqual(claude.acp().filter(row => row.method === 'peer_offer_result' && row.response.commits.length)
      .map(row => row.response.commits), [[{ conversation: 'conversation', from: 0, to: 100, status: 'committed' }]]);
    // The first wake was claimed but the three later notifications are
    // still pending. Exercise the actual FileChanged hook after the ACK.
    const late = await claude.hook('--claude-deliver', { session_id:sessionId, hook_event_name:'FileChanged',
      file_path:claude.spool(sessionId), event:'change' });
    assert.deepEqual(late, {code:0, stdout:'', stderr:''}, 'a late hook cannot print the retired manual input');
    assert.deepEqual(fs.readFileSync(claude.spool(sessionId)), beforeAck);
    claude.advance(10 * 60_000); claude.unread();
    await quiet(4, 'an acknowledged frame is not delivered again');
    assert.equal((await bridge.status()).delivery.state, 'idle');
    assert.equal(claude.acp().filter(row => row.method === 'session/prompt').length, 0, 'no turn of the scode session');
    console.log('PASS Claude late hook: explicit ACK suppresses pending copies without rewriting the spool');
  } catch (error) { throw new Error(`${String(error)}\n${bridge.stderr()}`); }
  finally { await bridge.client.close(); }
}

/** Two Claude Code processes on one session: exactly one bridge delivers, and
 * the other takes over when the first is killed. */
async function checkClaudeOwners(): Promise<void> {
  const claude = claudeInstallation('claude-owners');
  const sessionId = randomUUID();
  const entries = () => claude.deliveries(sessionId);
  const owners = path.join(claude.state, `${sessionId}.delivery.owner`);
  const first = await claude.bridge(sessionId);
  let second: Awaited<ReturnType<typeof claude.bridge>> | undefined;
  try {
    await until(() => entries().length === 1, 10000, 'the first bridge delivers');
    second = await claude.bridge(sessionId);
    let standby: Record<string, any> = {};
    const deadline = Date.now() + 10000;
    while (Date.now() < deadline) {
      standby = await second.status();
      if (standby.closed === false) break;
      await pause(50);
    }
    assert.deepEqual(standby.delivery, { state: 'standby', detail: 'another bridge owns this session\'s deliveries',
      owner: first.transport.pid });
    claude.advance(10 * 60_000); claude.unread();
    await until(() => entries().length === 2, 5000, 'the owner delivers again after ten minutes');
    await pause(500);
    assert.equal(entries().length, 2, 'exactly one bridge delivers');
    process.kill(first.transport.pid!, 'SIGKILL');
    await until(() => entries().length === 3, 15000, 'the standing-by bridge takes over from a killed owner');
    await pause(500);
    assert.equal(entries().length, 3);
    assert.equal((await second.status()).delivery.state, 'submitted', 'the new owner continues the same log');
    const generations = fs.readdirSync(owners).filter(name => /^[0-9]+$/.test(name));
    assert.deepEqual(generations, ['2'], 'the takeover created the next claim generation');
    assert.equal(JSON.parse(fs.readFileSync(path.join(owners, '2'), 'utf8')).pid, second.transport.pid);
  } catch (error) { throw new Error(`${String(error)}\n${first.stderr()}\n${second?.stderr() ?? ''}`); }
  finally { await first.client.close().catch(() => {}); await second?.client.close(); }
}

/** Claude Code autojoin: each session enrolls its own claude-<workspace>-<hex> Agent once,
 * resumes it by session id, and receives deliveries through its own spool. */
async function checkClaudeAutojoin(): Promise<void> {
  const claude = claudeInstallation('claude-autojoin');
  const session = async (sessionId: string) => {
    const before = claude.deliveries(sessionId).length;
    const bridge = await claude.bridge(sessionId);
    try {
      await until(() => claude.deliveries(sessionId).length > before, 10000, 'the unread frame reaches this session\'s own spool');
      await pause(200);
      assert.equal(claude.deliveries(sessionId).length, before + 1);
    } catch (error) { throw new Error(`${String(error)}\n${bridge.stderr()}`); }
    finally { await bridge.client.close(); }
  };
  const first = randomUUID(), second = randomUUID();
  await session(first);
  assert.equal(claude.claims().length, 1);
  assert.match(claude.claims()[0].actor, /^claude-[a-z0-9][a-z0-9-]{0,23}-[0-9a-f]{8}$/, 'a Claude Code session enrolls a readable claude-<workspace>-<hex> Agent');
  assert.equal(claude.claims()[0].threadId, first, 'the session id is the native root');
  assert.ok(claude.acp().some(row => row.method === 'initialize' && row.attachment?.actor === claude.claims()[0].actor
    && row.attachment.workspace === path.basename(directory) && row.attachment.frontend === 'Claude Code'),
    'the owned scode is told to label the session as Claude Code in its project');
  await session(first);
  assert.equal(claude.claims().length, 1, 'resuming a session reuses its original Agent and ACP session');
  await session(second);
  assert.equal(claude.claims().length, 2);
  assert.notEqual(claude.claims()[1].actor, claude.claims()[0].actor, 'each session gets its own Agent');
  // A print-mode session has no user to address: no Agent, no tools, no spool.
  const scripted = randomUUID();
  const print = await claude.bridge(scripted, 'sdk-cli');
  try {
    assert.equal(print.client.getServerCapabilities()?.tools, undefined, 'a print-mode session runs without an Agent or tools');
  } finally { await print.client.close(); }
  assert.equal(claude.claims().length, 2, 'a print-mode session enrolls nothing');
  assert.ok(!fs.readdirSync(claude.state).some(file => file.startsWith(scripted)));
  // A session that starts while its Node is unreachable joins once it returns, without a restart.
  const outaged = randomUUID();
  fs.writeFileSync(path.join(claude.issuer, 'outage'), '');
  const outage = await claude.bridge(outaged);
  try {
    const refused = JSON.stringify(await readBridgeStatus(outage.client));
    assert.match(refused, /not_submitted/);
    assert.match(refused, /Not attached to the agent network yet/);
    assert.equal(claude.claims().length, 2, 'an unreachable Node issues nothing');
    fs.rmSync(path.join(claude.issuer, 'outage'));
    await until(() => claude.deliveries(outaged).length === 1, 10000, 'the session attaches in the background and receives its frame');
    assert.equal(claude.claims().length, 3, 'the retried operation issues exactly once');
    assert.match(JSON.stringify(await readBridgeStatus(outage.client)), /fixture-/);
  } catch (error) { throw new Error(`${String(error)}\n${outage.stderr()}`); }
  finally { await outage.client.close(); }
  assert.ok(!fs.readdirSync(claude.state).some(file => file.endsWith('.mcp.json')), 'no derived session config is persisted');
  // The hook names its session through Claude Code's JSON input.
  const changed = { session_id: first, hook_event_name: 'FileChanged', file_path: claude.spool(first), event: 'change' };
  assert.deepEqual(await claude.hook('--claude-deliver', changed, 'sdk-cli'), { code: 0, stdout: '', stderr: '' },
    'a session without an Agent hands nothing over');
  const woke = await claude.hook('--claude-deliver', changed);
  const deliveries = claude.deliveries(first);
  assert.equal(deliveries.length, 2);
  assert.deepEqual(woke, { code: 2, stdout: '', stderr: deliveries[1].text + '\n' },
    'the newer of this session\'s two deliveries wakes it, and none of another session\'s');
}

/** The fixed-session entry supports a fixed set of config keys: a file with any
 * other key is refused before an audit record, an scode or a tool exists. */
async function checkUnsupportedConfigKey(): Promise<void> {
  const config = path.join(directory, 'unsupported-key.json');
  const log = path.join(directory, 'unsupported-key-fixture.jsonl'), auditLog = path.join(directory, 'unsupported-key-audit.jsonl');
  fs.writeFileSync(config, JSON.stringify({ version: 1, scodeArgv: [process.execPath, fixture], workspace: directory,
    acpSessionId: 'same-native-session', auditLog, env: { HYDRA_DIRECT_FIXTURE_JOURNAL: log },
    unsupportedBlock: { setting: 'value' },
  }), { mode: 0o600 });
  const child = spawn(process.execPath, [process.argv[2] ?? path.join(root, 'dist/server.cjs'), '--config', config],
    { stdio: ['ignore', 'pipe', 'pipe'], env: { ...process.env, NODE_PATH: '' } });
  let stdout = '', stderr = '';
  child.stdout!.on('data', bytes => { stdout += String(bytes); });
  child.stderr!.on('data', bytes => { stderr += String(bytes); });
  const code = await new Promise<number | null>(resolve => child.on('close', resolve));
  assert.equal(code, 1, stderr);
  assert.equal(stdout, '');
  assert.ok(stderr.includes(`Error: MCP config ${path.resolve(config)} has the key "unsupportedBlock", which this entry does not support. `
    + 'Nothing is started from this file.'), stderr);
  assert.ok(!fs.existsSync(auditLog) && !fs.existsSync(log), 'a refused config starts no owner and no scode');
}

async function checkNodeBinding(): Promise<void> {
  const actor = 'bound-fixture-actor';
  for (const suffix of ['ok', 'session', 'actor', 'local', 'absent', 'error', 'drift']) {
    const log = path.join(directory, `node-binding-${suffix}.jsonl`);
    const connect = (acpSessionId?: string) => connectScode({
      scodeArgv: [process.execPath, fixture, `node-binding-${suffix}`],
      workspace: directory, acpSessionId, verifyNodeBinding: true,
      env: { HYDRA_DIRECT_FIXTURE_JOURNAL: log },
    });
    const first = await connect();
    try {
      if (suffix === 'drift') {
        await verifyScodeNodeIdentity(first, actor);
        await assert.rejects(listScodeAgents(first), /Invalid advertised native A2A audit/);
        assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/agent_list').length, 1);
        continue;
      }
      if (suffix !== 'ok') {
        await assert.rejects(verifyScodeNodeIdentity(first, suffix === 'actor' ? 'other' : actor),
          suffix === 'error' ? /credential refused/ : /Node binding|authenticated Node context/);
      } else {
        await verifyScodeNodeIdentity(first, actor);
      }
      assert.equal(journal(log).filter(row => row.method === 'binding').length, 1);
      assert.ok(!journal(log).some(row => row.method === '_sudocode/a2a/agent_list'));
    } finally { await first.close(); }
    if (suffix !== 'ok') continue;
    const loaded = await connect(first.sessionId);
    try {
      await verifyScodeNodeIdentity(loaded, actor);
      const proofs = journal(log).filter(row => row.method === 'binding');
      assert.equal(proofs.length, 2);
      assert.ok(proofs.every(row => row.sessionId === first.sessionId));
      assert.deepEqual(proofs[1].request, { version: 1 });
      for (const extra of [{ activeOnly: true }, { activeOnly: false }, { active_only: true }]) {
        await assert.rejects(listScodeAgents(loaded, extra as never), /Unknown/);
      }
      assert.ok(!journal(log).some(row => row.method === '_sudocode/a2a/agent_list'));
      const listing = await listScodeAgents(loaded);
      assert.ok(listing.isError);
      assert.equal(listing.content, 'presence unavailable');
      await verifyScodeNodeIdentity(loaded, actor);
      assert.deepEqual(journal(log).filter(row => row.method === '_sudocode/a2a/agent_list')
        .map(row => row.input), [{ sessionId: first.sessionId }]);
      assert.equal(loaded.closed, false);
      assert.ok(!journal(log).some(row => ['session/prompt','_sudocode/a2a/send'].includes(String(row.method))));
    } finally { await loaded.close(); }
  }
}

async function checkDirectHelper(): Promise<void> {
  // The same public helper rejects injected fields even outside the MCP schema.
  const log = path.join(directory, 'helper-fixture.jsonl');
  const connection = await connectScode({ scodeArgv: [process.execPath, fixture], workspace: directory,
    acpSessionId: 'helper-native', env: { HYDRA_DIRECT_FIXTURE_JOURNAL: log }, closeTimeoutMs: 200,
  });
  try {
    await assert.rejects(sendScodeMessage(connection, { to: 'peer', message: 'text', sender: 'other' } as never), /Unknown/);
    await assert.rejects(sendScodeMessage(connection, { to: 'peer', message: 'text' } as never), /summary/);
    await assert.rejects(sendScodeMessage(connection, { to: 'peer', message: '', summary: 'empty' }), /nonempty/);
    for (const fields of invalidSendFields) {
      await assert.rejects(sendScodeMessage(connection, { ...ordinary, ...fields } as never),
        (error: Error & {outcome?: string}) => error.outcome === 'not_submitted');
    }
    await assert.rejects(listScodeAgents(connection, {activeOnly:true} as never), /Unknown/);
    assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/agent_list').length, 0);
    assert.equal(journal(log).filter(row => row.method === '_sudocode/a2a/send').length, 0);
    const first = await sendScodeMessage(connection, { to: 'framed-peer', message: '零模型 🧪\0\n', summary: 'unicode' });
    const second = await sendScodeMessage(connection, { summary: 'unicode', message: '零模型 🧪\0\n', to: 'framed-peer' });
    assert.equal(scodeNativeA2aAudit(first)?.requestedInputSha256,
      '0334c65da7a90862a0effaa48677950e6f4c17a5b36f05b8939b9a4bc5c3f3aa');
    assert.equal(scodeNativeA2aAudit(first)?.requestedInputSha256, scodeNativeA2aAudit(second)?.requestedInputSha256);
  } finally { await connection.close(); }
}

async function main(): Promise<void> {
  const sample = {uri: BRIDGE_STATUS_URI, mimeType: 'application/json', text: '{"closed":false}'};
  for (const contents of [[], [sample, sample], [{...sample, uri: 'scode://other/status'}],
      [{...sample, mimeType: 'text/plain'}], [{...sample, blob: 'e30='}],
      [{...sample, text: '[]'}], [{...sample, text: 'null'}]]) {
    await assert.rejects(readBridgeStatus({readResource: async () => ({contents})}), /Invalid bridge status/);
  }
  // A focused regression control can supply the previous bridge executable.
  // Normal source and portable-package acceptance still run every case below.
  if (process.argv[3] !== undefined) {
    if (process.argv[3] === '--case=direct') {
      for (const scenario of ['normal', 'delivery', 'legacy-delivery', 'task']) await checkMcp(scenario);
      await checkDirectHelper();
      console.log('DIRECT_A2A_INPUT_OK schema=2 strict=1 audit=matched');
      return;
    }
    if (process.argv[3] === '--case=ranges') { await checkClaudeRanges(); return; }
    if (process.argv[3] === '--case=split-peers') { await checkClaudeProgress('split-peers'); return; }
    if (process.argv[3] === '--case=late-refresh') { await checkClaudeProgress('late-refresh'); return; }
    if (process.argv[3] === '--case=receipt-loss') {
      await checkClaudeProgress('receipt-loss');
      await checkClaudeProgress('receipt-suffix');
      await checkClaudeDelivery();
      await checkClaudeMixedRetirement();
      await checkClaudeInterruptedCommit(true);
      await checkClaudeInterruptedCommit(false);
      await checkClaudeConsumption();
      return;
    }
    if (process.argv[3] === '--case=host-profile') { await checkClaudeNativeProfile(); return; }
    if (process.argv[3] === '--case=torn') { await checkClaudeProgress('torn'); return; }
    if (process.argv[3] === '--case=fragments') { await checkClaudeProgress('fragments'); return; }
    if (process.argv[3] === '--case=windowed') { await checkClaudeProgress('windowed'); return; }
    if (process.argv[3] === '--case=burst') { await checkClaudeProgress('burst'); return; }
    if (process.argv[3] === '--case=unstable') { await checkClaudeProgress('unstable'); return; }
    if (process.argv[3] === '--case=early') { await checkClaudeProgress('early'); return; }
    if (process.argv[3] === '--case=independent') { await checkClaudeProgress('independent'); return; }
    if (process.argv[3] === '--case=duplicate' || process.argv[3] === '--case=buried') {
      await checkClaudeConsumption(false, false, process.argv[3] === '--case=duplicate' ? 'duplicate' : 'buried');
      return;
    }
    assert.equal(process.argv[3], '--case=delayed-initialize');
    await checkMcp('delayed-initialize');
    return;
  }
  await checkNodeBinding();
  await checkUnsupportedConfigKey();
  await checkClaudeHooks();
  await checkClaudeDelivery();
  await checkClaudeMixedRetirement();
  await checkClaudeInterruptedCommit(true);
  await checkClaudeInterruptedCommit(false);
  await checkClaudePendingRecovery();
  await checkClaudeNativeProfile();
  await checkClaudeRanges();
  await checkClaudeProgress('independent');
  await checkClaudeProgress('split-peers');
  await checkClaudeProgress('late-refresh');
  await checkClaudeProgress('receipt-loss');
  await checkClaudeProgress('receipt-suffix');
  await checkClaudeProgress('unstable');
  await checkClaudeProgress('early');
  await checkClaudeProgress('burst');
  await checkClaudeProgress('windowed');
  await checkClaudeProgress('fragments');
  await checkClaudeProgress('torn');
  await checkClaudeConsumption();
  await checkClaudeConsumption(true);
  await checkClaudeConsumption(true, true);
  await checkClaudeConsumption(true, false, undefined, 98304);
  await checkClaudeConsumption(true, false, undefined, 98305);
  await checkClaudeConsumption(false, false, 'duplicate');
  await checkClaudeConsumption(false, false, 'buried');
  await checkClaudeOwners();
  await checkClaudeAutojoin();
  for (const scenario of ['normal', 'packaged', 'delivery', 'legacy-delivery', 'task', 'legacy', 'missing-method', 'remote-invalid-params',
    'typed-refusal', 'typed-unknown', 'unadvertised-refusal', 'bad-refusal', 'old-refusal-code', 'bad-audit', 'flipped-is-error', 'loss', 'cold-recovery', 'delayed-initialize', 'closing-initialize', 'malformed']) await checkMcp(scenario);
  await checkDirectHelper();

  console.log('PASS scode MCP: exact direct calls, one owner, no prompt fallback, strict inputs, response loss, audit, same-session recovery and Claude Code mailbox delivery');
}
void main().catch(error => { console.error(error); process.exitCode = 1; }).finally(() => {
  // The smoke created and owns this exact disposable directory.
  assert.equal(path.dirname(directory), path.resolve(os.tmpdir()));
  assert.ok(path.basename(directory).startsWith('scode-acp-mcp-'));
  fs.rmSync(directory, { recursive: true, force: true });
});
