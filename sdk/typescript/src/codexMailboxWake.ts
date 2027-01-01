import { performance } from 'node:perf_hooks';
import { isDeepStrictEqual } from 'node:util';
import { z } from 'zod';
import { CodexRequestError, type CodexConnection, type CodexNotification } from './codexConnection';
import { type bindMailboxConsumption, mailboxEvidence, mailboxHeadKey, mailboxSlot, mailboxSubmissionProof,
  MailboxSubmissions, MAX_MAILBOX_SUBMISSIONS, reserveMailboxSlot } from './mailboxConsumption';
import { journalHash, openCodexJournal } from './codexJournal';
import { CODEX_MAILBOX_SUBMISSION_BYTES, MAILBOX_DELIVERY_PROVENANCE, MAILBOX_HOST_RECEIPT } from './mailboxPresentation';

const nonempty = z.string().min(1);
const cursor = nonempty.nullish();
const user = z.object({ type: z.literal('userMessage'), clientId: nonempty.nullish() });
const item = z.object({ type: nonempty }).passthrough();
const turnStatus = z.enum(['completed', 'failed', 'interrupted', 'inProgress']);
const turn = z.object({ id: nonempty, status: turnStatus,
  itemsView: z.literal('full').optional(), items: z.array(item) });
const headSchema = z.object({ conversation: nonempty, start: z.number().int().nonnegative().safe(), deliveryId: nonempty });
export type CodexMailboxHead = z.infer<typeof headSchema>;
const digest = z.string().regex(/^[0-9a-f]{64}$/);
const partNumber = z.number().int().nonnegative().safe();
const offerSchema = z.object({ heads: z.array(headSchema), text: z.string(), receipts: z.array(digest).optional(),
  followingStarts:mailboxSubmissionProof.shape.followingStarts,
  delivery:z.literal('steer').optional(), part:partNumber.optional(), more:z.literal(true).optional() });
const slotSchema = mailboxSlot.extend({ clientId: nonempty,
  // Absent on old journals and manual offers. The budget still applies.
  // Queue receipts must follow the observed boundary. A steer receipt
  // must belong to the exact turn named in the original request.
  delivery: mailboxSubmissionProof.extend({ afterTurn: nonempty.optional(), inTurn: nonempty.optional() })
    .refine(row => !row.afterTurn || !row.inTurn, 'Conflicting delivery boundaries').optional() });
const isWake = (id: string) => id.startsWith('scode-wake:');

function submission(threadId: string, clientUserMessageId: string, text: string, header: string) {
  return { threadId, clientUserMessageId,
    input: [{ type: 'text', text: header + '\n' + text }] };
}

/** A separate bound for encoded queue-add params: the provenance and identity
 * are measured here, and scode bounds the offer text by its JSON-encoded size.
 * The tool-result bound alone does not cover the model-facing input the native
 * queue carries. */
export function mailboxSubmissionTextBudget(actor: string, threadId: string, encodedSubmissionBytes: number): number {
  nonempty.parse(actor); nonempty.parse(threadId);
  if (!Number.isSafeInteger(encodedSubmissionBytes) || encodedSubmissionBytes < 4096 || encodedSubmissionBytes > CODEX_MAILBOX_SUBMISSION_BYTES) {
    throw new Error(`Mailbox submission budget must be qualified from 4096 to ${CODEX_MAILBOX_SUBMISSION_BYTES} bytes`);
  }
  const overhead = Math.max(...[MAILBOX_DELIVERY_PROVENANCE, MAILBOX_HOST_RECEIPT].map(header =>
    Buffer.byteLength(JSON.stringify(submission(threadId, `scode-wake:${actor}:${'0'.repeat(64)}:${MAX_MAILBOX_SUBMISSIONS}`, '', header)))));
  const budget = encodedSubmissionBytes - overhead;
  if (budget < 1) throw new Error('Mailbox submission identity and provenance exceed the qualified budget');
  return budget;
}

export interface CodexMailboxSnapshot {
  loaded: boolean;
  idle: boolean;
  /** The lost-submission timer may accrue while this snapshot holds. */
  recoveryIdle: boolean;
  queueEmpty: boolean;
  epoch: string;
  newestTurn?: string;
  activeTurn?: string;
  queued: ReadonlySet<string>;
  running: ReadonlySet<string>;
  finished: ReadonlySet<string>;
  /** Only exact, non-deferred user inputs in completed stored turns qualify.
   * A terminal ID on its own remains only a wake-budget observation. */
  storedInputs?: ReadonlyMap<string, string>;
  /** A candidate client ID occurred more than once in its delivery interval. */
  ambiguousInputs?: ReadonlySet<string>;
  /** No observation interval can be established for this submission. */
  missingBoundaries?: ReadonlySet<string>;
}

