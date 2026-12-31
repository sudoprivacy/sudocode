import { z } from 'zod';
import { hostText, requireReceiptPath } from './mailboxPresentation';
import { journalHash, type openCodexJournal } from './codexJournal';
import { scodeMailboxRanges, type openScodeMailbox, type ScodeMailboxHead, type ScodeMailboxOffer } from './scodeMailbox';

const digest = z.string().regex(/^[0-9a-f]{64}$/);
export const MAX_MAILBOX_SUBMISSIONS = 3;
export const mailboxSlot = z.object({
  key:z.object({conversation:z.string().min(1), start:z.number().int().nonnegative().safe(),
    epoch:z.string().min(1), part:z.number().int().positive().safe().optional()}),
  n:z.number().int().min(1).max(MAX_MAILBOX_SUBMISSIONS),
  // Older slots have no clock. Never backfill it or use it to authorize a retry.
  reservedAt:z.string().datetime().optional(),
});

/** Capture the local time just before syncing the slot. It says nothing
 * about peer arrival, native acceptance, or consumption. */
export function reserveMailboxSlot<T extends z.infer<typeof mailboxSlot>>(
  journal: Pick<ReturnType<typeof openCodexJournal>, 'append'>, slot: T,
) {
  const recorded = {...slot, reservedAt:new Date().toISOString()};
  journal.append(recorded);
  return recorded;
}

// A non-final part cannot retire a frame. This negative hint only saves
// a redundant read. Its absence never authorizes a commit.
export const mailboxSubmissionProof = z.object({
  textHash: digest, receipts: z.array(digest).min(1), more:z.literal(true).optional(),
  // The slot key already carries the first start. Only a multi-frame
  // input can expose a later frame after a shorter commit.
  followingStarts: z.array(z.number().int().positive().safe()).min(1).optional(),
});

type Proof = z.infer<typeof mailboxSubmissionProof>;
type Presentation = Omit<Proof, 'textHash'> & {text:string; part?:number; delivery?:'steer'};
// Head identity locates journal candidates even before a private window
// read. Only exact receipts are evidence of consumption.
type Head = Pick<ScodeMailboxHead, 'conversation' | 'start'>;
export const mailboxHeadKey = ({conversation, start}: Head) =>
  'head:' + JSON.stringify([conversation, start]);
const unindexedBatch = (head: Head) => 'unindexed:' + head.conversation;

/** Rebuild from the existing submission journal. Any attempt can prove
 * consumption. A later retry cannot replace evidence for an earlier one.
 * Keys locate candidates only. Each host verifies its own durable inputs. */
export class MailboxSubmissions<T> {
  private readonly byKey = new Map<string, Set<T>>();

  add(keys: readonly string[], submission: T) {
    for (const key of keys) {
      const values = this.byKey.get(key) ?? new Set<T>();
      values.add(submission);
      this.byKey.set(key, values);
    }
  }

  addDelivery(head: Head, {receipts, followingStarts}: Proof, submission: T) {
    const keys = [mailboxHeadKey(head), ...receipts];
    if (followingStarts) {
      if (followingStarts.length + 1 !== receipts.length) throw new Error('Incomplete mailbox submission offsets');
      let previous = head.start;
      for (const start of followingStarts) {
        if (start <= previous) throw new Error('Unordered mailbox submission offsets');
        keys.push(mailboxHeadKey({conversation:head.conversation, start}));
        previous = start;
      }
    } else if (receipts.length > 1) {
      // Earlier automatic journals know the first offset only. The
      // remaining opaque receipts can match structured input, but no
      // manual inventory of this conversation can exclude a replay.
      keys.push(unindexedBatch(head));
    }
    this.add(keys, submission);
  }

  // Manual text covers the whole visible batch, including conversations
  // other than the one being charged. A reconnect can remove the metadata
  // needed to recognize an earlier automatic submission. The journal can
  // prevent that downgrade, but can never prove receipt by itself.
  requirePresentation(heads: readonly Head[], automatic: boolean, manualInbox: boolean) {
    if (!automatic && heads.some(head =>
      this.byKey.has(mailboxHeadKey(head)) || this.byKey.has(unindexedBatch(head)))) {
      throw new Error('mailbox_recovery_required: a previous host delivery may overlap this manual offer. Restore structured mailbox input and native history to reconcile the original delivery.');
    }
    requireReceiptPath(automatic, manualInbox);
  }

