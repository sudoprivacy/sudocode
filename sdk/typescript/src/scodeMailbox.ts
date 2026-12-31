import { createHash } from 'node:crypto';
import { RequestError } from '@agentclientprotocol/sdk';
import type { CallToolResult } from '@modelcontextprotocol/sdk/types.js';
import { z } from 'zod';
import { CLAUDE_MAILBOX_SUBMISSION_BYTES, CODEX_MAILBOX_SUBMISSION_BYTES, hostText } from './mailboxPresentation';
import { PEER_INPUT_VERSION, type ScodeConnection } from './scodeAcp';
import { requirePeerInput } from './peerInput';

const nonempty = z.string().min(1).refine(value => !value.includes('\0'));
const offset = z.number().int().nonnegative().safe();

/** The thread and ACP identity are selected by the host, never tool arguments. */
export const scodeInboxInput = z.object({
  ack: z.array(nonempty).optional(),
  read: nonempty.optional(),
  window: offset.optional(),
  after: nonempty.optional(),
}).strict().superRefine((input, ctx) => {
  if ((!input.read && (input.window !== undefined || input.after !== undefined))
      || ((input.window ?? 0) > 0 && !input.after)
      || ((input.window ?? 0) === 0 && input.after !== undefined)) {
    ctx.addIssue({ code: 'custom', message: 'A later window requires read, window and the preceding next token' });
  }
});
export type ScodeInboxInput = z.infer<typeof scodeInboxInput>;

const committed = z.enum(['committed', 'already', 'refused']);
const reason = z.enum(['lease_lost', 'position_moved', 'token_invalid']).optional();
const commit = z.object({ conversation: nonempty, from: offset, to: offset, status: committed, reason,
}).superRefine((entry, ctx) => {
  if ((entry.status === 'refused') !== (entry.reason !== undefined) || entry.to <= entry.from) {
    ctx.addIssue({ code: 'custom', message: 'Invalid mailbox commit outcome' });
  }
});
// One acknowledged prefix per conversation, including on partial failure.
const prefixes = z.array(commit).superRefine((entries, ctx) => {
  if (new Set(entries.map(entry => entry.conversation)).size !== entries.length) {
    ctx.addIssue({ code: 'custom', message: 'Duplicate mailbox commit outcome' });
  }
});
// A matched RPC failure ends this call, even if only some conversations
// committed. Its reports are diagnostic. Only a new inventory may unblock
// subsequent work. An arbitrary error or broken reply cannot do that.
const reports = prefixes.optional();
const unavailable = z.object({
  reason: z.literal('mailbox_unavailable'),
  phase: z.enum(['prepare', 'read', 'commit', 'refresh', 'present']),
  commits: reports,
}).strict();
// A read-only target query is answered at presentation, after the receiver
// has observed the consumer position. Missing or deferred is unknown.
const passedFrame = z.object({
  reason: z.literal('frame_acknowledged'), phase: z.literal('present'),
}).strict();
// An ACK and a targeted read can share one RPC. scode commits before
// presenting the target, so even a parameter error can follow a write.
const rejectedInput = z.object({reason:z.literal('invalid_params'), phase:z.literal('prepare')}).strict();
const rejectedTarget = passedFrame.extend({
  reason:z.enum([passedFrame.shape.reason.value, 'unknown_frame', 'window_token_invalid', 'window_out_of_range']),
  commits:reports,
});
const rejectedBudget = z.object({
  reason:z.literal('max_bytes_too_small'), phase:z.literal('present'), minimum:offset.positive(), commits:reports,
}).strict();

// Unmatched tokens need not produce a report. Each reported conversation
// does require at least one distinct submitted token, even on partial failure.
function reportsFit(input: ScodeInboxInput, entries: z.infer<typeof reports>): boolean {
  return !entries?.length || entries.length <= new Set(input.ack).size;
}