async function readCodexMailboxThread(native: CodexConnection, threadId: string, includeTurns: boolean) {
  const { thread } = z.object({ thread: z.object({ id: nonempty,
    historyMode: z.enum(['legacy', 'paginated']).optional(), ephemeral: z.boolean().optional(),
    status: z.object({ type: z.enum(['idle', 'active', 'notLoaded', 'systemError']) }), turns: z.array(turn) }),
  }).parse(await native.request('thread/read', { threadId, includeTurns }));
  if (thread.id !== threadId) throw new Error('Native mailbox thread identity differs');
  if (thread.status.type === 'systemError') throw new Error('Native mailbox thread has a system error; state unknown');
  return thread;
}

// Stock Codex keeps a new TUI thread in memory until its first user input.
// The list RPC identifies that state explicitly. Missing threads, unsupported
// methods, failed later pages and lost replies still leave history unknown.
export async function requestCodexMailboxPage(
  native: CodexConnection, method: string, params: { threadId?: string; cursor?: string; limit: number; itemsView?: string; sortDirection?: string },
): Promise<unknown> {
  try {
    return await native.request(method, params);
  } catch (error) {
    if (method === 'thread/turns/list' && params.threadId && params.cursor === undefined && error instanceof CodexRequestError) {
      const rpc = z.object({ code: z.literal(-32600), message: z.string() }).safeParse(error.rpcError);
      const expected = `thread ${params.threadId} is not materialized yet; thread/turns/list is unavailable before first user message`;
      if (rpc.success && rpc.data.message === expected) return { data: [], nextCursor: null };
    }
    throw error;
  }
}

type PageReader = <T>(method: string, params: object,
  parse: (value: unknown) => { data: T[]; nextCursor?: string | null }) => Promise<T[]>;
type FinishedIds = (epoch: string) => ReadonlySet<string>;
type ReceiptBoundary = string | null | {inTurn:string};

// The native API may return empty UI spans that were omitted at submission.
// Only a single plain text input can match the exact queue payload.
const plainInput = z.tuple([z.object({ type: z.literal('text'), text: nonempty,
  text_elements: z.tuple([]).optional(), textElements: z.tuple([]).optional() }).strict()]);
type NativeInput = { clientId?: string | null; textHash?: string };

/** Walk every turn header. Read item pages only for the last non-wake epoch,
 * active inputs and the terminal IDs the caller actually has to reconcile.
 * A terminal ID is enough for retry accounting. A receipt also needs the
 * remaining turns since its submission epoch to rule out a second match. */
async function paginatedWakeHistory(pages: PageReader, threadId: string, finishedIds?: FinishedIds,
  receiptAfter?: ReadonlyMap<string, ReceiptBoundary>) {
  const shell = z.object({ id: nonempty, status: turnStatus, itemsView: z.literal('notLoaded') });
  const turnPage = z.object({ data: z.array(shell), nextCursor: nonempty.nullable() });
  const turns = await pages('thread/turns/list', { threadId, sortDirection: 'desc', itemsView: 'notLoaded' },
    value => turnPage.parse(value));
  const itemPage = z.object({ data: z.array(z.object({ turnId: nonempty, item: z.object({ type: nonempty,
    clientId: nonempty.nullish(), id: z.unknown().optional(), content: z.unknown().optional() }),
    outputDeferred: z.boolean().optional() })), nextCursor: nonempty.nullable() });
  const inputs = new Map<string, NativeInput[]>();
  async function readInputs(id: string) {
    const cached = inputs.get(id);
    if (cached) return cached;
    const items = await pages('thread/items/list', { threadId, turnId: id, sortDirection: 'asc', limit: 20,
      deferOutput: { commandExecution: true, mcpToolCall: true } }, value => {
      const page = itemPage.parse(value);
      if (page.data.some(row => row.turnId !== id || (row.item.type === 'userMessage' && row.outputDeferred))) {
        throw new Error('Native mailbox item page differs from the requested turn or omits its input');
      }
      const data = page.data.filter(row => row.item.type === 'userMessage').map(({item}) => wakeInput(item));
      return { data, nextCursor: page.nextCursor };
    });
    inputs.set(id, items);
    return items;
  }
  return reconcileWakeHistory(turns, readInputs, finishedIds, receiptAfter);
}

