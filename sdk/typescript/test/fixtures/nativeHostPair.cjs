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
  write(file, {...settings, ...JSON.parse(process.argv[3])});
  const test = spawnSync(process.execPath, [path.join(__dirname, '../nativeCodexMailbox.cjs'),
    '--case', 'host-pair', '--pair-file', file, '--codex', codexExe,
    '--explicit-private-socket', '--temp-root', temp, '--output', output,
    '--driver', driver(python, 'nativeCodexTui.windows.py'),
    '--process-probe', driver(python, 'nativeWindowsProcess.py')],
    {stdio:'inherit', env:{...process.env, PYTHONUTF8:'1'}});
  if (test.error) throw test.error;
  const result = path.join(output, 'receipt.json');
  const r = read(result);
  console.log('NATIVE_PAIR_EVIDENCE', JSON.stringify({sha256:digest(result), status:r.status,
    nativeVersion:r.nativeVersion, stages:r.stages, cleanup:r.cleanup, pair:r.pair}));
  if (r.firstFailure) console.error(r.firstFailure.slice(0, 1800));
  assert.equal(test.status, 0);
  assert.equal(r.status, 'PASS_NATIVE_PAIR');
  assert.equal(r.inputs[codexExe], settings.codexHash);
  assert.match(r.nativeVersion, /0\.174\.0/);
  assert(r.explicitPrivateSocket && !r.liveEndpointUsed && !r.liveConfigChanged);
  assert(r.cleanup.length >= 3 && r.cleanup.every(row => row.joined));
  assert(r.pair.claudeJoined && r.pair.codexCommitted && r.pair.claudeToolResult);
  assert(r.pair.claudeCommitted && Number.isSafeInteger(r.pair.claudeAcpExit));
  write(process.argv[4], {exitCode:r.pair.claudeAcpExit});
}

exports.verify = async ({config, root, thread, before, native, receipt, library, internals, wait, bounded, stage, attach}) => {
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
    scodeSha256:digest(scodeArgv[0]), claudeSha256:config.claudeHash, wakes:0, commits:0};
  const forward = 'Forward 正文 ' + randomUUID(), reverse = 'Reverse 回信 ' + randomUUID();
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
  write(path.join(dir, 'launch.json'), {sid, cli:claudeExe, gitbash, node:process.execPath,
    acpSession:seed.sessionId, forward, reverse, target:codex.actor, scode:scodeArgv[0]});
  const check = () => {
    if (child?.exitCode != null || child?.signalCode) throw new Error('Claude driver ended before native handoff');
    if (errors.length) throw new Error(errors.join('\n'));
    if (owner?.status().state === 'blocked') throw new Error(owner.status().error);
  };
  try {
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
    child = spawn(python, ['-B', path.join(__dirname, 'nativeClaudePair.windows.py'), dir],
      {stdio:['pipe','pipe','inherit'], env:{...process.env, PYTHONUTF8:'1'}});
    joined = once(child, 'close');
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', value => { output += value; process.stdout.write(value); });
    child.stdin.on('error', error => { errors.push(String(error)); });
    await wait(() => { check(); return output.includes('CLAUDE_NATIVE_READY'); }, 85000, 'Claude native ready');
    const idle = await readCodexMailboxSnapshot(native, thread.id);
    assert(idle.loaded && idle.idle && idle.queueEmpty && idle.newestTurn === before.newestTurn);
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
        if (!pair.claudeJoined && pair.codexCommitted) throw new Error('Claude did not join normally');
      }
    } finally {
      attach(undefined);
      try { await owner?.close(); } finally { if (wire) await stop(wire); }
    }
  }
};