  matching(keys: readonly string[]): Set<T> {
    const found = new Set<T>();
    for (const key of keys) for (const value of this.byKey.get(key) ?? []) found.add(value);
    return found;
  }

  clear() { this.byKey.clear(); }
}

/** An incomplete observation holds only the affected receipts. Never spend
 * a retry on an input we cannot check. A uniquely attested independent
 * attempt still proves the same input. Only a complete negative observation
 * leaves an attempted receipt eligible for ordinary retry. */
export function mailboxEvidence<T>(candidates: ReadonlySet<T>,
  inspect: (row: T) => { receipts: readonly string[]; state: 'confirmed' | 'duplicate' | 'unavailable'; more?:true } | undefined) {
  let canCommit = false;
  const confirmed = new Set<string>(), ambiguous = new Set<string>(), unavailable = new Set<string>();
  const byState = { confirmed, duplicate:ambiguous, unavailable };
  for (const row of candidates) {
    const evidence = inspect(row);
    if (!evidence) continue;
    if (evidence.state === 'confirmed' && !evidence.more) canCommit = true;
    for (const id of evidence.receipts) byState[evidence.state].add(id);
  }
  for (const id of confirmed) { ambiguous.delete(id); unavailable.delete(id); }
  return { confirmed, ambiguous, unavailable, canCommit, held:new Set([...confirmed, ...ambiguous, ...unavailable]) };
}

/** One ACP proof format and commit path for every native host. The host must
 * prove its own complete durable input before supplying confirmed hashes. */
