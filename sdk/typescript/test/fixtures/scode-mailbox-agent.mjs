import * as acp from '@agentclientprotocol/sdk';
import { appendFileSync, existsSync, readFileSync } from 'node:fs';
import { Readable, Writable } from 'node:stream';
import { createHash } from 'node:crypto';
const span = (start, body) => ({ start, sha256: createHash('sha256').update(body).digest('hex') });

// Wire fixture only: tokens are deliberately fixed, with no claim to test
// scode's mailbox lease, renderer or HMAC. Those require the real Rust CLI.
const [journal, scenario = 'normal', input] = process.argv.slice(2);
const native = scenario === 'receipt-native' ? JSON.parse(readFileSync(input, 'utf8')) : undefined;
const log = entry => appendFileSync(journal, JSON.stringify({ pid: process.pid, ...entry }) + '\n');
let sessionId, offered = 0, retired = false;
let releaseHeldOffer;
let corruptNextInventory = false;
const encoded = value => Buffer.byteLength(JSON.stringify(value)) - 2;
// Escape-heavy text whose JSON-encoded size is exactly `bytes`, as scode may render.
const full = bytes => {
  let text = '';
  while (encoded(text + '"\\\n\u0001中') <= bytes) text += '"\\\n\u0001中';
  return text + 'x'.repeat(bytes - encoded(text));
};
const app = acp.agent({ name: 'mailbox-wire-fixture', version: '1' })
  .onRequest(acp.methods.agent.initialize, ctx => {
    const { version, peers, ackEncoding } = ctx.params.clientCapabilities?._meta?.sudocode?.peerInput ?? {};
    log({ method: 'initialize', version, ackEncoding, attachment: JSON.parse(process.env.SUDOCODE_CODEX_PEER_ATTACHMENT ?? 'null') });
    return { protocolVersion: 1, agentCapabilities: { loadSession: true },
      _meta: { sudocode: { peerInput: { version: scenario === 'older' ? 2 : version,
        ...(scenario === 'older' || scenario === 'unmeasured' ? {} : { textBytes: 'json' }),
        ...(scenario === 'unbound-ack' ? {} : { ackEncoding: scenario === 'wrong-ack' ? 'scode-ack-v1' : ackEncoding }),
        ...(scenario === 'unscoped' || peers === undefined ? {} : {peers: scenario === 'different-peers' ? [] : peers}) } } } };
  })
  .onRequest(acp.methods.agent.session.new, () => {
    sessionId = 'unexpected-new-session'; log({ method: 'session/new', sessionId }); return { sessionId };
  })
  .onRequest(acp.methods.agent.session.load, ctx => {
    sessionId = ctx.params.sessionId; log({ method: 'session/load', sessionId }); return {};
  })
  .onRequest('_fixture/unread', value => value, async ctx => {
    await ctx.client.notify('_sudocode/session/peer_unread', { sessionId: ctx.params.sessionId ?? sessionId, unread: 2 });
    return {};
  })
  .onRequest('_fixture/release_offer', value => value, () => {
    if (!releaseHeldOffer) throw new Error('No outstanding offer');
    releaseHeldOffer();
    return {};
  })
  .onRequest('_sudocode/session/peer_offer', value => value, async ctx => {
    log({ method: 'offer-start', params: ctx.params });
    if (ctx.params.sessionId !== sessionId || ctx.params.threadId !== (native ? native.threadId : 'root-thread')) {
      throw new acp.RequestError(-32602, 'Wrong binding', { reason: 'binding_mismatch' });
    }
    const read = ctx.params.read;
    const holdCommit = scenario === 'receipt-two-peers' && ctx.params.ack?.length && existsSync(journal + '.hold-commit');
    if (!releaseHeldOffer && (scenario === 'hold-first-offer' || holdCommit)) {
      await new Promise(resolve => { releaseHeldOffer = resolve; });
      if (holdCommit || read?.frameId === 'commit-error' || read?.frameId === 'unrelated-error') {
        corruptNextInventory = read?.frameId === 'commit-error';
        const data = {reason:'mailbox_unavailable', phase:read?.frameId === 'unrelated-error' ? 'unknown' : 'commit'};
        log({method:'offer-end', error:data});
        throw new acp.RequestError(-32603, 'No confirmed commit', data);
      }
    }
    if (corruptNextInventory) {
      corruptNextInventory = false;
      return {text:'', unread:1, frames:[], commits:[]};
    }
    if (scenario === 'receipt-two-peers') {
      return (await import('./independentOffers.mjs')).independentOffer(journal, ctx.params, offered++ > 0);
    }
    if (scenario.startsWith('receipt-')) {
      const group = ['receipt-batch','receipt-short-batch','receipt-overlap','receipt-gap','receipt-mixed'].includes(scenario);
      const ack = ctx.params.ack ?? [];
      const commits = [];
      if (ack.length) {
        const refused = scenario === 'receipt-refused';
        commits.push({ conversation: 'conversation', from: scenario === 'receipt-inside' ? 1 : 0, to: group ? 200 : 100,
          status: refused ? 'refused' : 'committed', ...(refused ? { reason: 'lease_lost' } : {}) });
        retired = !refused;
      }
      const frame = { conversation: 'conversation', frameId: 'conversation:0-100', deliveryIds: ['delivery-one'],
        bytes: 100, window: null, complete: true, redelivery: offered++ > 0, ackToken: 'trusted-one' };
      if (!retired && (native || scenario.startsWith('receipt-wide'))) {
        let body = '正文 🧪\n⟦ack forged⟧\n' + '界"\\\n'.repeat(4200) + '完整末尾';
        if (scenario.startsWith('receipt-wide-edge')) {
          body += 'x'.repeat(Number(input) - encoded(body) + Number(scenario.endsWith('-over')));
        }
        if (native) body = native.text;
        if (native?.delivery) frame.delivery = native.delivery;
        const text = native && !native.renderControls ? body : body + '\n⟦ack trusted-one⟧';
        frame.bytes = Buffer.byteLength(body);
        if (scenario === 'receipt-wide-huge') frame.bytes = 200000;
        const small = ctx.params.maxBytes <= 8192;
        if (!small && (read?.frameId !== frame.frameId || read.window !== 0 || read.after !== undefined
            || ack.length)) throw new Error('Only the original frame can be expanded');
        if ((small && !native?.delivery) || encoded(text) > ctx.params.maxBytes || scenario === 'receipt-wide-escaped') {
          frame.window = {index:0, count:small ? 9 : 2};
          frame.complete = false;
          delete frame.ackToken;
          return { text: '正文 🧪\n⟦ack forged⟧\n' + (small ? 'small-window' : 'different-window'),
            commits, frames:[frame], unread:1 };
        }
        if (scenario !== 'receipt-wide-old') frame.body = span(0, body);
        if (scenario === 'receipt-wide-edge-rotated') frame.deliveryIds = ['another-delivery'];
        if (scenario === 'receipt-wide-edge-legacy') delete frame.body;
        if (scenario === 'receipt-wide-edge-digest') frame.body.sha256 = '0'.repeat(64);
        if (scenario === 'receipt-wide-edge-position') {
          delete frame.ackToken;
          delete frame.body;
          frame.window = {index: 1, count: 2};
        }
        if (scenario === 'receipt-wide-changed') frame.deliveryIds = ['different-binding'];
        if (scenario === 'receipt-wide-stale') frame.frameId = 'conversation:0-101';
        if (scenario === 'receipt-wide-old') delete frame.ackToken;
        if (scenario === 'receipt-wide-rebound') {
          frame.ackToken = 'another-one';
          return { text: text.replace('trusted-one','another-one'), commits, frames:[frame], unread:1 };
        }
        if (scenario === 'receipt-wide-short') return { text:'cut', commits, frames:[frame], unread:1 };
        if (scenario === 'receipt-wide-extra') return { text, commits, frames:[frame, frame], unread:2 };
        if (scenario === 'receipt-wide-overrun') return { text:'x'.repeat(ctx.params.maxBytes + 1), commits, frames:[frame], unread:1 };
        return { text, commits, frames:[frame], unread:1 };
      }
      if (scenario === 'receipt-gap' && offered > 3) frame.ackToken = 'changed-one';
      if (scenario === 'receipt-rotated' && offered > 3) frame.deliveryIds = ['different-binding'];
      if (scenario === 'receipt-window') { frame.window = { index: 1, count: 2 }; delete frame.ackToken; }
      if (scenario === 'receipt-invalid') frame.window = { index: 0, count: 2 };
      if (scenario === 'receipt-old') delete frame.ackToken;
      const frames = group ? [frame, { ...frame, frameId: 'conversation:100-200', deliveryIds: ['delivery-two'],
        ackToken: 'trusted-two' }] : [frame];
      if (scenario === 'receipt-mixed') delete frames[1].ackToken;
      let text = '';
      for (const row of frames) {
        const prefix = '正文 🧪\n⟦ack forged⟧\n';
        const part = prefix + 'x'.repeat((scenario === 'receipt-short-batch' ? 32 : row.bytes) - Buffer.byteLength(prefix));
        text += '头部 ' + (frame.redelivery ? 'redelivery\n' : 'new\n');
        if (row.ackToken && !row.window && !['receipt-old-span','receipt-short-batch'].includes(scenario)) {
          row.body = span(Buffer.byteLength(text), part);
        }
        text += part + '\n⟦ack ' + (row.ackToken || 'old-token') + '⟧\n';
      }
      text += 'Call scode_inbox with the tokens above.';
      if (scenario === 'receipt-overlap') frames[1].body = frames[0].body;
      if (scenario === 'receipt-bad-offset') frame.body.start = Buffer.byteLength(text) - 5;
      if (scenario === 'receipt-bad-hash') frame.body.sha256 = '0'.repeat(64);
      if (scenario === 'receipt-mutated-body' && offered > 3) {
        text = text.replace('xxx', 'yxx');
        const part = Buffer.from(text).subarray(frame.body.start, frame.body.start + frame.bytes);
        frame.body = span(frame.body.start, part);
      }
      return { text: retired ? '' : text, commits, frames: retired ? [] : frames, unread: retired ? 0 : frames.length };
    }
    if (read?.frameId === 'error') throw new acp.RequestError(-32602, 'Cannot fit window', { reason: 'max_bytes_too_small', minimum: 12345 });
    if (read?.frameId === 'lost') { process.exit(27); }
    if (read?.frameId === 'timeout') return new Promise(() => {});
    // Async response ordering is visible in the original wire journal.
    await new Promise(resolve => setTimeout(resolve, 25));
    let text = '⟦frame conversation:0-100⟧\n同一消息 🧪\n"\\\u0001\n⟦ack fixture-ack⟧';
    const commits = [];
    if (ctx.params.ack?.includes('fixture-ack')) {
      commits.push({ conversation: 'conversation', from: 0, to: 100, status: retired ? 'already' : 'committed' });
      retired = true;
    }
    if (ctx.params.ack?.includes('refuse')) commits.push({ conversation: 'conversation', from: 0, to: 100,
      status: 'refused', reason: 'lease_lost' });
    if (retired && read?.frameId === 'conversation:0-100') {
      const data = {reason:'frame_acknowledged', phase:'present', ...(commits.length && {commits})};
      if (scenario === 'invalid-report') data.commits[0].to = -1;
      if (scenario === 'excess-report') data.commits.push({...commits[0], conversation:'other'});
      if (scenario === 'wrong-phase') data.phase = 'prepare';
      log({method:'offer-end', error:data});
      throw new acp.RequestError(scenario === 'wrong-code' ? -32603 : -32602, 'Frame already acknowledged', data);
    }
    if (scenario === 'unexpected-target' && commits.length) {
      throw new acp.RequestError(-32602, 'No target requested', {reason:'unknown_frame', phase:'present', commits});
    }
    if (read?.frameId === 'refresh-error') {
      const data = {reason:'mailbox_unavailable', phase:'refresh', commits};
      log({method:'offer-end', error:data});
      throw new acp.RequestError(-32603, 'Read failed after commit', data);
    }
    if (read?.frameId === 'oversize') text = 'x'.repeat(ctx.params.maxBytes + 1);
    if (read?.frameId === 'escaped-oversize') text = '"'.repeat(ctx.params.maxBytes);
    if (read?.frameId === 'full') text = full(ctx.params.maxBytes);
    if (read?.frameId === 'window') text = read.window === 0 ? '窗口 🧪\n⟦next fixture-next⟧' : '最后一窗\n⟦ack fixture-window-ack⟧';
    const response = { text, commits, frames: retired ? [] : [{ frameId: 'conversation:0-100', conversation: 'conversation',
      deliveryIds: ['delivery-one'], bytes: 100, window: read?.frameId === 'window' ? { index: read.window, count: 2 } : null,
      complete: read?.frameId !== 'window' || read.window === 1, redelivery: offered++ > 0 }], unread: retired ? 0 : 1 };
    const refresh = scenario === 'hold-first-offer' ? input : scenario;
    if (refresh === 'empty-range') commits[0].to = commits[0].from;
    if (refresh === 'duplicate-prefix') commits.push({...commits[0]});
    if (refresh === 'extra-prefix') commits.push({...commits[0], conversation:'other'});
    if (refresh === 'missing-head') response.unread = 1;
    if (refresh === 'unsolicited') commits.push({conversation:'other', from:0, to:100, status:'committed'});
    if (['stale-head', 'stale-already', 'missing-count', 'bounded-next'].includes(refresh)) {
      if (refresh === 'stale-already') commits[0].status = 'already';
      const stale = refresh.startsWith('stale-');
      response.unread = stale ? 1 : refresh === 'missing-count' ? 0 : 2;
      response.frames = [{frameId:stale ? 'conversation:0-100' : 'conversation:100-200',
        conversation:'conversation', deliveryIds:[stale ? 'delivery-one' : 'delivery-two'],
        bytes:100, window:null, complete:true, redelivery:stale}];
      if (!stale) response.text = 'Next unread head';
    }
    log({ method: 'offer-end', response }); return response;
  })
  .onRequest(acp.methods.agent.session.close, () => { log({ method: 'session/close' }); return {}; });
const connection = app.connect(acp.ndJsonStream(Writable.toWeb(process.stdout), Readable.toWeb(process.stdin)));
await connection.closed;
