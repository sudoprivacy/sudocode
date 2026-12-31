// Cross-node continuation of streamHostIntegration. The two existing actors
// are private to this fixture. Never discover, enroll or resume a user root.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { randomUUID, createHash } = require('node:crypto');
const { spawn, spawnSync } = require('node:child_process');
const { once } = require('node:events');

const write = (file, value) => fs.writeFileSync(file, JSON.stringify(value), {flag:'wx', mode:0o600});
const read = file => JSON.parse(fs.readFileSync(file));
const digest = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const driver = (python, file) => JSON.stringify([python, '-B', path.join(__dirname, file)]);

if (require.main === module) {
  assert.equal(process.platform, 'win32');
  const settings = read(process.argv[2]);
  const { python, codexExe, claudeExe, temp } = settings;
  assert.equal(digest(codexExe), settings.codexHash);
  assert.equal(digest(claudeExe), settings.claudeHash);
  const output = fs.mkdtempSync(path.join(temp, 'pair-'));
  const file = path.join(output, 'pair.json');
  const scenario = process.argv[5] ?? 'host-pair';
  const tools = scenario === 'host-tools', roundTrip = scenario === 'host-roundtrip';
  const message = (roundTrip ? 'Native Codex → Claude 正文 ' : 'Native Codex → offline peer ') + randomUUID();
  write(file, {...settings, ...JSON.parse(process.argv[3]), message, roundTrip});
  const test = spawnSync(process.execPath, [path.join(__dirname, '../nativeCodexMailbox.cjs'),
    '--case', scenario, '--pair-file', file, '--codex', codexExe,
    '--explicit-private-socket', '--temp-root', temp, '--output', output,
    '--driver', driver(python, 'nativeCodexTui.windows.py'),
    '--process-probe', driver(python, 'nativeWindowsProcess.py')],
    {stdio:'inherit', env:{...process.env, PYTHONUTF8:'1'}});
  if (test.error) throw test.error;
  const result = path.join(output, 'receipt.json');
  const r = read(result);
  console.log('NATIVE_PAIR_EVIDENCE', JSON.stringify({sha256:digest(result), status:r.status,
    nativeVersion:r.nativeVersion, stages:r.stages, cleanup:r.cleanup, pair:r.pair, tools:r.nativeTools}));
  if (r.firstFailure) console.error(r.firstFailure.slice(0, 1800));
  if ((tools || roundTrip) && test.status !== 0) {
    if (r.endpointFailure) console.error(r.endpointFailure.slice(0, 800));
    console.error('Native send diagnostic', r.nativeStderr?.slice(-900), r.tuiStderr?.slice(-300));
  }
  assert.equal(test.status, 0);
  assert.equal(r.status, tools ? 'PASS_NATIVE_CODEX_TOOLS' : roundTrip ? 'PASS_NATIVE_ROUNDTRIP' : 'PASS_NATIVE_PAIR');
  assert.equal(r.inputs[codexExe], settings.codexHash);
  assert.match(r.nativeVersion, /0\.174\.0/);
  assert(r.explicitPrivateSocket && !r.liveEndpointUsed && !r.liveConfigChanged);
  assert(r.cleanup.length >= 3 && r.cleanup.every(row => row.joined));
  if (tools || roundTrip) {
    assert(r.cleanup.some(row => row.label === 'packaged-sdk-owner'));
    assert.deepEqual(r.nativeTools.completed, ['agent_list', 'send']);
  }
  if (tools) {
    write(process.argv[4], {message});
  } else {
    assert(r.pair.claudeJoined && r.pair.claudeToolResult);
    if (roundTrip) {
      assert(r.pair.reverseStored && r.pair.thread === r.nativeTools.threadId);
      assert(r.pair.completedTurn && r.pair.completedTurn !== r.nativeTools.turn);
    } else assert(r.pair.codexCommitted);
    assert(r.pair.claudeCommitted && Number.isSafeInteger(r.pair.claudeAcpExit));
    write(process.argv[4], {exitCode:r.pair.claudeAcpExit});
  }
}

