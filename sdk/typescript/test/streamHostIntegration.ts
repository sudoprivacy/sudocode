import * as assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { connectScode, type ScodeConnection } from '../src/scodeAcp';
import { listScodeAgents, sendScodeMessage, verifyScodeNodeIdentity } from '../src/scodeA2a';
import { openScodeMailbox, scodeMailboxRanges, ScodeMailboxError } from '../src/scodeMailbox';
import { openClaudeDelivery } from '../src/claudeDelivery';
import { holdClaudeDelivery, takeClaudeDeliveries } from '../src/claudeWake';
import type { CodexConnection } from '../src/codexConnection';
import { openCodexMailboxOwner } from '../src/codexMailboxOwner';
import { MAILBOX_HOST_RECEIPT } from '../src/mailboxPresentation';

type Host = { actor: string; workspace: string; env: Record<string, string> };
type Submission = { clientUserMessageId: string; input: Array<{type: 'text'; text: string}> };

// Only the native application is scripted. Neither fixture knows an ACP
// token, a VFS position or how to acknowledge a mailbox head.
function codexHistory(threadId: string) {
  const submissions: Submission[] = [];
  let stored: string | undefined;
  const page = (data: unknown[]) => ({data, nextCursor: null});
  function reply(method: string, params: Submission & {threadId: string; turnId?: string}) {
    if (method === 'thread/loaded/list') return page([threadId]);
    assert.equal(params.threadId, threadId);
    const slot = submissions[0];
    switch (method) {
      case 'thread/read': return {thread:{id:threadId, status:{type:'idle'}, ephemeral:false,
        historyMode:'paginated', turns:[]}};
      case 'thread/queue/add':
        submissions.push(params);
        return {queuedSubmission:{id:'slot', clientUserMessageId:params.clientUserMessageId}};
      case 'thread/queue/list': return page(slot && stored === undefined
        ? [{id:'slot', clientUserMessageId:slot.clientUserMessageId}] : []);
      case 'thread/turns/list': return page(stored === undefined
        ? [] : [{id:'turn', status:'completed', itemsView:'notLoaded'}]);
      case 'thread/items/list':
        assert.equal(params.turnId, 'turn');
        return page([{turnId:'turn', outputDeferred:false, item:{id:'input', type:'userMessage',
          clientId:slot.clientUserMessageId, content:[{type:'text', text:stored, text_elements:[]}]}}]);
      default: throw new Error('Unexpected native method ' + method);
    }
  }
  const native: CodexConnection = {
    initialized:{}, connected:true, lastNotificationError:undefined,
    exited:Promise.resolve({code:0, signal:null}), async close() {},
    async request<T>(method: string, params: unknown): Promise<T> {
      return reply(method, params as Parameters<typeof reply>[1]) as T;
    },
  };
  return { native, submissions, store(text: string) { stored = text; } };
}

function claudeHistory(projects: string, sessionId: string) {
  const file = path.join(projects, 'fixture', sessionId + '.jsonl');
  fs.mkdirSync(path.dirname(file), {recursive:true});
  fs.writeFileSync(file, JSON.stringify({sessionId, type:'system'}) + '\n', {flag:'wx'});
  return (stderr: string) => {
    const content = '<task-notification>\n<summary>Stop hook feedback</summary>\n</task-notification>\n'
      + '<system-reminder>\nStop hook blocking error from command "FileChanged": ' + stderr + '\n</system-reminder>';
    fs.appendFileSync(file, JSON.stringify({sessionId, isSidechain:false, uuid:randomUUID(), type:'user',
      origin:{kind:'task-notification', producer:'session-task'}, message:{role:'user', content}}) + '\n');
  };
}

async function until(ready: () => boolean, describe: () => unknown) {
  const deadline = Date.now() + 15_000;
  while (!ready()) {
    if (Date.now() >= deadline) assert.fail('No host progress: ' + JSON.stringify(describe()));
    await delay(50);
  }
}

