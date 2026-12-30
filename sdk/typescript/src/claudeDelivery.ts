import * as fs from 'node:fs';
import * as path from 'node:path';
import { performance } from 'node:perf_hooks';
import { z } from 'zod';
import type { ScodeConnection } from './scodeAcp';
import { mailboxTextBudget, openScodeMailbox, scodeInboxInput, scodeMailboxHeads,
  type ScodeInboxInput, type ScodeMailbox, type ScodeMailboxHead, type ScodeMailboxOffer } from './scodeMailbox';
import { journalHash, openCodexJournal } from './codexJournal';
import { CLAUDE_MAILBOX_SUBMISSION_BYTES as NATIVE_HOOK_BYTES, MAILBOX_DELIVERY_PROVENANCE } from './mailboxPresentation';
import { appendClaudeDelivery, createExclusive, holdClaudeDelivery, prepareClaudeDelivery } from './claudeWake';
import { beforeClaudeSubmission, claudeBoundary, claudeStoredInputs, claudeSubmission } from './claudeTranscript';
import { bindMailboxConsumption, mailboxEvidence, mailboxHeadKey, mailboxSubmissionProof, MailboxSubmissions } from './mailboxConsumption';

/** Encoded bound of a `scode_inbox` result. */
const RESULT_BYTES = 65536;
/** Preserve the original cut for all outstanding manual window tokens.
 * FileChanged can clip the middle of a long stderr even when both ends
 * survive. Bound automatic inputs separately, including identity and LF,
 * and require the full stored text hash before retirement. */
const MANUAL_HOOK_BYTES = 10_000;
const REDELIVERY_MS = 10 * 60_000;
const EVALUATE_MS = 60_000;
// FileChanged has no durable-input callback. Allow one early evidence check
// per automatic submission, coalesced across the session. Never retry here.
const RECEIPT_CHECK_MS = 3_000;
const HEARTBEAT_MS = 5_000;
const STALE_MS = 30_000;
const STANDBY = 'another bridge owns this session\'s deliveries';

const nonempty = z.string().min(1);
const keySchema = z.object({ conversation: nonempty, start: z.number().int().nonnegative().safe(), epoch: nonempty,
  part:z.number().int().positive().safe().optional() });
const slotSchema = z.object({ key: keySchema, n: z.number().int().min(1).max(3),
  delivery: mailboxSubmissionProof.extend({before: claudeBoundary.optional()}).optional() });
const GENERATION = /^[1-9][0-9]*$/;

export interface ClaudeDeliveryStatus {
  state: 'standby' | 'detached' | 'idle' | 'waiting' | 'submitted' | 'delivery_exhausted' | 'blocked' | 'closed';
  /** `<hash of the budget key>:<n>` of the latest delivery. */
  delivery?: string;
  deliveryId?: string;
  submissions?: number;
  /** The live bridge that owns deliveries while this one stands by. */
  owner?: number;
  detail?: string;
  error?: string;
}

export interface ClaudeDelivery {
  readonly manualInbox: boolean;
  /** The bound Agent; the loaded scode session must prove it is this one. */
  readonly actor: string;
  /** The native root the mailbox binds: the Claude Code session id. */
  readonly threadId: string;
  /** An attached session called send or inbox. Diagnostic and directory reads are passive. */
  called(): void;
  /** Open the mailbox of a connection whose Node identity was verified. */
  attach(connection: ScodeConnection, confirmed?: (unread: number) => void): ScodeMailbox;
  /** Stop delivering from the attached mailbox and drain its acknowledgements. */
  detach(): Promise<void>;
  /** scode's unread count changed. */
  unread(count: number): void;
  status(): ClaudeDeliveryStatus;
  close(): Promise<void>;
}