// A live thread/read loads history before sampling the running state. If
// the turn ends in between, Codex can project the earlier in-progress row
// as interrupted. Observe idle *before* asking for history, then require a
// completed row on this exact turn. Never retry a terminal interruption.
async function completedNativeTurn(native, threadId, turnId) {
  const {thread: live} = await native.request('thread/read', {threadId, includeTurns:false});
  assert.equal(live.id, threadId);
  if (live.status.type === 'active') return false;
  assert.equal(live.status.type, 'idle');
  const {thread} = await native.request('thread/read', {threadId, includeTurns:true});
  assert.equal(thread.id, threadId);
  const turn = thread.turns.find(t => t.id === turnId);
  if (!turn || turn.status === 'inProgress') return false;
  assert.equal(turn.status, 'completed');
  assert.equal(thread.status.type, 'idle');
  assert.equal(thread.turns.at(-1).id, turnId);
  return {threadId, turnId, before:live.status.type, after:thread.status.type, status:turn.status};
}
exports.completedNativeTurn = completedNativeTurn;

// A separate root takes the same private actor after both original receivers
// have joined. Only the native model endpoint issues tool calls. There is no
// direct SDK send, app-server tool RPC, fake ACP or enrollment in this case.
exports.prepareSend = async ({config, root, work, threadId, receipt, sdkRuntime, library, lines, wait, stage}) => {
  const {connectScode, verifyScodeNodeIdentity, prepareExistingCodexBinding, readCodexOwnerStatus} = require(library);
  const {scodeArgv, codex, claude, message} = config;
  const profile = {scodeArgv, workspace:codex.workspace, env:{...codex.env,
    SUDOCODE_EXPERIMENT_VFS_PEER_STREAMS:'1', ANTHROPIC_AUTH_TOKEN:null, ANTHROPIC_BASE_URL:null}};
  const configFile = path.join(root, 'existing-scode.json');
  const seed = await connectScode({...profile, verifyNodeBinding:true, onPeerUnread() {}});
  const acpSessionId = seed.sessionId;
  try {
    await seed.request('session/setPermissionMode', {sessionId:acpSessionId, permissionMode:'workspace-write'});
    await verifyScodeNodeIdentity(seed, codex.actor);
    write(configFile, {...profile, acpSessionId});
  } finally {
    await seed.close();
    await seed.exited;
  }
  const prepared = await prepareExistingCodexBinding(sdkRuntime, {
    threadId, workspace:work, actor:codex.actor, configFile, acpSessionId,
  });
  assert(prepared.prepared && !prepared.startedAgent);
  receipt.scope = 'Stock Codex TUI with packaged MCP, real ACP and cross-node actors. Private loopback model.';
  const proof = receipt.nativeTools = {threadId, acpSessionId, modelRequests:[], completed:[]};
  const commands = () => lines(read(sdkRuntime).auditLog).filter(row => row.provenance === 'external-command');
  const prompt = 'Discover the private peer and send the fixture message. ' + randomUUID();
  const names = ['scode_agent_list','scode_send'];
  const trace = ['call_native_directory','call_native_send'];
  let armed = false;
  stage('private-actor-imported-before-cold-resume');
  return {
    respond(value, observation, strings) {
      if (!armed || value.client_metadata?.thread_id !== threadId) return;
      assert(value.input.some(item => item.role === 'user' && item.content?.some(part => part.text === prompt)));
      const namespace = value.tools.find(entry => entry.type === 'namespace' && entry.name === 'mcp__nexus_scode');
      const prefix = 'mcp__nexus_scode__';
      const exposed = namespace ? namespace.tools.map(t => t.name)
        : value.tools.filter(t => t.name?.startsWith(prefix)).map(t => t.name.slice(prefix.length));
      assert.deepEqual(exposed.sort(), names);
      assert.equal(observation.nativePid, receipt.nativePid);
      const step = proof.modelRequests.length;
      assert(step <= 2, 'Unexpected model retry or extra native call');
      proof.modelRequests.push(observation.sha256);
      if (step) {
        const outputs = value.input.filter(item => item.type === 'function_call_output' && item.call_id === trace[step-1]);
        assert.equal(outputs.length, 1);
        const rows = commands();
        assert.equal(rows.length, 2 * step);
        const [request, result] = rows.slice(-2);
        const method = names[step-1].slice('scode_'.length);
        assert.equal(request.phase, 'requested');
        assert.equal(result.phase, 'returned');
        assert.equal(request.id, result.id);
        assert.equal(result.isError, false, 'MCP failure: ' + strings(outputs[0].output).join(' ').slice(0, 300));
        for (const row of [request, result]) {
          assert.equal(row.nativeThreadId, threadId);
          assert.equal(row.method, method);
          assert.equal(row.sessionId, acpSessionId);
        }
        assert.equal(result.nativeAudit.actor, codex.actor);
        assert.equal(result.nativeAudit.tool, method);
        if (step === 1) assert(strings(outputs[0].output).some(text => text.includes(claude.actor)), 'Missing target in real directory');
        proof.completed.push(method);
      }
      if (step === 2) { armed = false; return; }
      return {type:'function_call', id:'fc_native_'+step, call_id:trace[step],
        ...(namespace ? {namespace:namespace.name} : {}), name:(namespace ? '' : prefix) + names[step],
        arguments:JSON.stringify(step ? {to:claude.actor, summary:config.roundTrip ? 'Native round trip' : 'Offline native proof', message} : {})};
    },
    async verify(native, thread, failure) {
      const inventory = await native.request('mcpServerStatus/list', {threadId, serverName:'nexus_scode', detail:'full'});
      assert.equal(inventory.data.length, 1);
      assert.equal(inventory.data[0].runtimeStatus, 'connected');
      proof.tools = Object.keys(inventory.data[0].tools).sort();
      assert.deepEqual(proof.tools, names);
      await wait(async () => {
        if (failure()) throw new Error(String(failure()));
        const status = await readCodexOwnerStatus(sdkRuntime);
        const agent = status.agents.find(row => row.threadId === thread.id);
        if (agent?.error) throw new Error(agent.error);
        if (!agent?.receiverAttached) return false;
        assert.equal(agent.actor, codex.actor);
        return agent.state === 'connected';
      }, 18000, 'Real Codex owner and original ACP session');
      assert.equal(commands().length, 0);
      stage('native-two-tools-with-live-receiver');
      armed = true;
      const started = await native.request('turn/start', {threadId, input:[{type:'text', text:prompt}]});
      proof.turn = started.turn.id;
      await wait(async () => {
        if (failure()) throw new Error(String(failure()));
        if (proof.completed.length < names.length) return false;
        proof.completion = await completedNativeTurn(native, threadId, proof.turn);
        return proof.completion;
      }, 30000, 'Model-directed native list and send');
      assert.deepEqual(proof.completed, ['agent_list', 'send']);
      assert.equal(commands().length, 4);
      assert.equal(receipt.requests.filter(r => r.method === 'turn/start').length, 1);
      assert(!receipt.requests.some(r => ['thread/queue/add', 'mcpServer/tool/call'].includes(r.method)));
      stage('native-directory-and-send-returned-to-original-model');
    },
  };
};