function canRescanAfterAck(error: unknown, input: ScodeInboxInput): boolean {
  if (!(error instanceof ScodeMailboxError) || !(error.cause instanceof RequestError)) return false;
  const {code, data} = error.cause;
  if (code === -32603) {
    const result = unavailable.safeParse(data);
    return result.success && reportsFit(input, result.data.commits);
  }
  if (code !== -32602) return false;
  if (rejectedInput.safeParse(data).success) return true;
  const budget = rejectedBudget.safeParse(data);
  const result = budget.success || input.read === undefined ? budget : rejectedTarget.safeParse(data);
  return result.success && reportsFit(input, result.data.commits);
}
const offer = z.object({
  text: z.string(),
  nextConversation: nonempty.optional(),
  commits: prefixes,
  frames: z.array(z.object({
    frameId: nonempty, conversation: nonempty, deliveryIds: z.array(nonempty), bytes: offset,
    delivery: z.enum(['steer', 'queue']).optional(),
    window: z.object({ index: offset, count: z.number().int().positive().safe() }).nullable(),
    complete: z.boolean(), redelivery: z.boolean(), ackToken: nonempty.optional(),
    fragment: z.object({start: offset, bytes:offset.positive(), offset, token:nonempty,
      sha256:z.string().regex(/^[a-f0-9]{64}$/)}).optional(),
    body: z.object({start: offset, sha256: z.string().regex(/^[a-f0-9]{64}$/)}).optional(),
  }).superRefine((frame, ctx) => {
    if ((frame.fragment && (!frame.window || frame.window.count > frame.bytes))
        || (frame.body && (!frame.ackToken || !frame.bytes))
        || (frame.window && frame.ackToken !== undefined) || (!frame.window && !frame.complete)
        || (frame.window && (frame.window.index >= frame.window.count
        || frame.complete !== (frame.window.index === frame.window.count - 1)))) {
      ctx.addIssue({ code: 'custom', message: 'Invalid mailbox window' });
    }
  })),
  unread: offset,
});
type Fragment = NonNullable<z.infer<typeof offer>['frames'][number]['fragment']>;
export type ScodeMailboxOffer = z.infer<typeof offer> & {
  readonly hostText?: string;
  readonly fragments?: () => AsyncIterable<{text:string; index:number; count:number; part:Fragment; last:boolean}>;
};

function sameFrame(frame: ScodeMailboxOffer['frames'][number], offer: ScodeMailboxOffer) {
  const next = offer.frames[0];
  return offer.frames.length === 1 && next && offer.unread > 0 && !offer.commits.length
    && next.frameId === frame.frameId && next.conversation === frame.conversation && next.bytes === frame.bytes
    && next.delivery === frame.delivery
    && next.deliveryIds.length === frame.deliveryIds.length
    && next.deliveryIds.every((id, i) => id === frame.deliveryIds[i]);
}

/** A conversation's first unread frame: the peer, the frame's start offset and
 * its first record's `deliveryId`. Budget keys are made of heads. */
export interface ScodeMailboxHead { conversation: string; start: number; deliveryId: string }

function frameRange(conversation: string, frameId: string) {
  if (!frameId.startsWith(conversation + ':')) throw new Error('Mailbox frame conversation differs');
  const offsets = /^:(0|[1-9][0-9]*)-(0|[1-9][0-9]*)$/.exec(frameId.slice(conversation.length));
  const start = Number(offsets?.[1]), end = Number(offsets?.[2]);
  if (!offsets || !Number.isSafeInteger(start) || !Number.isSafeInteger(end) || end <= start) {
    throw new Error('Mailbox frame lacks its original range or delivery identity');
  }
  return {start, end};
}

/** Check stream order before scheduling a wake and on the fresh commit read.
 * Offsets are local to a conversation. Filtered records can leave gaps. */
export function scodeMailboxRanges(offer: ScodeMailboxOffer) {
  const ends = new Map<string, number>();
  // The server refreshes after committing and before presenting. Only
  // confirmed prefixes set a floor. A refused head can still be unread.
  for (const report of offer.commits) {
    if (report.status !== 'refused') ends.set(report.conversation, report.to);
  }
  return offer.frames.map(frame => {
    const {start, end} = frameRange(frame.conversation, frame.frameId);
    if (!frame.deliveryIds.length) throw new Error('Mailbox frame lacks its original range or delivery identity');
    if (start < (ends.get(frame.conversation) ?? 0)) throw new Error('Overlapping ACP frame ranges');
    ends.set(frame.conversation, end);
    return { ...frame, start, end };
  });
}

export function scodeMailboxHeads(offer: ScodeMailboxOffer): ScodeMailboxHead[] {
  const heads = new Map<string, ScodeMailboxHead>();
  for (const {conversation, start, deliveryIds} of scodeMailboxRanges(offer)) {
    if (!heads.has(conversation)) heads.set(conversation, { conversation, start, deliveryId: deliveryIds[0] });
  }
  return [...heads.values()];
}