/**
 * Budgeted delivery of one Claude Code session's mailbox offers into its spool.
 *
 * A budget key is (conversation, start of its head frame, epoch). The epoch is
 * the mtime of the session's latest send or inbox call, stored in
 * `<session>.delivery.epoch`, which every bridge of the session touches, or
 * `none`. Each key has three deliveries, each logged and synced before its
 * spool entry is written. A head is delivered again only while it is unread
 * and at least ten minutes after this bridge last presented it. The spacing is
 * kept per head by time alone: scode's unread count is a polled hint that can
 * read zero for a moment, and a head that is offered again with the same start
 * was never committed. Retire only on a complete native transcript match
 * against a current ACP proof, or through explicit inbox recovery.
 *
 * One bridge per session writes the log and the spool. Its claim is the
 * highest generation in `<session>.delivery.owner/`, created exclusively (a
 * hard link of a complete file) and holding its pid; its mtime is a heartbeat.
 * Another bridge stands by while the claim is fresh and its pid lives, and
 * takes over a stale or dead claim by creating the next generation.
 */
export function openClaudeDelivery(options: { manualInbox: boolean; stateDirectory: string; sessionId: string; actor: string; spool: string; projects: string }): ClaudeDelivery {
  const { sessionId, actor, spool } = options;
  const base = path.join(options.stateDirectory, `${sessionId}.delivery`);
  const owners = base + '.owner', epochFile = base + '.epoch';
  fs.mkdirSync(owners, { recursive: true, mode: 0o700 });
  const claimFile = (generation: number) => path.join(owners, String(generation));
  const top = () => Math.max(0, ...fs.readdirSync(owners).filter(name => GENERATION.test(name)).map(Number));
  const alive = (pid: unknown) => {
    if (typeof pid !== 'number' || !Number.isSafeInteger(pid) || pid <= 0) return false;
    try { process.kill(pid, 0); return true; } catch (error) { return (error as NodeJS.ErrnoException).code === 'EPERM'; }
  };
  const headId = (head: ScodeMailboxHead, part = 0) => JSON.stringify([head.conversation, head.start, part]);
  const maxTextBytes = Math.min(mailboxTextBudget(RESULT_BYTES),
    MANUAL_HOOK_BYTES - MAILBOX_DELIVERY_PROVENANCE.length - 1);
  const wholeTextBytes = NATIVE_HOOK_BYTES - Buffer.byteLength(claudeSubmission('')) - 1;

  let generation: number | undefined, holder: number | undefined, failure: string | undefined;
  let log: ReturnType<typeof openCodexJournal> | undefined;
  let mailbox: { raw: ReturnType<typeof openScodeMailbox>; consumption: ReturnType<typeof bindMailboxConsumption>;
    confirmed?: (unread: number) => void } | undefined;
  type Slot = z.infer<typeof slotSchema>;
  const submissions = new MailboxSubmissions<NonNullable<Slot['delivery']>>();
  const slots = new Map<string, number>(), presented = new Map<string, number>();
  let lastDelivery: string | undefined;
  let pending: ReturnType<typeof holdClaudeDelivery>;
  const remember = (hash: string, { key, n, delivery }: Slot) => {
    slots.set(hash, n);
    if (delivery) submissions.addDelivery(key, delivery, delivery);
    lastDelivery = `${hash}:${n}`;
    return lastDelivery;
  };
  let status: ClaudeDeliveryStatus = { state: 'idle' };
  let closed = false, chain: Promise<void> = Promise.resolve();
  const owns = () => generation !== undefined && top() === generation;

  /** Become the writer unless a live bridge holds a fresh claim. */
  const claim = (): boolean => {
    const current = top();
    if (current) {
      try {
        const file = claimFile(current), { pid } = JSON.parse(fs.readFileSync(file, 'utf8')) as { pid?: unknown };
        if (Date.now() - fs.statSync(file).mtimeMs < STALE_MS && alive(pid)) { holder = pid as number; return false; }
      } catch (error) {
        // A newer generation replaced it meanwhile; look again on the next beat.
        if ((error as NodeJS.ErrnoException).code === 'ENOENT') return false;
        throw error;
      }
    }
    if (!createExclusive(owners, String(current + 1), JSON.stringify({ pid: process.pid }))) return false;
    generation = current + 1; holder = undefined;
    for (const name of fs.readdirSync(owners)) {
      if (GENERATION.test(name) && Number(name) < generation) fs.rmSync(path.join(owners, name), { force: true });
    }
    return true;
  };
  const own = () => {
    const journal = openCodexJournal(base + '.jsonl', { kind: 'claude-mailbox-delivery-v1', sessionId, actor });
    try {
      slots.clear(); submissions.clear(); lastDelivery = undefined;
      for (const value of journal.records) {
        const row = slotSchema.parse(value), hash = journalHash(row.key);
        if (row.n !== (slots.get(hash) ?? 0) + 1) throw new Error('Delivery journal slots are not contiguous');
        remember(hash, row);
      }
      pending = holdClaudeDelivery(spool, 'recover');
    } catch (error) { journal.close(); throw error; }
    log = journal; status = { state: 'idle' };
    void evaluate();
  };
  const beat = () => {
    if (closed) return;
    try {
      if (generation === undefined) { if (claim()) own(); }
      else if (!owns()) { log?.close(); log = undefined; generation = undefined; }
      else {
        const now = new Date();
        fs.utimesSync(claimFile(generation), now, now);
        if (!log) own();
      }
      failure = undefined;
    } catch (error) { failure = String(error); }
  };

  const epoch = () => {
    try { return String(Math.trunc(fs.statSync(epochFile).mtimeMs)); } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') return 'none';
      throw error;
    }
  };
  let early: NodeJS.Timeout | undefined;
  const finishPending = (retired: boolean) => {
    if (!pending) return false;
    const {heads} = pending.entry;
    try { pending.finish(retired); }
    catch (error) {
      throw new Error('Pending Claude hook could not be settled. Inspect the spool before recovery. Do not repeat the ACK.', {cause:error});
    }
    pending = undefined;
    // An unclaimed mixed manual presentation is obsolete as a whole.
    // Release its spacing so the still-unread peers can be offered alone.
    for (const head of heads) {
      if (retired) presented.delete(headId(head));
      else presented.set(headId(head), performance.now());
    }
    return retired;
  };
  const releasePending = (commits: ScodeMailboxOffer['commits']) =>
    !!pending && finishPending(pending.entry.heads.some(head => commits.some(report =>
      report.status !== 'refused' && report.conversation === head.conversation
      && report.from <= head.start && head.start < report.to)));
  const cancelEarly = () => { clearTimeout(early); early = undefined; };
  const evaluate = (mode: 'normal' | 'after-commit' | 'receipt' = 'normal',
    stillAttached?: () => boolean): Promise<void> => {
    const task = chain.then(async () => {
      if (closed || !log || !mailbox || (stillAttached && !stillAttached())) return;
      try {
        const journal = log, attached = mailbox;
        const currentOwner = () => !closed && journal === log && mailbox === attached && owns();
        const offer = await attached.raw.inspectDelivery('submission', mode !== 'receipt');
        if (!currentOwner()) return;
        const heads = scodeMailboxHeads(offer);
        if (offer.unread && !heads.length) throw new Error('Unread mailbox has no offered head');
        if (pending) {
          // A scan may defer a contact even with unread=0. Only an exact
          // target read can distinguish that from a crossed read position.
          const {heads:old, frameIds} = pending.entry;
          if (!old.length || (frameIds && frameIds.length !== old.length)) {
            throw new Error('Invalid interrupted Claude presentation');
          }
          let retired = false;
          for (const [i, head] of old.entries()) {
            const id = frameIds?.[i];
            const current = heads.find(h => h.conversation === head.conversation);
            if (current?.start === head.start && current.deliveryId === head.deliveryId
                && (!id || offer.frames.find(f => f.conversation === head.conversation)?.frameId === id)) continue;
            if (!id) throw new Error('mailbox_recovery_required: missing original Claude frame identity');
            retired = await attached.raw.acknowledged(head, id);
            if (!currentOwner()) return;
            if (retired) break;
          }
          finishPending(retired);
        }
        const now = performance.now();
        for (const [id, at] of presented) if (now - at >= REDELIVERY_MS) presented.delete(id);
        if (!heads.length) { cancelEarly(); status = { state: 'idle' }; return; }
        if (!offer.text) throw new Error('Unread mailbox offer has no presentation');
        const receipts = attached.consumption.receipts(offer);
        const candidates = submissions.matching(offer.fragments ? heads.map(mailboxHeadKey) : receipts);
        const stored = candidates.size
          ? await claudeStoredInputs(options.projects, sessionId, candidates, currentOwner) : undefined;
        if (!currentOwner()) return;
        const { confirmed, ambiguous, unavailable, held, canCommit } = mailboxEvidence(candidates, proof => {
          if (!stored) return {receipts:proof.receipts, state:'unavailable'};
          if (stored.duplicates.has(proof.textHash)) return {receipts:proof.receipts, state:'duplicate'};
          if (stored.matches.has(proof.textHash)) return {receipts:proof.receipts, state:'confirmed', more:proof.more};
        });
        if (canCommit && (offer.fragments || attached.consumption.hasConfirmedHead(offer, confirmed))) {
          const progress = await attached.consumption.commit(confirmed, currentOwner);
          // Closing drains an already issued commit before the writer
          // relinquishes its claim. A successor has a different journal.
          if (progress && journal === log && owns()) releasePending(progress.commits);
          if (!currentOwner()) return;
          // Only the verified range result is evidence. A reply, spool write
          // or empty unread hint must never produce this observation.
          if (progress && attached.confirmed) {
            try { attached.confirmed(progress.unread); }
            catch (error) { process.stderr.write(`Could not audit Claude receipt: ${String(error)}\n`); }
          }
          if (progress || !offer.fragments) {
            if (progress?.unread === 0) cancelEarly();
            status = { state: progress?.unread === 0 ? 'idle' : 'waiting' };
            if (progress?.unread && mode !== 'after-commit') {
              void evaluate('after-commit', currentOwner);
            }
            return;
          }
        }
        // A missing proof is never a short-interval wake or a retry.
        if (mode === 'receipt' && !(offer.fragments && confirmed.size)) {
          if (status.state === 'submitted') status = { state:'waiting' };
          return;
        }
        const current = epoch();
        let exhausted: ClaudeDeliveryStatus | undefined;
        for (const head of heads) {
          const selected = await attached.consumption.presentation(offer, head.conversation, held, confirmed);
          if (!selected || !currentOwner()) continue;
          const key = { conversation: head.conversation, start: head.start, epoch: current,
            ...(selected.part ? {part:selected.part} : {}) };
          const hash = journalHash(key), n = (slots.get(hash) ?? 0) + 1;
          // A receipt check can advance to an unseen fragment, never
          // redeliver an earlier one or consume its retry budget.
          if (mode === 'receipt' && (!selected.part || n !== 1)) continue;
          if (n > 3) { exhausted ??= { state: 'delivery_exhausted', deliveryId: head.deliveryId, submissions: 3 }; continue; }
          const shown = presented.get(headId(head, selected.part));
          if (shown !== undefined && now - shown < REDELIVERY_MS) continue;
          const automatic = selected.receipts.length > 0;
          submissions.requirePresentation(heads, automatic, options.manualInbox);
          const before = automatic ? await beforeClaudeSubmission(options.projects, sessionId) : undefined;
          const text = automatic ? claudeSubmission(selected.text) : MAILBOX_DELIVERY_PROVENANCE + '\n' + offer.text;
          if (Buffer.byteLength(text) + 1 > (automatic ? NATIVE_HOOK_BYTES : MANUAL_HOOK_BYTES)) {
            throw new Error('Claude submission exceeded its budget; presentation was not truncated');
          }
          const proof = automatic ? { textHash: journalHash(text), receipts:selected.receipts, before,
            ...(selected.followingStarts && {followingStarts:selected.followingStarts}),
            ...(selected.more && {more:selected.more}) } : undefined;
          if (!currentOwner()) return;
          if (!prepareClaudeDelivery(spool, heads, head, offer.unread > offer.frames.length,
            {last:lastDelivery, owns:currentOwner})) continue;
          if (!currentOwner()) return;
          // The number and proof are durable before a hook can see the entry.
          const slot: Slot = { key, n, ...(proof && { delivery: proof }) };
          journal.append(slot);
          const delivery = remember(hash, slot);
          const deliveredHeads = automatic ? [head] : heads;
          for (const each of deliveredHeads) presented.set(headId(each, selected.part), now);
          status = { state: 'submitted', delivery, deliveryId: head.deliveryId, submissions: n };
          const frameIds = deliveredHeads.map(h => offer.frames.find(f => f.conversation === h.conversation)!.frameId);
          appendClaudeDelivery(spool, { delivery, heads:deliveredHeads, frameIds, text });
          if (automatic) {
            cancelEarly();
            early = setTimeout(() => {
              early = undefined;
              void evaluate('receipt', () => log === journal && mailbox === attached);
            }, RECEIPT_CHECK_MS);
            early.unref();
          }
          return;
        }
        if (ambiguous.size) throw new Error('Duplicate Claude mailbox input in the same submission interval');
        status = exhausted ?? (unavailable.size
          ? { state: 'waiting', detail: 'Waiting for a complete Claude session history before retrying' }
          : { state: 'waiting' });
      } catch (error) { status = { ...status, state: 'blocked', error: String(error) }; }
    });
    chain = task; return task;
  };

  beat();
  const heartbeat = setInterval(beat, HEARTBEAT_MS);
  const periodic = setInterval(() => { void evaluate(); }, EVALUATE_MS);
  heartbeat.unref(); periodic.unref();
  const release = async () => {
    cancelEarly();
    const previous = mailbox;
    mailbox = undefined;
    await chain;
    await previous?.raw.close();
  };
  return {
    actor,
    manualInbox: options.manualInbox,
    threadId: sessionId,
    called() {
      try {
        const now = new Date();
        try { fs.utimesSync(epochFile, now, now); } catch (error) {
          if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
          fs.writeFileSync(epochFile, '', { flag: 'a', mode: 0o600 });
        }
      } catch (error) { process.stderr.write(`Delivery epoch not renewed: ${String(error)}\n`); }
    },
    attach(connection, confirmed) {
      const opened = openScodeMailbox(connection, sessionId, RESULT_BYTES, maxTextBytes, wholeTextBytes, 'utf8', {
        beforeAck() {
          if (closed || !log || !owns() || mailbox?.raw !== opened) throw new Error('Claude mailbox owner changed');
          if (pending) throw new Error('mailbox_recovery_required: waiting for the earlier Claude ACK');
          pending = holdClaudeDelivery(spool, 'reserve');
        },
        manualResult({commits, unread}) {
          if (owns() && releasePending(commits) && unread) void evaluate('after-commit');
        },
      });
      const consumption = bindMailboxConsumption(opened, { actor, threadId: sessionId, acpSessionId: connection.sessionId },
        async () => {
          if (closed || mailbox?.raw !== opened || !owns() || connection.closed) throw new Error('Claude mailbox owner changed');
        });
      mailbox = { raw: opened, consumption, confirmed };
      void evaluate();
      return {
        ...opened,
        async inbox(input: ScodeInboxInput) {
          const request = scodeInboxInput.parse(input);
          if (!request.ack?.length) return opened.inbox(request);
          // A manual ACK must observe any in-flight spool append. Do not
          // let an evaluation using an earlier offer append after the ACK.
          const task = chain.then(() => {
            if (closed || !log || !owns() || mailbox?.raw !== opened) throw new Error('Claude mailbox owner changed');
            return opened.inbox(request);
          });
          chain = task.then(() => {}, () => {});
          return task;
        },
      };
    },
    detach: release,
    unread(count) {
      if (count > 0) { void evaluate(); return; }
      // A hint: the next offer is authoritative, and the spacing stays.
      chain = chain.then(() => { status = { state: 'idle' }; });
    },
    status() {
      if (closed) return { state: 'closed' };
      if (failure) return { state: 'blocked', error: failure };
      if (generation === undefined) return { state: 'standby', detail: STANDBY, ...(holder ? { owner: holder } : {}) };
      if (!mailbox) return { state: 'detached' };
      return { ...status };
    },
    async close() {
      if (closed) return;
      closed = true;
      clearInterval(heartbeat); clearInterval(periodic);
      await release();
      log?.close(); log = undefined;
      // A stale heartbeat lets a standing-by bridge take over on its next beat.
      try { if (owns()) fs.utimesSync(claimFile(generation!), 0, 0); } catch { /* it takes over after STALE_MS */ }
      generation = undefined;
    },
  };
}