// Let the two packaged bridges perform every send, submission and ACK. The
// observer starts only the outbound user turn and reads the same thread back.
// The caller independently reclaims both VFS seats after these processes exit.
async function exchange({roundTrip, native, thread, receipt, library, internals, wait, stage, check,
  child, observed, reverse, config}) {
  const {toolProof, failure, sdkRuntime, lines} = roundTrip;
  const {readCodexMailboxSnapshot, MAILBOX_HOST_RECEIPT, journalHash} = require(internals);
  const {readCodexOwnerStatus} = require(library);
  const {pair, nativeTools} = receipt;
  const runtime = read(sdkRuntime);
  const journal = path.join(runtime.stateDirectory, thread.id + '.callback.jsonl.wake.jsonl');
  const slots = () => lines(journal).map(row => row.value);
  const original = async () => {
    check();
    if (failure()) throw new Error(String(failure()));
    const status = await readCodexOwnerStatus(sdkRuntime);
    const agent = status.agents.find(a => a.threadId === thread.id);
    assert(agent?.receiverAttached && agent.state === 'connected', agent?.error ?? agent?.state);
    assert.equal(agent.actor, config.codex.actor);
    assert.equal(agent.receiver.sessionId, nativeTools.acpSessionId);
    return agent;
  };
  await toolProof.verify(native, thread, failure);
  await wait(() => { check(); return observed('CLAUDE_NATIVE_INPUT_OBSERVED'); }, 40000, 'Claude received the native send');
  const idle = await readCodexMailboxSnapshot(native, thread.id);
  assert(idle.loaded && idle.idle && idle.queueEmpty && idle.newestTurn === nativeTools.turn);
  assert.deepEqual(slots(), []);
  const receiver = (await original()).receiver;
  stage('original-codex-idle-after-claude-received');
  child.stdin.write('reply\n');
  await wait(() => { check(); return observed('CLAUDE_NATIVE_TOOL_OK') && slots().length; },
    50000, 'Claude MCP reply and automatic Codex submission');
  pair.claudeToolResult = true;
  const [slot] = slots();
  assert.equal(slot.key.conversation, config.claude.actor);
  assert.equal(slot.key.epoch, nativeTools.turn);
  assert.equal(slot.n, 1);
  assert.equal(slot.delivery.afterTurn, nativeTools.turn);
  assert.equal(slot.delivery.inTurn, undefined);
  assert.equal(slot.delivery.receipts.length, 1);
  const id = slot.clientId;
  let stored;
  await wait(async () => {
    check();
    stored = await readCodexMailboxSnapshot(native, thread.id, undefined, new Map([[id, nativeTools.turn]]));
    return stored.idle && stored.queueEmpty && stored.newestTurn !== nativeTools.turn && stored.storedInputs?.has(id);
  }, 30000, 'Original thread stored reply on its own new turn');
  assert.equal(stored.storedInputs.get(id), slot.delivery.textHash);
  assert(!stored.ambiguousInputs.has(id) && !stored.missingBoundaries.has(id));
  const turns = await native.request('thread/turns/list',
    {threadId:thread.id, limit:100, sortDirection:'desc', itemsView:'notLoaded'});
  assert.equal(turns.nextCursor, null);
  assert.deepEqual(turns.data.slice(0,2).map(t => [t.id, t.status]),
    [[stored.newestTurn, 'completed'], [nativeTools.turn, 'completed']]);
  const items = await native.request('thread/items/list',
    {threadId:thread.id, turnId:stored.newestTurn, sortDirection:'asc', limit:20});
  assert.equal(items.nextCursor, null);
  const inputs = items.data.map(row => row.item).filter(i => i.type === 'userMessage');
  assert.equal(inputs.length, 1);
  assert.equal(inputs[0].clientId, id);
  const text = inputs[0].content[0].text;
  assert.equal(journalHash(text), slot.delivery.textHash);
  assert(text.startsWith(MAILBOX_HOST_RECEIPT + '\n') && text.includes(reverse) && !text.includes('scode_inbox'));
  const delivered = receipt.modelRequests.filter(row => {
    if (row.nativePid !== receipt.nativePid || !row.file) return false;
    const call = read(row.file);
    return call.client_metadata?.thread_id === thread.id &&
      call.input.some(item => item.role === 'user' && item.content?.some(part => part.text === text));
  });
  assert.equal(delivered.length, 1);
  const tools = read(delivered[0].file).tools.flatMap(t => t.name === 'mcp__nexus_scode'
    ? t.tools.map(q => q.name) : t.name?.startsWith('mcp__nexus_scode__')
      ? [t.name.slice('mcp__nexus_scode__'.length)] : []);
  assert.deepEqual(tools.sort(), nativeTools.tools);
  await wait(async () => {
    const agent = await original();
    assert.equal(agent.receiver.pid, receiver.pid);
    return ['waiting','idle'].includes(agent.mailbox.state) && observed('CLAUDE_NATIVE_COMMITTED');
  }, 78000, 'Original packaged owners reconcile both histories');
  assert.deepEqual(slots(), [slot]);
  assert.equal(receipt.requests.filter(r => r.method === 'turn/start').length, 1);
  assert(!receipt.requests.some(r => ['thread/queue/add','turn/steer','mcpServer/tool/call'].includes(r.method)));
  assert.equal(lines(runtime.auditLog).filter(r => r.provenance === 'external-command').length, 4);
  Object.assign(pair, {claudeCommitted:true, reverseStored:true, completedTurn:stored.newestTurn,
    inputHash:journalHash(text), modelSha256:delivered[0].sha256, receiverPid:receiver.pid, submissions:slots().length});
  stage('both-native-models-observed-one-automatic-return');
}