function wakeInput(item: { clientId?: string | null; id?: unknown; content?: unknown }): NativeInput {
  const {clientId} = item;
  if (!clientId || !isWake(clientId) || !nonempty.safeParse(item.id).success) return {clientId};
  const content = plainInput.safeParse(item.content);
  return {clientId, textHash: content.success ? journalHash(content.data[0].text) : undefined};
}

type TurnHeader = Pick<z.infer<typeof turn>, 'id' | 'status'>;
type ReadInputs = (id: string) => Promise<NativeInput[]>;

/** A completed terminal ID is useful for retry accounting. Only the
 * exact stored input after the original boundary can attest consumption.
 * Both history projections must use the same order and duplicate rules. */
async function reconcileWakeHistory(turns: TurnHeader[], readInputs: ReadInputs, finishedIds?: FinishedIds,
  receiptAfter?: ReadonlyMap<string, ReceiptBoundary>) {
  const positions = new Map(turns.map((row, i) => [row.id, i]));
  if (positions.size !== turns.length) throw new Error('Native mailbox turn appeared twice');
  let epochIndex = turns.length;
  for (const [index, entry] of turns.entries()) {
    if (entry.status === 'completed' && (await readInputs(entry.id)).some(({clientId}) => !clientId || !isWake(clientId))) {
      epochIndex = index;
      break;
    }
  }
  const epoch = turns[epochIndex]?.id ?? 'none';
  const remaining = finishedIds && new Set(finishedIds(epoch)), running = new Set<string>(), finished = new Set<string>();
  const storedInputs = new Map<string, string>(), ambiguousInputs = new Set<string>();
  // The queue starts a new turn. A steer instead includes its named turn
  // in the scan and rejects the same ID in any newer turn.
  const boundaries = new Map<string, number>(), missingBoundaries = new Set<string>();
  let checkThrough = 0;
  for (const [id, after] of receiptAfter ?? []) {
    const sameTurn = after !== null && typeof after === 'object';
    const index = after === null ? turns.length : positions.get(sameTurn ? after.inTurn : after);
    if (index === undefined) missingBoundaries.add(id);
    const limit = index === undefined ? 0 : index + (sameTurn ? 1 : 0);
    boundaries.set(id, limit);
    remaining?.delete(id);
    checkThrough = Math.max(checkThrough, limit);
  }
  let blocksRecovery = false;
  for (const [index, entry] of turns.entries()) {
    if (entry.status === 'inProgress') {
      for (const {clientId: id} of await readInputs(entry.id)) {
        if (!id) continue;
        running.add(id);
        // Native can retain inProgress headers across completed human turns.
        // Keep their IDs for reconciliation. The owner also checks older
        // inputs against its own journal before starting the recovery timer.
        if (index < epochIndex) blocksRecovery = true;
      }
    } else if (!remaining || remaining.size || index < checkThrough) {
      for (const {clientId: id, textHash} of await readInputs(entry.id)) {
        if (!id) continue;
        const limit = boundaries.get(id);
        if (limit !== undefined && index >= limit) continue;
        const boundary = receiptAfter?.get(id);
        if (boundary && typeof boundary === 'object' && boundary.inTurn !== entry.id) {
          ambiguousInputs.add(id);
          continue;
        }
        if (finished.has(id)) {
          storedInputs.delete(id);
          if (limit !== undefined) ambiguousInputs.add(id);
          continue;
        }
        if (limit === undefined && remaining && !remaining.delete(id)) continue;
        finished.add(id);
        if (entry.status === 'completed' && textHash) storedInputs.set(id, textHash);
      }
    }
  }
  const activeTurn = turns[0]?.status === 'inProgress' ? turns[0].id : undefined;
  return { epoch, newestTurn: turns[0]?.id, activeTurn, running, finished, blocksRecovery, storedInputs, ambiguousInputs, missingBoundaries };
}

/** A legacy list can include live events. Require the same ordered user
 * items in the stored replay before trusting it. Neither view alone, a
 * partial page nor a role inferred from the workspace authorizes a receipt. */
