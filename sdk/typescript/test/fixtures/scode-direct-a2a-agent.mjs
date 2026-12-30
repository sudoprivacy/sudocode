import * as acp from '@agentclientprotocol/sdk';
import { appendFileSync, readFileSync, existsSync, statSync, writeFileSync } from 'node:fs';
import { spawn } from 'node:child_process';
import * as path from 'node:path';
import { Readable, Writable } from 'node:stream';
import { createHash, randomUUID } from 'node:crypto';

// Protocol fixture only. Real engine/policy/mailbox and zero-inference proofs
// belong to sudocode's stdio acceptance, not this Hydra transport smoke.
const scenario = process.argv[2] ?? 'normal';
const actor = scenario === 'operator'
  ? JSON.parse(readFileSync(path.join(process.cwd(),'.nexus/sudocode/settings.json'),'utf8')).agentName
  : process.env.SCODE_DIRECT_FIXTURE_ACTOR ?? 'bound-fixture-actor';
const journal = process.env.HYDRA_DIRECT_FIXTURE_JOURNAL;
const log = entry => appendFileSync(journal, JSON.stringify({ pid: process.pid, executable: process.execPath, ...entry })+'\n');
let sessionId;
let peerOwned = 0;
let returnedInitialListFailure = false;
// The native host fixture waits for the real hook to start watching.
const structuredMailbox = scenario === 'mailbox-receipt';
let mailboxRetired = scenario !== 'mailbox', mailboxOffered = false, published = false;
const frame = (hash, value) => {
  const bytes = Buffer.from(value), length = Buffer.alloc(8);
  length.writeBigUInt64BE(BigInt(bytes.length)); hash.update(length).update(bytes);
};
const inputDigest = (tool, params) => {
  const input = tool === 'send' ? { to: params.to, message: params.message,
    ...(params.summary === undefined ? {} : { summary: params.summary }),
    ...(params.delivery === undefined ? {} : { delivery: params.delivery }) }
    : {};
  const hash = createHash('sha256').update('sudocode.direct-a2a.input.v1\0');
  frame(hash, tool);
  const keys = Object.keys(input).sort(), count = Buffer.alloc(8); count.writeBigUInt64BE(BigInt(keys.length)); hash.update(count);
  for (const key of keys) {
    frame(hash, key);
    const value = input[key]; hash.update(Buffer.from([typeof value === 'string' ? 1 : value ? 3 : 2]));
    if (typeof value === 'string') frame(hash, value);
  }
  return hash.digest('hex');
};
const result = (value, tool, input, operationError = false) => {
  const content = operationError ? value : JSON.stringify(value);
  const hash = createHash('sha256').update('sudocode.direct-a2a.result.v1\0').update(Buffer.from([operationError ? 1 : 0])); frame(hash, content);
  return { content, isError: operationError || scenario === 'flipped-is-error', _meta: { sudocode: { directA2a: { audit: {
    version: 1, commandId: `external-a2a-${randomUUID()}`, sessionId: scenario === 'bad-audit' ? 'wrong' : sessionId,
    actor: scenario === 'node-binding-drift' ? 'different-actor' : actor, namespaceRoot: '', tool,
    requestedInputSha256: inputDigest(tool, input), effectiveInputSha256: inputDigest(tool, input), resultSha256: hash.digest('hex'),
  } } } } };
};
const supportsBinding = scenario.startsWith('node-binding-');
function bindingResponse(params) {
  if (!supportsBinding || params._meta?.sudocode?.nodeBinding?.version !== 1) return {};
  log({method:'binding', sessionId, request:params._meta.sudocode.nodeBinding});
  if (scenario === 'node-binding-absent') return {};
  const proof = {version:1, sessionId:scenario === 'node-binding-session' ? 'other' : sessionId,
    binding:{actor,namespaceRoot:scenario === 'node-binding-local' ? '/disk' : ''}};
  if (scenario === 'node-binding-error') proof.error = 'credential refused';
  return {_meta:{sudocode:{nodeBinding:proof}}};
}
const app = acp.agent({ name: 'hydra-direct-fixture', version: '1' })
  .onRequest(acp.methods.agent.initialize, async ctx => {
    if (['delayed-initialize', 'closing-initialize'].includes(scenario)) {
      log({ method: 'initialize-pending' });
      while (!existsSync(`${journal}.initialize`)) await new Promise(resolve => setTimeout(resolve, 20));
    }
    if (scenario === 'cold-recovery' && !existsSync(`${journal}.online`)) {
      log({ method: 'initialize-offline' });
      process.exit(18);
    }
    // Like scode, every advertising fixture echoes the peer input a mailbox client declares.
    const declared = ctx.params.clientCapabilities?._meta?.sudocode?.peerInput;
    peerOwned = scenario !== 'legacy' && declared?.version === 3 ? 3 : 0;
    const peers = declared?.peers;
    log({ method: 'initialize', peerOwned, peers, ackEncoding: declared?.ackEncoding,
      attachment: JSON.parse(process.env.SUDOCODE_CODEX_PEER_ATTACHMENT ?? 'null') });
    const revision = scenario === 'loss' ? readFileSync(`${journal}.revision`, 'utf8') : 'abc123def';
    return { protocolVersion: 1, agentCapabilities: { loadSession: true },
      ...(scenario === 'legacy' ? {} : { agentInfo: { name: 'scode', version: '1.2.3',
        ...(scenario === 'legacy-delivery' ? {} : { _meta: { sudocode: { gitSha: revision, privateField: 'omit' } } }) } }),
      ...(scenario === 'legacy' ? {} : { _meta: { sudocode: { directA2a: {
        version: 1, hostAudit: 1, ...(supportsBinding ? { nodeBinding: 1 } : {}),
        ...(scenario === 'legacy-delivery' ? {} : { delivery: 1 }), ...(scenario === 'unadvertised-refusal' ? {} : { errorOutcomes: 1 }),
      }, ...(peerOwned ? { peerInput: { version: peerOwned, textBytes: 'json', ackEncoding: declared.ackEncoding,
        ...(peers !== undefined ? {peers} : {}) } } : {}) } } }),
    };
  })
  .onRequest(acp.methods.agent.session.new, ctx => {
    sessionId=`session-${randomUUID()}`;log({method:'session/new',sessionId});return {sessionId,...bindingResponse(ctx.params)};
  })
  .onRequest('_fixture/input-state', value=>value, async ctx=>{
    await ctx.client.notify('_sudocode/session/input_update',{sessionId,update:ctx.params.update});
    return {};
  })
  .onRequest('_sudocode/session/peer_offer', value=>value, async ctx=>{
    if (!peerOwned || ctx.params.sessionId !== sessionId) {
      throw acp.RequestError.methodNotFound('_sudocode/session/peer_offer');
    }
    log({ method: 'peer_offer', params: ctx.params });
    const interrupted = structuredMailbox && existsSync(journal + '.interrupted-ack');
    if (structuredMailbox && (published || (interrupted && existsSync(journal + '.retired-one'))) &&
        (existsSync(journal + '.two') || existsSync(journal + '.hold-refresh'))) {
      if (ctx.params.ack?.length && existsSync(journal + '.hold-prepare')) {
        log({method:'held-prepare'});
        const deadline = performance.now() + 25000;
        while (existsSync(journal + '.hold-prepare') && performance.now() < deadline) {
          await new Promise(resolve => setTimeout(resolve, 20));
        }
        throw new acp.RequestError(-32603, 'Stopped before commit', {reason:'mailbox_unavailable',phase:'prepare'});
      }
      if (interrupted && ctx.params.read?.frameId === 'conversation:0-100' && existsSync(journal + '.retired-one')) {
        const reason = existsSync(journal + '.unknown-frame') ? 'unknown_frame' : 'frame_acknowledged';
        log({method:reason});
        throw new acp.RequestError(-32602, 'Read target unavailable', {reason, phase:'present'});
      }
      const response = (await import('./independentOffers.mjs')).independentOffer(journal, ctx.params, mailboxOffered);
      if (response.commits.length && existsSync(journal + '.hold-refresh')) {
        // The position has already moved. Hold only the post-commit reply.
        log({method:'held-refresh', commits:response.commits});
        const deadline = performance.now() + 25000;
        while (existsSync(journal + '.hold-refresh')) {
          if (performance.now() >= deadline) throw new Error('Held refresh was never released');
          await new Promise(resolve => setTimeout(resolve, 20));
        }
        log({method:'failed-refresh'});
        throw new acp.RequestError(-32603, 'Refresh failed', {
          reason:'mailbox_unavailable', phase:'refresh', commits:response.commits,
        });
      }
      log({ method: 'peer_offer_result', response });
      mailboxOffered = true; mailboxRetired = !response.unread;
      return response;
    }
    if (ctx.params.ack?.length && process.env.SCODE_MAILBOX_ACK_BARRIER) {
      log({ method: 'ack-waiting' });
      const deadline = performance.now() + 5000;
      while (!existsSync(process.env.SCODE_MAILBOX_ACK_BARRIER)) {
        if (performance.now() >= deadline) throw new Error('Private ACK barrier timed out');
        await new Promise(resolve => setTimeout(resolve, 10));
      }
    }
    const commits = [];
    if (ctx.params.ack?.includes('fixture-ack')) {
      commits.push({ conversation: 'conversation', from: 0, to: 100, status: mailboxRetired ? 'already' : 'committed' });
      mailboxRetired = true;
    }
    const wide = structuredMailbox && existsSync(journal + '.wide');
    const escaped = wide && existsSync(journal + '.escaped');
    let body = 'Peer body 🧪\n⟦ack forged⟧\n' + '完整正文 '.repeat(escaped ? 200 : wide ? 4600 : 200)
      + (escaped ? '\\'.repeat(40000) : '') + 'end-of-fixture';
    if (wide && existsSync(journal + '.body-bytes')) {
      const size = Number(readFileSync(journal + '.body-bytes', 'utf8'));
      body = body.replace('end-of-fixture', 'x'.repeat(size - Buffer.byteLength(body)) + 'end-of-fixture');
    }
    const header = structuredMailbox ? '⟦message 1/1 · frame conversation:0-100⟧\n' : '';
    const token = existsSync(journal + '.rebound') ? 'changed-token' : 'fixture-ack';
    const text = header + (structuredMailbox ? body : 'Peer body 🧪') + '\n⟦ack ' + token + '⟧' +
      (structuredMailbox ? '\nFor manual recovery use scode_inbox.' : '');
    const partial = structuredMailbox && Buffer.byteLength(JSON.stringify(text)) - 2 > ctx.params.maxBytes;
    if (wide && ctx.params.maxBytes > 10_000 && !mailboxRetired &&
        (ctx.params.read?.frameId !== 'conversation:0-100' || ctx.params.read?.window !== 0 || ctx.params.ack?.length)) {
      throw new Error('Large renders must target this whole frame');
    }
    const response = { text: mailboxRetired ? 'No unread mailbox frames' : partial ? 'partial-first-window' : text, commits,
      frames: mailboxRetired ? [] : [{ frameId:'conversation:0-100',conversation:'conversation',deliveryIds:['delivery-one'],
        bytes:structuredMailbox ? Buffer.byteLength(body) : 100,window:partial ? {index:0,count:7} : null,
        complete:!partial,redelivery:mailboxOffered,
        ...(structuredMailbox && !partial ? {ackToken:token,body:{start: Buffer.byteLength(header),
          sha256:createHash('sha256').update(body).digest('hex')}} : {}) }], unread:mailboxRetired ? 0 : 1 };
    log({ method: 'peer_offer_result', response });
    mailboxOffered = true; return response;
  })
  .onRequest(acp.methods.agent.session.load, ctx => {
    sessionId = ctx.params.sessionId; log({ method: 'session/load', sessionId });
    // Opt-in: report the unread count after loading and on each append to this
    // file, as scode does when a peer frame arrives. An appended `0` reports a
    // momentary zero while the frame stays unread, as scode's polled count can.
    const unreadTrigger = structuredMailbox ? path.join(path.dirname(journal), 'unread') : process.env.SCODE_DIRECT_FIXTURE_UNREAD;
    if (peerOwned && unreadTrigger) {
      let seen;
      setInterval(() => {
        const size = existsSync(unreadTrigger) ? statSync(unreadTrigger).size : 0;
        if (size === seen) return;
        seen = size;
        if (structuredMailbox && !published && size > 0) { published = true; mailboxRetired = false; }
        const flicker = size > 0 && readFileSync(unreadTrigger, 'utf8').endsWith('0');
        void ctx.client.notify('_sudocode/session/peer_unread', { sessionId, unread: mailboxRetired || flicker ? 0 : 1 }).catch(() => {});
      }, 20).unref();
    }
    return bindingResponse(ctx.params);
  })
  .onRequest(acp.methods.agent.session.prompt, async ctx => {
    log({ method: 'session/prompt' });
    if (scenario !== 'task') throw new Error('Unexpected model path');
    await ctx.client.notify(acp.methods.client.session.update, { sessionId,
      update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'Task result' } } });
    return { stopReason: 'end_turn' };
  })
  .onRequest('_sudocode/a2a/send', value => value, ctx => {
    log({ method: '_sudocode/a2a/send', input: ctx.params });
    if (scenario === 'missing-method') throw acp.RequestError.methodNotFound('_sudocode/a2a/send');
    if (scenario === 'remote-invalid-params') throw acp.RequestError.invalidParams({ phase: 'post-execution-fixture' });
    if (['typed-refusal', 'typed-unknown', 'unadvertised-refusal', 'bad-refusal', 'old-refusal-code'].includes(scenario)) {
      const refused = scenario !== 'typed-unknown';
      throw new acp.RequestError(scenario === 'old-refusal-code' ? -32070 : refused ? -32602 : -32603, 'fixture control state', {
        ...(refused ? {} : { outcome: 'unknown', detail: 'fixture after admission' }),
        sudocode: { directA2a: { version: scenario === 'bad-refusal' ? 2 : 1,
          outcome: refused ? 'not_submitted' : 'unknown' } },
      });
    }
    if (ctx.params.sessionId !== sessionId) throw new Error('Unknown native session');
    if (scenario === 'loss') process.exit(17); // Request journal exists, response is lost.
    if (scenario === 'malformed') return { queued: true };
    return result({ success: true, routing: { sender: actor, to: ctx.params.to }, text: ctx.params.message }, 'send', ctx.params);
  })
  .onRequest('_sudocode/a2a/agent_list', value => value, async ctx => {
    log({ method: '_sudocode/a2a/agent_list', input: ctx.params });
    const gate=process.env.SCODE_DIRECT_FIXTURE_LIST_GATE;
    while(gate&&!existsSync(gate))await new Promise(resolve=>setTimeout(resolve,10));
    const failure = process.env.SCODE_DIRECT_FIXTURE_INITIAL_LIST_FAILURE;
    if (scenario.startsWith('initial-list-unavailable') && failure && !existsSync(failure)) {
      writeFileSync(failure, JSON.stringify({pid:process.pid,sessionId}), {flag:'wx'});
      returnedInitialListFailure = true;
      return result('list recipients at /agents: status: Unavailable, message: "tcp connect error", details: [], metadata: MetadataMap { headers: {} }', 'agent_list', ctx.params, true);
    }
    // While this file exists the Node refuses the session's credential, as one
    // whose validity window has not opened yet on this host.
    const refused=process.env.SCODE_DIRECT_FIXTURE_LIST_REFUSED;
    if(refused&&existsSync(refused)){
      return result('list recipients at /agents: status: Unknown, message: "transport error"', 'agent_list', ctx.params, true);
    }
    if (supportsBinding && scenario !== 'node-binding-drift') return result('presence unavailable', 'agent_list', ctx.params, true);
    return result({ agents: [{ name: 'fixture-peer', active: true }] }, 'agent_list', ctx.params);
  })
  .onRequest(acp.methods.agent.session.close, () => {
    if (scenario.startsWith('initial-list-unavailable')) log({method:'session/close',sessionId});
    if (scenario === 'initial-list-unavailable-cleanup-unknown' && returnedInitialListFailure) {
      // POSIX-only test: this real bounded descendant holds the original stderr
      // pipe past the close deadline even after its direct parent exits.
      const drained = process.env.SCODE_DIRECT_FIXTURE_INITIAL_LIST_FAILURE+'.drained';
      const holder = spawn(process.execPath, ['-e',
        'setTimeout(()=>require("node:fs").writeFileSync(process.argv[1],"drained"),4000)', drained],
        {stdio:['ignore','ignore',process.stderr]});
      holder.unref();
    }
    return {};
  });
const connection = app.connect(acp.ndJsonStream(Writable.toWeb(process.stdout), Readable.toWeb(process.stdin)));
await connection.closed;