export function bindMailboxConsumption(
  raw: ReturnType<typeof openScodeMailbox>,
  binding: { actor: string; threadId: string; acpSessionId: string },
  requireQualified: () => Promise<void>,
) {
  const { actor, threadId, acpSessionId } = binding;
  // The ACP token binds the rendered body, range and receiver. Persist only
  // a fingerprint, never the token or message. Redelivery flags, numbering
  // and the unread footer can change between observations.
  const frames = (offer: ScodeMailboxOffer) => scodeMailboxRanges(offer).map(frame => ({
    ...frame,
    receipt: frame.ackToken && frame.body && !frame.window && frame.complete
      ? journalHash([actor, threadId, acpSessionId, frame.frameId, frame.deliveryIds, frame.bytes, frame.body.sha256, frame.ackToken])
      : undefined,
  }));
  function receipts(offer: ScodeMailboxOffer, ranges = frames(offer)): string[] {
    if (!offer.hostText) return [];
    const result = ranges.flatMap(frame => frame.receipt ? [frame.receipt] : []);
    // One prompt has one receipt policy. Keep mixed batches recoverable.
    return result.length === offer.frames.length ? result : [];
  }
  // Only the verified native prefix can advance this walk. Neither a
  // journal record nor a previous ACK token establishes any progress.
  async function nextFragment(offer: ScodeMailboxOffer, confirmed: ReadonlySet<string>,
    held: ReadonlySet<string>): Promise<{ pending?: Presentation; token?: string }> {
    const [frame] = scodeMailboxRanges(offer);
    const identity = journalHash([actor, threadId, acpSessionId, frame.frameId, frame.deliveryIds, frame.bytes,
      frame.fragment!.sha256, frame.window!.count]);
    let receipt = identity;
    for await (const {index, count, part, text, last} of offer.fragments!()) {
      // Stable across redeliveries. Bind each part to the prior prefix, not
      // to volatile renderer numbering or the total number of unread frames.
      const prefix = '[Peer message ' + identity + ', part ' + (index + 1) + '/' + count
        + (last ? ', end of message]' : ', incomplete; wait for the remaining parts]') + '\n';
      receipt = journalHash([receipt, part.token, part.offset, part.bytes, prefix, text]);
      if (!confirmed.has(receipt)) {
        if (held.has(receipt)) return {};
        return {pending:{text:prefix + text, receipts:[receipt], part:index, ...(!last && {more:true})}};
      }
      if (last) return { token:part.token };
    }
    throw new Error('Incomplete mailbox fragment walk');
  }
  // Charge one conversation, submit exactly its authenticated bodies and
  // persist exactly their receipts. Never split the joined text on a delimiter.
  async function presentation(offer: ScodeMailboxOffer, conversation: string, held: ReadonlySet<string>,
    confirmed: ReadonlySet<string>): Promise<Presentation | undefined> {
    if (offer.fragments) {
      if (offer.frames[0].conversation !== conversation) return;
      return (await nextFragment(offer, confirmed, held)).pending;
    }
    const ranges = frames(offer), all = receipts(offer, ranges);
    // With no structure we cannot exclude a body that is already on hold.
    if (!all.length) return held.size ? undefined : {text:offer.text, receipts:all};
    const selected: string[] = [], subset: typeof ranges = [];
    for (const [index, frame] of ranges.entries()) {
      if (frame.conversation !== conversation) continue;
      // A changed earlier frame can hide an already confirmed suffix.
      // Present the new prefix alone, then let commit join the proofs.
      if (held.has(all[index])) break;
      selected.push(all[index]);
      subset.push(frame);
    }
    if (!selected.length) return;
    const text = selected.length === all.length ? offer.hostText : hostText({...offer, frames:subset});
    if (!text) throw new Error('Missing verified mailbox bodies');
    // One presentation must preserve every record's scheduling constraint.
    // Legacy, fragmented and mixed offers keep the queued path.
    return {text, receipts:selected,
      ...(subset.length > 1 && {followingStarts:subset.slice(1).map(frame => frame.start)}),
      ...(subset.every(f => f.delivery === 'steer') && {delivery:'steer' as const})};
  }
  function hasConfirmedHead(offer: ScodeMailboxOffer, confirmed: ReadonlySet<string>) {
    const seen = new Set<string>();
    return frames(offer).some(({conversation, receipt}) => {
      if (seen.has(conversation)) return false;
      seen.add(conversation);
      return !!receipt && confirmed.has(receipt);
    });
  }
  async function commit(confirmed: ReadonlySet<string>, sameServer: () => boolean) {
    // Re-read the authoritative unread prefix. No token is recovered
    // from display text, the wake journal, or a previous ACP connection.
    await requireQualified();
    const offer = await raw.inspectDelivery();
    const current = frames(offer);
    const tokens: string[] = [];
    const through = new Map<string, { start: number; end: number }>();
    if (offer.fragments) {
      const { token } = await nextFragment(offer, confirmed, confirmed);
      if (!token) return;
      // The final window authenticates the entire range. The walk just
      // matched every part, including that last one, in this session.
      const [{conversation, start, end}] = current;
      tokens.push(token);
      through.set(conversation, {start, end});
    } else {
      const gaps = new Set<string>();
      for (const frame of current) {
        const last = through.get(frame.conversation);
        if (!frame.receipt || !frame.ackToken || !confirmed.has(frame.receipt)) {
          gaps.add(frame.conversation);
          continue;
        }
        if (gaps.has(frame.conversation)) continue;
        through.set(frame.conversation, { start: last?.start ?? frame.start, end: frame.end });
        tokens.push(frame.ackToken);
      }
    }
    if (!tokens.length) return;
    await requireQualified();
    const { commits, unread } = await raw.commit(tokens, sameServer);
    for (const report of commits) {
      const range = through.get(report.conversation);
      // The register can precede the first visible frame (filtered records),
      // but a report starting inside that frame cannot prove our prefix.
      if (!range || report.status === 'refused' || report.to !== range.end || report.from > range.start) {
        throw new Error('Mailbox did not confirm the expected consumption range');
      }
      through.delete(report.conversation);
    }
    if (through.size) throw new Error('Missing mailbox consumption result');
    // Only a verified commit can trigger a follow-up. The refreshed
    // count covers frames hidden by the offer budget or arriving during
    // the ACK. Do not carry preview bodies or tokens into the next read.
    return { commits, unread };
  }
  return { receipts, presentation, hasConfirmedHead, commit };
}