function legacyWakeInputs(turns: z.infer<typeof turn>[], replay: z.infer<typeof turn>[]): ReadInputs {
  const inputs = new Map<string, NativeInput[]>();
  if (turns.length !== replay.length) throw new Error('Legacy mailbox turn inventories differ');
  for (const [index, listed] of turns.entries()) {
    const stored = replay[replay.length - index - 1];
    if (listed.id !== stored.id || listed.status !== stored.status
        || listed.itemsView !== 'full' || stored.itemsView !== 'full') {
      throw new Error('Legacy mailbox turn order, status or view differs');
    }
    const rows = stored.items.filter(row => row.type === 'userMessage');
    if (!isDeepStrictEqual(rows, listed.items.filter(row => row.type === 'userMessage'))) {
      throw new Error('Legacy mailbox stored input differs from the native list');
    }
    // A completed goal continuation may contain only tool calls. It is
    // neither a human epoch nor a receipt. Require both full projections
    // to attest the same nonempty turn before walking past it.
    if (stored.status === 'completed' && !rows.length && (!stored.items.length
        || !stored.items.every(row => nonempty.safeParse(row.id).success)
        || !isDeepStrictEqual(stored.items, listed.items))) {
      throw new Error('Completed native turn has no verifiable items');
    }
    inputs.set(stored.id, rows.map(row => {
      if (!nonempty.safeParse(row.id).success || (row.outputDeferred !== undefined && row.outputDeferred !== false)) {
        throw new Error('Legacy mailbox input is missing its item identity or content');
      }
      return wakeInput({ ...row, clientId: user.parse(row).clientId });
    }));
  }
  return async id => inputs.get(id)!;
}

/** Read every page. A malformed, repeated or overlarge cursor walk refuses;
 * it never turns a partial inventory into proof of an empty queue/history. */
function mailboxInventory(native: CodexConnection) {
  const pages = async <T>(method: string, params: object, parse: (value: unknown) => { data: T[]; nextCursor?: string | null }): Promise<T[]> => {
    let next: string | undefined;
    const seen = new Set<string>(), values: T[] = [];
    for (let page = 0; page < 10000; page++) {
      const result = parse(await requestCodexMailboxPage(native, method, { limit: 100, ...params, ...(next ? { cursor: next } : {}) }));
      values.push(...result.data);
      if (result.nextCursor === null) return values;
      if (result.nextCursor === undefined) {
        const kind = method === 'thread/queue/list' ? 'queue' : 'page';
        throw new Error(`Missing native mailbox ${kind} boundary for ${method}`);
      }
      if (seen.has(result.nextCursor)) throw new Error('Native mailbox inventory repeated a cursor');
      seen.add(result.nextCursor); next = result.nextCursor;
    }
    throw new Error('Native mailbox inventory is incomplete after 10000 pages');
  };
  const queue = (threadId: string) => pages('thread/queue/list', { threadId }, value => z.object({
    data: z.array(z.object({ id: nonempty, clientUserMessageId: nonempty })), nextCursor: cursor,
  }).parse(value));
  return { pages, queue };
}