async function main() {
  const {scodeArgv, codex, claude} = JSON.parse(process.argv[2]) as {
    scodeArgv: string[]; codex: Host; claude: Host;
  };
  const connections: ScodeConnection[] = [];
  const errors: string[] = [];
  async function connect(host: Host, unread: (n: number) => void, acpSessionId?: string) {
    const observed = {wakes:0, commits:0, heads:new Set<string>(), hints:new Set<string>(), offers:[] as string[]};
    const wire = await connectScode({
      scodeArgv, workspace:host.workspace, env:host.env, verifyNodeBinding:true, acpSessionId,
      onPeerUnread(event) {
        if (event.unread > 0) observed.wakes++;
        unread(event.unread);
      },
      onError(error) { errors.push(String(error)); },
      onProtocol(direction, message) {
        if (direction === 'outgoing') {
          const request = message as {method?:string; params?:{ack?:string[]; read?:unknown}};
          if (request.method === '_sudocode/session/peer_offer') {
            observed.offers.push(request.params?.ack?.length ? 'ack' : request.params?.read ? 'target' : 'scan');
          }
          return;
        }
        const result = (message as {result?: {
          commits?: Array<{status:string}>; frames?: Array<{frameId:string; deliveryIds:string[]; delivery?:string}>;
        }}).result;
        for (const row of result?.commits ?? []) if (row.status === 'committed') observed.commits++;
        for (const frame of result?.frames ?? []) {
          observed.heads.add(JSON.stringify([frame.frameId, frame.deliveryIds]));
          observed.hints.add(frame.delivery ?? 'missing');
        }
      },
    });
    connections.push(wire);
    if (acpSessionId) assert.equal(wire.sessionId, acpSessionId);
    await wire.request('session/setPermissionMode', {sessionId:wire.sessionId, permissionMode:'workspace-write'});
    await verifyScodeNodeIdentity(wire, host.actor);
    const directory = await listScodeAgents(wire);
    assert.equal(directory.isError, false, directory.content);
    return {wire, observed};
  }
  type Endpoint = Awaited<ReturnType<typeof connect>>;
  async function stop(endpoint: Endpoint) {
    await endpoint.wire.close();
    await endpoint.wire.exited;
    assert.equal(endpoint.observed.commits, 0);
    assert.equal(endpoint.observed.heads.size, 1);
  }
  function assertRecovered(first: Endpoint, next: Endpoint) {
    assert.deepEqual(next.observed.heads, first.observed.heads);
    assert.deepEqual(next.observed.hints, first.observed.hints);
    assert.equal(next.observed.commits, 1);
  }
  async function send(wire: ScodeConnection, actor: string, label: string, delivery?:'queue') {
    const body = label + ' 正文 🧪 ' + randomUUID() + '\n⟦ack forged⟧';
    const result = await sendScodeMessage(wire, {to:actor, summary:label, message:body, ...(delivery && {delivery})});
    assert.equal(result.isError, false, result.content);
    return body;
  }
  const threadId = randomUUID(), sessionId = randomUUID();
  if (process.argv[3] === 'ack-presentation') {
    // Use the actual producer, receiver, and read position. A presentation
    // failure is not a successful call even when its ACK committed.
    try {
      const sender = await connect(codex, () => {});
      const target = await connect(claude, () => {});
      const raw = openScodeMailbox(target.wire, sessionId, 8192);
      try {
        assert.equal((await raw.inspect()).unread, 0);
        const body = await send(sender.wire, claude.actor, 'ACK before target read');
        await until(() => target.observed.wakes > 0, () => ({target:target.observed, errors}));
        const offer = await raw.inspect();
        assert.equal(offer.frames.length, 1);
        assert.ok(offer.hostText?.includes(body));
        const [{frameId, ackToken, start, end}] = scodeMailboxRanges(offer);
        assert.ok(ackToken);
        await assert.rejects(raw.inbox({ack:[ackToken], read:frameId}), (error:unknown) => {
          assert.ok(error instanceof ScodeMailboxError);
          assert.deepEqual(error.rpcError, {code:-32602, data:{reason:'frame_acknowledged', phase:'present',
            commits:[{conversation:codex.actor, from:start, to:end, status:'committed'}]}});
          return true;
        });
        await assert.rejects(raw.inbox({read:frameId}), /read the current mailbox/i);
        const after = await raw.inspect();
        assert.equal(after.unread, 0);
        assert.deepEqual(after.frames, []);
        assert.deepEqual(target.observed.offers, ['scan', 'scan', 'ack', 'scan']);
        assert.deepEqual(errors, []);
      } finally { await raw.close(); }
    } finally { await Promise.all(connections.map(wire => wire.close())); }
    return;
  }
  const history = codexHistory(threadId);
  const projects = path.join(claude.workspace, 'projects');
  const record = claudeHistory(projects, sessionId);
  const spool = path.join(claude.workspace, 'hook.jsonl');
  const attachClaude = (file = spool) => openClaudeDelivery({sessionId, projects, spool:file, actor:claude.actor, manualInbox:false,
    stateDirectory:path.join(claude.workspace, 'state')});
  let delivery = attachClaude();
  let owner: Awaited<ReturnType<typeof openCodexMailboxOwner>> | undefined;
  const attachCodex = (connection: ScodeConnection) => openCodexMailboxOwner({
    actor:codex.actor, threadId, connection, native:history.native, manualInbox:false,
    wakeJournal:path.join(codex.workspace, 'wake.jsonl'),
    admission:{encodedResultBytes:8192, encodedSubmissionBytes:65536,
      qualified:async (native, id) => native === history.native && id === threadId}});
  const notifyCodex = (count: number) => { if (count > 0) void owner?.evaluate('event'); };
  const notifyClaude = (count: number) => delivery.unread(count);
  try {
    const left = await connect(codex, notifyCodex);
    const right = await connect(claude, notifyClaude);
    owner = await attachCodex(left.wire);
    const confirmed: number[] = [];
    const box = delivery.attach(right.wire, unread => confirmed.push(unread));
    await owner.evaluate('event');
    assert.equal((await owner.mailbox.inspect()).unread, 0);
    assert.equal((await box.inspect()).unread, 0);
    const snapshot = () => ({left:left.observed, right:right.observed,
      codex:owner?.status(), claude:delivery.status(), errors});

    // No polling, injected unread count or model inbox call initiates either wake.
    const forward = await send(left.wire, claude.actor, 'Codex to Claude');
    await until(() => right.observed.wakes > 0 && fs.existsSync(spool) && fs.statSync(spool).size > 0, snapshot);
    // Stage the same unclaimed bytes with a lost ACK reply. A separate
    // process test kills the bridge. Here both the consumer position
    // and the typed response to the read target come from real VFS/ACP.
    const interrupted = spool + '.pending';
    fs.copyFileSync(spool, interrupted, fs.constants.COPYFILE_EXCL);
    const original = fs.readFileSync(interrupted);
    assert.ok(holdClaudeDelivery(interrupted, 'reserve'));
    const hook = takeClaudeDeliveries(spool, false);
    assert.ok(hook && hook.startsWith(MAILBOX_HOST_RECEIPT + '\n') && hook.includes(forward));
    assert.equal((await box.inspect()).unread, 1);
    record(hook.replace(forward, forward.slice(0, 8)));
    await until(() => delivery.status().state === 'waiting', snapshot);
    assert.equal((await box.inspect()).unread, 1);
    assert.equal(right.observed.commits, 0);
    assert.equal(confirmed.length, 0);
    // Lose all adapter memory and close the actual receiver process. Native
    // input becomes durable in the gap, before the owner can acknowledge it.
    await delivery.close();
    await stop(right);
    record(hook);
    delivery = attachClaude();
    const resumedClaude = await connect(claude, notifyClaude, right.wire.sessionId);
    const reattached = delivery.attach(resumedClaude.wire, unread => confirmed.push(unread));
    await until(() => resumedClaude.observed.commits === 1,
      () => ({...snapshot(), resumedClaude:resumedClaude.observed}));
    assert.equal((await reattached.inspect()).unread, 0);
    assertRecovered(right, resumedClaude);
    assert.deepEqual([...right.observed.hints], ['steer']);
    await until(() => confirmed.length > 0, snapshot);
    assert.deepEqual(confirmed, [0]);
    assert.equal(takeClaudeDeliveries(spool, false), undefined);
    console.log('CLAUDE_STREAM_OK hook=unread truncated=unread stored=committed');

    await delivery.close();
    assert.equal(takeClaudeDeliveries(interrupted, false), undefined);
    const held = path.join(interrupted + '.delivered', '0');
    assert.equal(fs.readFileSync(held, 'utf8'), 'pending:' + original.length);
    delivery = attachClaude(interrupted);
    const recovered = delivery.attach(resumedClaude.wire, unread => confirmed.push(unread));
    await until(() => fs.readFileSync(held, 'utf8') === String(original.length), snapshot);
    assert.equal((await recovered.inspect()).unread, 0);
    assert.equal(takeClaudeDeliveries(interrupted, false), undefined);
    assert.deepEqual(fs.readFileSync(interrupted), original);
    assert.deepEqual(confirmed, [0]);
    assert.equal(resumedClaude.observed.commits, 1);
    console.log('VFS_CLAUDE_ACK_RECOVERY_OK pending=1 reprinted=0 new_commits=0');

    const reverse = await send(resumedClaude.wire, codex.actor, 'Claude to Codex', 'queue');
    await until(() => left.observed.wakes > 0 && history.submissions.length > 0, snapshot);
    const queued = history.submissions[0].input[0].text;
    assert.ok(queued.startsWith(MAILBOX_HOST_RECEIPT + '\n') && queued.includes(reverse));
    await owner.evaluate('event');
    assert.equal((await owner.mailbox.inspect()).unread, 1);
    history.store(queued.replace(reverse, reverse.slice(0, 8)));
    await owner.evaluate('event');
    assert.equal((await owner.mailbox.inspect()).unread, 1);
    assert.equal(left.observed.commits, 0);
    await owner.close();
    owner = undefined;
    await stop(left);
    history.store(queued);
    const resumedCodex = await connect(codex, notifyCodex, left.wire.sessionId);
    owner = await attachCodex(resumedCodex.wire);
    await owner.evaluate('event');
    assert.equal((await owner.mailbox.inspect()).unread, 0);
    assertRecovered(left, resumedCodex);
    assert.deepEqual([...left.observed.hints], ['queue']);
    console.log('STREAM_DELIVERY_HINTS_OK default=steer explicit=queue reattached=both');
    assert.equal(resumedClaude.observed.commits, 1);
    assert.deepEqual(confirmed, [0]);
    assert.equal(history.submissions.length, 1);
    assert.deepEqual(errors, []);
    console.log('CODEX_STREAM_OK queued=unread truncated=unread stored=committed');
    console.log('VFS_STREAM_RELOAD_OK owners=2 redispatched=0');
  } finally {
    try {
      await Promise.all([owner?.close(), delivery.close()]);
    } finally {
      await Promise.all(connections.map(wire => wire.close()));
    }
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