/** A response error can follow partial ACK commits. It is never evidence
 * that nothing happened; preserve the peer's diagnostic without retrying. */
export class ScodeMailboxError extends Error {
  constructor(message: string, readonly rpcError?: { code: number; data?: unknown }, cause?: unknown) {
    super(message, { cause }); this.name = 'ScodeMailboxError';
  }
}

/** JSON-encoded bytes of `text` inside a JSON string, quotes excluded: the
 * unit scode's `maxBytes` bounds (peerInput `textBytes: "json"`). */
function encodedTextBytes(text: string): number {
  return Buffer.byteLength(JSON.stringify(text)) - 2;
}

/** The text budget of one encoded MCP result. scode bounds `text` by its
 * JSON-encoded size, so the text and the result's empty envelope add up to
 * the encoded result exactly, without truncating or rewriting scode's tokens
 * or presentation. */
export function mailboxTextBudget(encodedResultBytes: number): number {
  if (!Number.isSafeInteger(encodedResultBytes) || encodedResultBytes < 4096 || encodedResultBytes > 65536) {
    throw new Error('Mailbox result budget must be a qualified value from 4096 to 65536 bytes');
  }
  return encodedResultBytes - Buffer.byteLength(JSON.stringify({ content: [{ type: 'text', text: '' }] }));
}

export interface ScodeMailbox {
  inbox(input: ScodeInboxInput): Promise<CallToolResult>;
  /** Read structured heads without acknowledging anything or copying text to disk. */
  inspect(): Promise<ScodeMailboxOffer>;
  close(): Promise<void>;
}

/** The explicit mailbox transport: no native queue operation, implicit
 * acknowledgement, reconnect or private message spool. The caller owns one
 * mailbox per binding. Only a host with a qualified native input budget
 * should opt into whole-frame reads. MCP and ACP always count JSON bytes. */