export async function readCodexMailboxSnapshot(native: CodexConnection, threadId: string, finishedIds?: FinishedIds,
  receiptAfter?: ReadonlyMap<string, ReceiptBoundary>,
  hasRunningWake: (ids: ReadonlySet<string>) => boolean = ids => [...ids].some(isWake)): Promise<CodexMailboxSnapshot> {
  nonempty.parse(threadId);
  const inventory = mailboxInventory(native), { pages } = inventory;
  const loaded = await pages('thread/loaded/list', {}, value => z.object({ data: z.array(nonempty), nextCursor: cursor }).parse(value));
  if (!loaded.includes(threadId)) return { loaded: false, idle: false, recoveryIdle: false, queueEmpty: false, epoch: 'none',
    queued: new Set(), running: new Set(), finished: new Set() };
  const queue = await inventory.queue(threadId);
  const queued = new Set(queue.map(row => row.clientUserMessageId));
  const metadata = await readCodexMailboxThread(native, threadId, false);
  if (metadata.historyMode === 'paginated') {
    const { blocksRecovery, storedInputs, ...history } = await paginatedWakeHistory(pages, threadId, finishedIds, receiptAfter);
    const fresh = await readCodexMailboxThread(native, threadId, false);
    if (fresh.historyMode !== 'paginated') throw new Error('Native mailbox history mode changed during observation');
    return { ...history, loaded: fresh.status.type !== 'notLoaded', idle: fresh.status.type === 'idle',
      activeTurn: metadata.status.type === 'active' && fresh.status.type === 'active' ? history.activeTurn : undefined,
      storedInputs: metadata.ephemeral === false && fresh.ephemeral === false ? storedInputs : undefined,
      recoveryIdle: metadata.status.type === 'idle' && fresh.status.type === 'idle' && !queue.length
        && !blocksRecovery && !hasRunningWake(history.running),
      queueEmpty: queue.length === 0, queued };
  }
  const turns = await pages('thread/turns/list', { threadId, sortDirection: 'desc', itemsView: 'full' },
    value => z.object({ data: z.array(turn), nextCursor: cursor }).parse(value));
  const thread = await readCodexMailboxThread(native, threadId, true);
  if (thread.historyMode !== metadata.historyMode) throw new Error('Native mailbox history mode changed during observation');
  if (thread.historyMode === 'legacy' && metadata.ephemeral === false && thread.ephemeral === false
      && (turns.some(row => row.itemsView === 'full') || thread.turns.some(row => row.itemsView === 'full'))) {
    const readInputs = legacyWakeInputs(turns, thread.turns);
    const { blocksRecovery, ...history } = await reconcileWakeHistory(turns, readInputs, finishedIds, receiptAfter);
    return { ...history, loaded: thread.status.type !== 'notLoaded', idle: thread.status.type === 'idle',
      activeTurn: metadata.status.type === 'active' && thread.status.type === 'active' ? history.activeTurn : undefined,
      recoveryIdle: thread.status.type === 'idle' && metadata.status.type === 'idle' && !queue.length
        && !blocksRecovery && !history.running.size,
      queueEmpty: queue.length === 0, queued };
  }
  // Older hosts without explicit full views still provide retry information.
  // Never infer durable consumption from those client IDs.
  const running = new Set<string>(), finished = new Set<string>();
  const ids = (value: z.infer<typeof turn>) => value.items.filter(entry => entry.type === 'userMessage')
    .map(entry => user.parse(entry).clientId);
  for (const value of [...turns, ...thread.turns]) {
    for (const id of ids(value)) if (id) (value.status === 'inProgress' ? running : finished).add(id);
  }
  // Native pagination supplies descending order. Do not substitute a locally
  // generated epoch or the wall clock when the native input cannot be read.
  let epoch = 'none';
  for (const value of turns) {
    if (value.status !== 'completed') continue;
    const inputs = ids(value);
    if (!inputs.length) throw new Error('Completed native turn has no readable input; epoch unknown');
    if (inputs.some(id => !id || !isWake(id))) { epoch = value.id; break; }
  }
  return { loaded: thread.status.type !== 'notLoaded', idle: thread.status.type === 'idle',
    recoveryIdle: thread.status.type === 'idle' && !queue.length && !running.size,
    queueEmpty: queue.length === 0, epoch, queued, running, finished };
}

export interface CodexMailboxWakeStatus {
  state: 'idle' | 'waiting' | 'submitted' | 'delivery_exhausted' | 'native_unqualified' | 'blocked' | 'closed';
  deliveryId?: string;
  clientId?: string;
  submissions?: number;
  reservedAt?: string;
  detail?: string;
  error?: string;
}

/** Internal controller: the caller must hold the shared owner's exclusive
 * lifetime bind and admit this actual native connection and its presentation
 * bounds. The controller never reconnects, starts a queue, starts a turn or
 * retries an ID. */