exports.verify = async ({config, root, thread, before, native, receipt, library, internals, wait, bounded, stage, attach, roundTrip}) => {
  const {connectScode, verifyScodeNodeIdentity, sendScodeMessage, codexMailboxAdmission} = require(library);
  const {openCodexMailboxOwner, readCodexMailboxSnapshot, bindProfile, writeBinding,
    canonicalWorkspace, journalHash, MAILBOX_HOST_RECEIPT} = require(internals);
  const {scodeArgv, codex, claude, python, claudeExe, gitbash} = config;
  const dir = path.join(root, 'cc'), project = path.join(dir, 'project'), state = path.join(dir, 'state');
  const bindings = path.join(state, 'bindings'), sid = randomUUID();
  const journal = path.join(root, 'codex-wake.jsonl');
  fs.mkdirSync(bindings, {recursive:true});
  fs.mkdirSync(project);
  const pair = receipt.pair = {thread:thread.id, priorTurn:before.epoch, claudeSession:sid,
    scodeSha256:digest(scodeArgv[0]), claudeSha256:config.claudeHash, ...(!roundTrip && {wakes:0, commits:0})};
  const forward = roundTrip ? config.message : 'Forward 正文 ' + randomUUID(), reverse = 'Reverse 回信 ' + randomUUID();
  const errors = [];
  const profile = host => ({scodeArgv, workspace:host.workspace, env:{...host.env,
    SUDOCODE_EXPERIMENT_VFS_PEER_STREAMS:'1', ANTHROPIC_AUTH_TOKEN:null, ANTHROPIC_BASE_URL:null}});
  let wire, owner, child, joined, output = '';
  const stop = async connection => {
    await connection.close();
    await connection.exited;
  };
  // Bootstrap the private ACP session using the same authenticated Node
  // profile. Close it before Claude's packaged bridge takes the receiver.
  const seed = await connectScode({...profile(claude), verifyNodeBinding:true, onPeerUnread() {}});
  try {
    await seed.request('session/setPermissionMode', {sessionId:seed.sessionId, permissionMode:'workspace-write'});
    await verifyScodeNodeIdentity(seed, claude.actor);
    const existing = {...profile(claude), acpSessionId:seed.sessionId};
    const configFile = path.join(dir, 'profile.json');
    write(configFile, existing);
    const binding = {version:2, origin:'existing', operationId:randomUUID(), threadId:sid, actor:claude.actor,
      workspace:project, canonicalWorkspace:canonicalWorkspace(project), configFile, state:'ready'};
    bindProfile(binding, existing);
    await writeBinding(bindings, binding, true);
  } finally { await stop(seed); }
  write(path.join(dir, 'bridge.json'), {version:2, mode:'claude-autojoin', stateDirectory:state,
    auditLog:path.join(dir, 'audit.jsonl'), peerPolicy:'node-namespace',
    enrollmentArgv:[process.execPath, '-e', 'process.exit(1)']});
  write(path.join(dir, 'launch.json'), {sid, cli:claudeExe, gitbash, node:process.execPath, waitForIdle:!!roundTrip,
    acpSession:seed.sessionId, forward, reverse, target:codex.actor, scode:scodeArgv[0]});
  const check = () => {
    if (child?.exitCode != null || child?.signalCode) throw new Error('Claude driver ended before native handoff');
    if (errors.length) throw new Error(errors.join('\n'));
    if (owner?.status().state === 'blocked') throw new Error(owner.status().error);
  };
  const startDirectOwner = async () => {
    wire = await connectScode({...profile(codex), verifyNodeBinding:true,
      onPeerUnread(event) {
        if (event.unread > 0) { pair.wakes++; void owner?.evaluate('event'); }
      },
      onError(error) { errors.push(String(error)); },
      onProtocol(direction, message) {
        if (direction !== 'incoming') return;
        for (const row of message.result?.commits ?? []) if (row.status === 'committed') pair.commits++;
      }});
    await wire.request('session/setPermissionMode', {sessionId:wire.sessionId, permissionMode:'workspace-write'});
    await verifyScodeNodeIdentity(wire, codex.actor);
    owner = await openCodexMailboxOwner({actor:codex.actor, threadId:thread.id, connection:wire,
      wakeJournal:journal, native, manualInbox:false, admission:codexMailboxAdmission()});
    attach(owner);
    await owner.evaluate('event');
    assert.equal((await owner.mailbox.inspect()).unread, 0);
    assert.equal(pair.wakes, 0);
    stage('native-pair-stock-codex-ready');
  };
  try {
    if (!roundTrip) await startDirectOwner();
    child = spawn(python, ['-B', path.join(__dirname, 'nativeClaudePair.windows.py'), dir],
      {stdio:['pipe','pipe','inherit'], env:{...process.env, PYTHONUTF8:'1'}});
    joined = once(child, 'close');
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', value => { output += value; process.stdout.write(value); });
    child.stdin.on('error', error => { errors.push(String(error)); });
    await wait(() => { check(); return output.includes('CLAUDE_NATIVE_READY'); }, 85000, 'Claude native ready');
    const idle = await readCodexMailboxSnapshot(native, thread.id);
    assert(idle.loaded && idle.idle && idle.queueEmpty && idle.newestTurn === before.newestTurn);
    if (roundTrip) {
      await exchange({roundTrip, native, thread, receipt, library, internals, wait, stage, check,
        child, observed:marker => output.includes(marker), reverse, config});
      return;
    }
    const result = await sendScodeMessage(wire, {to:claude.actor, summary:'Native pair', message:forward});
    assert.equal(result.isError, false, result.content);
    stage('native-pair-sdk-send');
    // Observe only. The real ACP notification, never a test poll of the
    // mailbox, must initiate queue/add. No turn/start or model ACK.
    const submissions = () => receipt.requests.filter(r => r.method === 'thread/queue/add');
    await wait(() => { check(); return output.includes('CLAUDE_NATIVE_TOOL_OK') && submissions().length; },
      50000, 'Claude stored input, MCP reply and event-driven Codex wake');
    assert(pair.wakes > 0);
    assert.equal(submissions().length, 1);
    const {input, clientUserMessageId:id, threadId} = submissions()[0].params;
    assert.equal(threadId, thread.id);
    const text = input[0].text;
    assert(text.startsWith(MAILBOX_HOST_RECEIPT + '\n') && text.includes(reverse));
    assert(!text.includes('scode_inbox'));
    pair.claudeToolResult = true;
    stage('native-pair-unsolicited-reply');
    // A read-only app-server observer need not be subscribed to this TUI's
    // turns. The production wake owner also reconciles on its recovery tick.
    await wait(() => { check(); return pair.commits > 0; }, 78000, 'Codex committed receipt');
    const stored = await readCodexMailboxSnapshot(native, thread.id, undefined, new Map([[id, before.newestTurn]]));
    assert(stored.idle && stored.queueEmpty && stored.newestTurn !== before.newestTurn);
    assert.equal(stored.storedInputs?.get(id), journalHash(text));
    assert(!stored.ambiguousInputs?.has(id) && !stored.missingBoundaries?.has(id));
    assert(receipt.modelRequests.some(row => {
      if (row.nativePid !== receipt.nativePid || !row.file) return false;
      const call = read(row.file);
      return call.client_metadata?.thread_id === thread.id &&
        call.input.some(item => item.role === 'user' && item.content?.some(part => part.text === text));
    }), 'The exact queue submission must reach this original thread model');
    assert.equal(submissions().length, 1);
    assert.equal(pair.commits, 1);
    assert.equal((await owner.mailbox.inspect()).unread, 0);
    assert.equal(receipt.requests.filter(r => r.method === 'turn/start').length, 0);
    const rows = fs.readFileSync(journal, 'utf8').trim().split('\n').map(line => JSON.parse(line).value);
    assert.deepEqual(rows.map(row => [row.clientId,row.n,row.delivery.textHash]), [[id,1,journalHash(text)]]);
    pair.completedTurn = stored.newestTurn;
    pair.inputHash = journalHash(text);
    pair.codexCommitted = true;
    await wait(() => { check(); return output.includes('CLAUDE_NATIVE_COMMITTED'); }, 18000, 'Claude receipt');
    pair.claudeCommitted = true;
    stage('native-pair-committed-on-native-history');
  } finally {
    pair.owner = owner?.status();
    try {
      if (child) {
        if (child.exitCode == null && !child.signalCode) child.stdin.end('close\n');
        const [code, signal] = await bounded(joined, 42000, 'Claude driver join');
        const exit = /^CLAUDE_NATIVE_ACP_EXIT (\d+)\r?$/m.exec(output);
        if (exit) pair.claudeAcpExit = Number(exit[1]);
        pair.claudeJoined = code === 0 && !signal && output.includes('CLAUDE_NATIVE_JOINED');
        if (!pair.claudeJoined && (pair.codexCommitted || pair.reverseStored)) throw new Error('Claude did not join normally');
      }
    } finally {
      attach(undefined);
      try { await owner?.close(); } finally { if (wire) await stop(wire); }
    }
  }
};