export function openScodeMailbox(connection: ScodeConnection, threadId: string, encodedResultBytes: number,
  maxTextBytes = mailboxTextBudget(encodedResultBytes), wholeTextBytes?: number,
  nativeEncoding: 'json' | 'utf8' = 'json',
  hooks?: { beforeAck(): void; manualResult(progress: Pick<ScodeMailboxOffer, 'commits' | 'unread'>): void }): ScodeMailbox & {
    acknowledged(head: ScodeMailboxHead, frameId: string): Promise<boolean>;
    inspectDelivery(phase?: 'inventory' | 'submission', begin?: boolean): Promise<ScodeMailboxOffer>;
    commit(tokens: string[], sameServer: () => boolean): Promise<Pick<ScodeMailboxOffer, 'commits' | 'unread'>>;
  } {
  nonempty.parse(threadId);
  if (connection.receiveHealth.inputOwner !== 'client') {
    throw new Error(`Mailbox reception requires negotiated client-owned peerInput version ${PEER_INPUT_VERSION}`);
  }
  const capability = requirePeerInput(connection.initialized);
  if (capability.textBytes !== 'json') {
    throw new Error('Mailbox reception requires a scode that bounds offer text by its JSON-encoded size; update scode');
  }
  if (!Number.isSafeInteger(maxTextBytes) || maxTextBytes < 1 || maxTextBytes > mailboxTextBudget(encodedResultBytes)) {
    throw new Error('Mailbox text budget exceeds its qualified tool-result budget');
  }
  const nativeLimit = nativeEncoding === 'json' ? CODEX_MAILBOX_SUBMISSION_BYTES : CLAUDE_MAILBOX_SUBMISSION_BYTES;
  if ((nativeEncoding !== 'json' && nativeEncoding !== 'utf8') || (wholeTextBytes !== undefined &&
      (!Number.isSafeInteger(wholeTextBytes) || wholeTextBytes < maxTextBytes || wholeTextBytes > nativeLimit))) {
    throw new Error('Invalid mailbox whole-frame budget');
  }
  let chain: Promise<unknown> = Promise.resolve();
  let closed = false;
  let gate: ScodeMailboxError | 'rescan' | undefined;
  const read = (input: ScodeInboxInput, sameServer?: () => boolean, maxBytes = maxTextBytes,
    firstConversation?: string): Promise<ScodeMailboxOffer> => {
    // Copy and validate now so a queued caller cannot mutate a later ACK.
    let validated: ScodeInboxInput;
    try { validated = scodeInboxInput.parse(input); }
    catch (error) { return Promise.reject(error); }
    const task = chain.then(async () => {
      if (closed || connection.closed) throw new Error('Mailbox owner is closed');
      if (gate instanceof ScodeMailboxError) throw gate;
      const recovering = gate === 'rescan';
      const hasAck = Boolean(validated.ack?.length);
      if (recovering && (hasAck || validated.read)) {
        throw new ScodeMailboxError('ACK outcome unknown. Read the current mailbox before continuing.');
      }
      if (sameServer && !sameServer()) throw new Error('Native connection changed before mailbox confirmation');
      if (hasAck) hooks?.beforeAck();
      const request = connection.request('_sudocode/session/peer_offer', {
        sessionId: connection.sessionId, threadId, maxBytes,
        ...(firstConversation && { firstConversation }),
        ...(validated.ack ? { ack: validated.ack } : {}),
        ...(validated.read ? { read: { frameId: validated.read, window: validated.window ?? 0,
          ...(validated.after ? { after: validated.after } : {}) } } : {}),
      });
      const verified = request.then(raw => {
        const response = offer.parse(raw);
        if (encodedTextBytes(response.text) > maxBytes) throw new Error('scode mailbox text exceeded its requested budget');
        if (!reportsFit(validated, response.commits) || response.unread < response.frames.length
            || (response.unread && !response.frames.length)) {
          throw new Error(recovering ? 'Invalid mailbox recovery inventory' : 'Invalid mailbox inventory');
        }
        if (hasAck || recovering) scodeMailboxRanges(response);
        return { ...response, hostText: hostText(response) };
      }, error => {
        const remote = error as { code?: unknown; data?: unknown } | null;
        throw new ScodeMailboxError(String(error), typeof remote?.code === 'number'
          ? { code: remote.code, data: remote.data } : undefined, error);
      });
      return new Promise<ScodeMailboxOffer>((resolve, reject) => {
        const timer = setTimeout(() => {
          gate = new ScodeMailboxError(hasAck
            ? 'Mailbox request timed out after 15000ms; ACK outcome unknown. Waiting for the original response'
            : 'Mailbox read timed out after 15000ms; waiting for the outstanding read to settle');
          reject(gate);
        }, 15000);
        verified.then(response => {
          clearTimeout(timer);
          // The original RPC finished with a verified result, so a later call
          // reads current state. The timed-out caller keeps its error.
          gate = undefined;
          resolve(response);
        }, error => {
          clearTimeout(timer);
          if (!hasAck) {
            gate = recovering ? 'rescan' : undefined;
          } else if (canRescanAfterAck(error, validated)) {
            gate = 'rescan';
          } else {
            // Apply the same fence whether the failure beat the timer or not.
            gate ??= new ScodeMailboxError('ACK outcome unknown. Reopen the mailbox owner before continuing.');
          }
          reject(error);
        });
      });
    });
    chain = task.catch(() => {});
    return task;
  };
  /** A fresh, lazy walk. Window cuts are tied to the private read budget.
   * Never reuse the display continuation or trust tokens in peer text. */
  async function* fragments(initial: ScodeMailboxOffer, budget: number) {
    const frame = initial.frames[0];
    const count = frame.window!.count, sha = frame.fragment!.sha256;
    const digest = createHash('sha256');
    let offset = 0, response = initial;
    for (let index = 0; index < count; index++) {
      const row = response.frames[0], part = row?.fragment;
      if (!row || !part || !sameFrame(frame, response) || row.window?.index !== index
          || row.window.count !== count || part.sha256 !== sha || part.offset !== offset
          || part.bytes > frame.bytes - offset) throw new Error('Mailbox fragment identity or range changed');
      const raw = Buffer.from(response.text);
      if (raw.toString() !== response.text || part.start > raw.length - part.bytes) {
        throw new Error('Invalid mailbox fragment span');
      }
      const slice = raw.subarray(part.start, part.start + part.bytes);
      const text = new TextDecoder('utf-8', { fatal:true, ignoreBOM:true }).decode(slice);
      digest.update(slice);
      offset += slice.length;
      if ((offset === frame.bytes) !== row.complete || (row.complete && digest.digest('hex') !== sha)) {
        throw new Error('Mailbox fragment sequence does not match the original body');
      }
      yield { text, index, count, part, last:row.complete };
      if (!row.complete) response = await read({read:frame.frameId, window:index + 1, after:part.token}, undefined, budget);
    }
  }
  // One serialized automatic evaluation per owner. Hold its choice through
  // every recheck. Manual reads, continuation tokens and ACKs stay independent.
  // Only a server returning a hint will ever receive the optional field.
  let firstConversation: string | undefined, nextConversation: string | undefined;
  return {
    async inbox(input) {
      const acknowledging = !!input.ack?.length;
      const {text, commits, unread} = await read(input);
      if (acknowledging) hooks?.manualResult({commits, unread});
      return { content: [{ type: 'text', text }] };
    },
    inspect: () => read({}),
    async acknowledged(head, frameId) {
      if (frameRange(head.conversation, frameId).start !== head.start) throw new Error('Wrong pending frame');
      let target: ScodeMailboxOffer;
      try { target = await read({read:frameId}); }
      catch (error) {
        if (error instanceof ScodeMailboxError && error.cause instanceof RequestError
            && error.cause.code === -32602 && passedFrame.safeParse(error.cause.data).success) return true;
        throw error;
      }
      const [frame] = scodeMailboxRanges(target);
      if (target.commits.length || !target.unread || target.frames.length !== 1 || frame.frameId !== frameId
          || frame.conversation !== head.conversation || frame.deliveryIds[0] !== head.deliveryId
          || (frame.window && frame.window.index !== 0)) throw new Error('Pending mailbox frame is unverified');
      return false;
    },
    async inspectDelivery(phase = 'submission', begin = false) {
      if (begin) {
        firstConversation = nextConversation;
        nextConversation = undefined;
      }
      const first = await read({}, undefined, maxTextBytes, firstConversation);
      if (begin && first.frames.length && first.unread > first.frames.length
          && !first.frames.some(f => f.conversation === first.nextConversation)) {
        nextConversation = first.nextConversation;
      }
      if (phase === 'inventory' || wholeTextBytes === undefined || first.frames.length !== 1) return first;
      const frame = first.frames[0];
      if (frame.window?.index !== 0 || !frame.bytes || (frame.bytes > wholeTextBytes && !frame.fragment)) return first;

      // Ask for exactly this head, without reordering independent conversations.
      const target = async (budget: number) => {
        const alone = await read({read: frame.frameId}, undefined, budget);
        const next = alone.frames[0];
        if (!sameFrame(frame, alone) || (next.window && next.window.index !== 0)
            || (frame.fragment && frame.fragment.sha256 !== (next.fragment?.sha256 ?? next.body?.sha256))) {
          throw new Error('Mailbox frame changed during whole-frame read');
        }
        return alone;
      };
      const initial = wholeTextBytes === maxTextBytes ? first : await target(wholeTextBytes);
      let alone = initial;
      if (alone.frames[0].window && frame.bytes <= wholeTextBytes) {
        // A successful first window already fits the renderer's worst-case
        // header, continuation and footer. A JSON string costs at most six
        // encoded bytes per UTF-8 byte. Only this private read can use that
        // extra room, once, and only for a body that might fit the host.
        const bodyBound = nativeEncoding === 'json' ? Math.min(wholeTextBytes, 6 * frame.bytes) : 6 * frame.bytes;
        const renderBound = maxTextBytes + bodyBound;
        if (renderBound > wholeTextBytes) alone = await target(renderBound);
      }
      if (alone.hostText) {
        const size = nativeEncoding === 'json' ? encodedTextBytes(alone.hostText) : Buffer.byteLength(alone.hostText);
        if (size <= wholeTextBytes) return alone;
      }
      // Use the native budget, never the expanded rendering budget, for
      // fragments. The original manual window stays readable on old peers.
      return frame.fragment && initial.frames[0].fragment
        ? { ...initial, fragments:() => fragments(initial, wholeTextBytes) } : first;
    },
    async commit(ack, sameServer) {
      const { commits, unread } = await read({ack}, sameServer);
      return { commits, unread };
    },
    async close() { closed = true; await chain; },
  };
}