export function openCodexMailboxWake(options: {
  actor: string; threadId: string; journal: string; native: CodexConnection;
  encodedSubmissionBytes: number;
  manualInbox?: boolean;
  qualified(): Promise<boolean>;
  offer(phase: 'inventory' | 'submission', target?: {conversation:string; held:ReadonlySet<string>; confirmed:ReadonlySet<string>}): Promise<{ heads: readonly CodexMailboxHead[]; text: string; receipts?: readonly string[]; followingStarts?:readonly number[]; delivery?:'steer'; part?:number; more?:true }>;
  commit?: ReturnType<typeof bindMailboxConsumption>['commit'];
}): { evaluate(trigger?: 'event'): Promise<void>; recover<T>(read: () => Promise<T>): Promise<T>;
  notify(event: CodexNotification): void; status(): CodexMailboxWakeStatus; close(): Promise<void> } {
  nonempty.parse(options.actor); nonempty.parse(options.threadId);
  mailboxSubmissionTextBudget(options.actor, options.threadId, options.encodedSubmissionBytes);
  const log = openCodexJournal(options.journal, { kind: 'codex-mailbox-wake-v1', actor: options.actor, threadId: options.threadId });
  type Slot = z.infer<typeof slotSchema>;
  const slots = new Map<string, Slot[]>();
  // This index is reconstructed from the existing synced submission budget.
  // It is neither an unread cursor nor authority to commit a frame.
  const submitted = new MailboxSubmissions<Slot>();
  // Only the binding's synced IDs own a queue or turn hold. The prefix
  // classifies delivery epochs, but another writer can use it too.
  function pendingWake(ids: Iterable<string>) {
    for (const id of ids) {
      if (!isWake(id)) continue;
      const [slot] = submitted.matching([id]);
      if (slot) return slot;
    }
  }
  const remember = (row: Slot, previous: Slot[], hash: string) => {
    previous.push(row); slots.set(hash, previous);
    submitted.add([row.clientId], row);
    if (row.delivery) {
      submitted.addDelivery(row.key, row.delivery, row);
    }
  };
  const clientId = (key: Slot['key'], n: number) => `scode-wake:${options.actor}:${journalHash(key)}:${n}`;
  try {
    for (const value of log.records) {
      const row = slotSchema.parse(value), hash = journalHash(row.key), previous = slots.get(hash) ?? [];
      if (row.n !== previous.length + 1 || row.clientId !== clientId(row.key, row.n)) {
        throw new Error('Wake journal slots are not contiguous or their identity differs');
      }
      remember(row, previous, hash);
    }
  } catch (error) { log.close(); throw error; }
  let status: CodexMailboxWakeStatus = { state: 'idle' };
  let closed = false, chain: Promise<void> = Promise.resolve();
  const recoveryMs = 60_000;
  let idleSince: number | undefined;
  const evaluate = (trigger: 'event' | 'after-commit' | 'recovery' = 'recovery'): Promise<void> => {
    const task = chain.then(async () => {
      if (closed) return;
      try {
        if (!await options.qualified()) { idleSince = undefined; status = { state: 'native_unqualified' }; return; }
        const { heads, receipts } = offerSchema.parse(await options.offer('inventory'));
        if (closed) return;
        if (!heads.length) { idleSince = undefined; status = { state: 'idle' }; return; }
        const server = options.native.initialized;
        const sameServer = () => !closed && !!server && options.native.connected && options.native.initialized === server;
        const candidates = submitted.matching(!options.commit ? [] : receipts?.length ? receipts : heads.map(mailboxHeadKey));
        // Older journal slots recorded only the last completed non-wake
        // turn. Keep that boundary for those slots without rewriting them.
        const receiptAfter = new Map<string, ReceiptBoundary>();
        for (const {clientId, delivery, key} of candidates) {
          receiptAfter.set(clientId, delivery?.inTurn ? {inTurn:delivery.inTurn}
            : delivery?.afterTurn ?? (key.epoch === 'none' ? null : key.epoch));
        }
        const view = await readCodexMailboxSnapshot(options.native, options.threadId, epoch => {
          // Also reconcile the third slot and submissions from prior epochs.
          const pending = new Set<string>();
          for (const head of heads) {
            const entries = slots.get(journalHash({ conversation: head.conversation, start: head.start, epoch }));
            const last = entries?.at(-1);
            if (last && last.n < MAX_MAILBOX_SUBMISSIONS) pending.add(last.clientId);
          }
          return pending;
        }, receiptAfter, ids => !!pendingWake(ids));
        if (closed) return;
        if (!view.loaded) { idleSince = undefined; status = { state: 'waiting' }; return; }
        if (!sameServer()) throw new Error('Native mailbox connection changed during reconciliation');
        const { confirmed, ambiguous, unavailable, held, canCommit } = mailboxEvidence(candidates, row => {
          if (!row.delivery || view.queued.has(row.clientId) || view.running.has(row.clientId)) return;
          const {receipts, textHash, more} = row.delivery;
          if (!view.storedInputs || view.missingBoundaries?.has(row.clientId)) return {receipts, state:'unavailable'};
          if (view.ambiguousInputs?.has(row.clientId)) return {receipts, state:'duplicate'};
          if (view.storedInputs.get(row.clientId) === textHash) return {receipts, state:'confirmed', more};
        });
        const progress = canCommit ? await options.commit?.(confirmed, sameServer) : undefined;
        if (progress) {
          // One fresh pass only. A repeated report cannot cause a loop.
          if (trigger !== 'after-commit' && progress.unread && sameServer()) void evaluate('after-commit');
          idleSince = undefined;
          status = { state: 'waiting' };
          return;
        }
        if (view.recoveryIdle) idleSince ??= performance.now();
        else idleSince = undefined;
        const retryable = (slot: Slot) => view.finished.has(slot.clientId)
          || (trigger === 'recovery' && idleSince !== undefined && performance.now() - idleSince >= recoveryMs);
        const runningWake = pendingWake(view.running);
        const steerTurn = view.queueEmpty && options.commit && view.storedInputs ? view.activeTurn : undefined;
        const queuedWake = pendingWake(view.queued);
        const pending = queuedWake ?? (!steerTurn ? runningWake : undefined);
        if (pending) {
          status = { state:'waiting', detail:queuedWake ? 'Mailbox input queued in Codex' : 'Mailbox input in active turn',
            clientId:pending.clientId, submissions:pending.n, reservedAt:pending.reservedAt };
          return;
        }
        // A manual inventory cannot exclude a previous automatic input.
        // A fragment prefix also cannot be retried on its own when a later
        // part's submission boundary has vanished from the same history.
        const waiting: CodexMailboxWakeStatus = unavailable.size
          ? { state: 'waiting', detail: 'Waiting for complete mailbox input history before retrying' }
          : { state: 'waiting' };
        if (unavailable.size && (!view.storedInputs || !receipts?.length)) { status = waiting; return; }
        let exhausted: CodexMailboxWakeStatus | undefined;
        for (const head of heads) {
          const phase = options.commit && view.storedInputs ? 'submission' : 'inventory';
          const select = async () => offerSchema.parse(await options.offer(phase,
            {conversation:head.conversation, held, confirmed}));
          // A stored fragment can unlock a new part within the same frame.
          // Other pending keys still need no private read on notifications.
          const next = confirmed.size && !receipts?.length ? await select() : undefined;
          const key = { conversation: head.conversation, start: head.start, epoch: view.epoch,
            ...(next?.part ? {part:next.part} : {}) };
          const hash = journalHash(key), previous = slots.get(hash) ?? [], last = previous.at(-1);
          // A different conversation may steer an active wake. Never use
          // that exception to retry a submission or re-present its head.
          if (runningWake && (last || [...submitted.matching([mailboxHeadKey(head)])]
            .some(row => view.running.has(row.clientId)))) continue;
          if (previous.length === MAX_MAILBOX_SUBMISSIONS) {
            exhausted ??= { state: 'delivery_exhausted', deliveryId: head.deliveryId, submissions: previous.length,
              clientId:last?.clientId, reservedAt:last?.reservedAt,
              detail:'No more attempts for this input until a new non-wake turn completes. Check the original native history.' };
            continue;
          }
          // A wake produces its own native events. They may reconcile a
          // receipt or submit a new head, but must never retry this key.
          if (last && (trigger !== 'recovery' || !retryable(last))) continue;
          if (closed || !await options.qualified()) { status = { state: closed ? 'closed' : 'native_unqualified' }; return; }
          // Reconfirm unread after the native round trips, so a concurrent tool
          // ACK does not spend a slot on a head already observed as retired.
          const current = next ?? await select();
          const currentHead = current.heads.find(row => row.conversation === head.conversation
            && row.start === head.start && row.deliveryId === head.deliveryId);
          if (!currentHead) continue;
          // Reconcile any newly exposed prior attempt on the next snapshot.
          const attempts = submitted.matching(current.receipts ?? []);
          if ([...attempts].some(row => !candidates.has(row))) continue;
          if (!current.text) throw new Error('Unread mailbox offer has no presentation');
          if (!await options.qualified()) { status = { state: 'native_unqualified' }; return; }
          if (closed) return;
          // Completing a user turn changes the budget key, even while an
          // earlier queue request is in flight. Check each selected receipt
          // in journal order, including suffixes of a previously larger batch.
          if (attempts.size && current.receipts?.some(receipt => {
            const latest = [...submitted.matching([receipt])].at(-1);
            return latest && !retryable(latest);
          })) continue;
          const row: Slot = { key, n: previous.length + 1, clientId: clientId(key, previous.length + 1) };
          if (view.queued.has(row.clientId) || view.running.has(row.clientId)) {
            throw new Error('mailbox_recovery_required: native input already uses the next unreserved wake ID');
          }
          const automatic = options.commit && view.storedInputs && current.receipts?.length ? current.receipts : undefined;
          submitted.requirePresentation(current.heads, !!automatic, options.manualInbox ?? true);
          const queued = submission(options.threadId, row.clientId, current.text,
            automatic ? MAILBOX_HOST_RECEIPT : MAILBOX_DELIVERY_PROVENANCE);
          // Only verified, complete peer bodies can opt in. Preserve
          // ordering and the original queue budget for all other offers.
          const steer = automatic && steerTurn && current.delivery === 'steer' && current.part === undefined
            && !current.more && !last && !attempts.size ? { ...queued, expectedTurnId:steerTurn } : undefined;
          const params = steer && Buffer.byteLength(JSON.stringify(steer)) <= options.encodedSubmissionBytes ? steer : queued;
          const inTurn = 'expectedTurnId' in params ? steerTurn : undefined;
          if (runningWake && !inTurn) continue;
          if (Buffer.byteLength(JSON.stringify(params)) > options.encodedSubmissionBytes) {
            throw new Error('Mailbox submission exceeded its qualified budget; presentation was not truncated');
          }
          if (automatic) row.delivery = { textHash: journalHash(params.input[0].text),
            receipts: automatic, ...(inTurn ? {inTurn} : {afterTurn:view.newestTurn}),
            ...(current.followingStarts && {followingStarts:current.followingStarts}),
            ...(current.more && {more:true}) };
          if (!sameServer()) throw new Error('Native mailbox connection changed before submission');
          const recorded = reserveMailboxSlot(log, row);
          remember(recorded, previous, hash);
          idleSince = undefined;
          const attempt = { deliveryId: head.deliveryId, clientId: row.clientId, submissions: row.n };
          status = { state:'waiting', ...attempt, reservedAt:recorded.reservedAt,
            detail:inTurn ? 'Awaiting turn/steer response' : 'Awaiting thread/queue/add response' };
          // Even an RPC error or a lost response consumes this synced number.
          await options.native.request(inTurn ? 'turn/steer' : 'thread/queue/add', params);
          status = { state:'submitted', ...attempt };
          return;
        }
        if (ambiguous.size) throw new Error('Native history repeats a mailbox submission ID');
        status = exhausted ?? waiting;
      } catch (error) { idleSince = undefined; status = { ...status, state: 'blocked', detail:undefined, error: String(error) }; }
    });
    chain = task; return task;
  };
  // The first idle observation can fall just after the timer starts.
  // If a check straddles the idle deadline, revisit it once instead of
  // waiting another full interval. Only evaluate can authorize a retry.
  function scheduleRecovery(delay = recoveryMs): NodeJS.Timeout {
    return setTimeout(async () => {
      const started = performance.now();
      await evaluate();
      if (closed) return;
      const due = idleSince === undefined ? undefined : idleSince + recoveryMs;
      const remaining = due !== undefined && due > started && status.state === 'waiting'
        ? Math.max(1, Math.ceil(due - performance.now())) : recoveryMs;
      timer = scheduleRecovery(Math.min(recoveryMs, remaining));
    }, delay).unref();
  }
  let timer = scheduleRecovery();
  return {
    evaluate,
    recover<T>(read: () => Promise<T>) {
      // A profile-1 call can both acknowledge and return the next batch.
      // A user interruption can leave a wake queued on an idle thread.
      // Only the native queue can tell us whether it still owns that input.
      // Serialize with submission, including a possibly lost queue-add reply.
      const task = chain.then(async () => {
        const { native, threadId } = options;
        const server = native.initialized;
        if (closed || !server || !native.connected || !await options.qualified()) {
          throw new Error('native_unqualified: cannot check queued mailbox input');
        }
        if (slots.size) {
          const thread = await readCodexMailboxThread(native, threadId, false);
          if (thread.status.type === 'notLoaded') throw new Error('Mailbox thread is unloaded');
          const inventory = mailboxInventory(native);
          const queue = await inventory.queue(threadId);
          if (pendingWake(queue.map(row => row.clientUserMessageId))) {
            throw new Error('mailbox_input_queued: this thread has a pending mailbox input. No manual read or ACK was issued. Let the queued input arrive. If the queue was interrupted, its owner can resume it in Codex.');
          }
        }
        if (closed || !native.connected || native.initialized !== server) {
          throw new Error('Native mailbox connection changed before recovery');
        }
        return read();
      });
      chain = task.then(() => {}, () => {});
      return task;
    },
    notify(event) {
      if (!['turn/completed', 'thread/status/changed', 'thread/queue/changed'].includes(event.method)) return;
      const params = event.params as { threadId?: string } | undefined;
      if (params?.threadId !== options.threadId) return;
      idleSince = undefined; void evaluate('event');
    },
    status: () => ({ ...status }),
    async close() { closed = true; clearTimeout(timer); await chain; log.close(); status = { state: 'closed' }; },
  };
}
