import * as path from 'node:path';
import { CODEX_MAILBOX_SUBMISSION_BYTES } from './mailboxPresentation';
import { connectRecoveringCodex, CodexRequestError, type CodexConnection, type CodexConnectionConfig } from './codexConnection';
import { connectedScodeBuild, connectScode, ScodeCleanupUnknownError, type ScodeAcpConfig, type ScodeConnection } from './scodeAcp';
import { verifyScodeNodeIdentity, ScodeA2aError } from './scodeA2a';
import type { ScodeReceiveHealth } from './scodeReceiveHealth';
import { openCodexMailboxOwner, type CodexMailboxAdmission } from './codexMailboxOwner';
import type { ScodeMailbox } from './scodeMailbox';
import type { CodexMailboxWakeStatus } from './codexMailboxWake';
import { assertWorkspace, boundProfile, claimBinding, completedBinding, identifier, provisionBinding, readBindings, upgradedMailboxProfile,
  RECOVERY_CHECK_MS, settleInterruptedBindings, writeBinding, type CodexBinding as Binding, type CodexAgentClaim, type CodexWorkspaceBinding } from './codexBindings';
export type { CodexAgentClaim, CodexWorkspaceBinding } from './codexBindings';

/** The operator's existing enrollment path owns authorization and credentials.
 * Return a private, durable profile with an EXISTING native ACP session. Never
 * return Node/CA authority or create another identity after an ambiguous error.
 */
export interface CodexAgentProfile {
  actor: string;
  configFile: string;
  workspaceBinding?: CodexWorkspaceBinding;
}

/** Only the authorized adapter can attest that no issuance was submitted. */
/** An enrollment that returned no profile. `not_submitted`: nothing was issued.
 * `resumable`: the credential was issued and the operator resumes the same
 * operation from its durable records. `unknown`: an issuance may have been sent
 * without a receipt; only operator recovery resolves it. */
export class CodexEnrollmentError extends Error {
  constructor(readonly outcome: 'not_submitted' | 'resumable' | 'unknown', detail: string) {super(detail);}
}

/** The same operation may run again: nothing was issued, or the operator resumes it. */
export function retryableEnrollment(error: unknown): boolean {
  return error instanceof CodexEnrollmentError && error.outcome !== 'unknown';
}

export interface CodexRootInventory {
  loaded: readonly string[];
  roots: ReadonlyArray<{
    threadId: string; qualified: boolean; status: string | null;
    parentThreadId?: string | null; threadSource?: string | null;
    ephemeral?: boolean; canAcceptDirectInput?: boolean;
  }>;
}

export interface CodexAutojoinConfig {
  native: CodexConnectionConfig;
  stateDirectory: string;
  peers: string[];
  /** Explicitly admit peer data from the verified Node namespace; default is the fixed allowlist. */
  peerPolicy?: 'allowlist' | 'node-namespace';
  /** Admission of each loaded root's mailbox receiver. The production
   * provider is `codexMailboxAdmission`. */
  mailbox: CodexMailboxAdmission;
  /** Unversioned embedded callers retain the original recovery contract. */
  manualInbox?: boolean;
  resolveAgent: (claim: Readonly<CodexAgentClaim>) => Promise<CodexAgentProfile>;
  /** Read the operator's local records of a completed operation; throws while
   * there is no matching result. It submits nothing. */
  completedAgent?: (claim: Readonly<CodexAgentClaim>) => { result: CodexAgentProfile; profile: ScodeAcpConfig };
  pollIntervalMs?: number;
  onError?: (error: unknown) => void;
  onClosed?: () => void;
  onProxyExitWait?: (pid: number | undefined) => void;
  /** Diagnostic observation of the validated snapshot; never controls admission. */
  onInventory?: (observation: CodexRootInventory) => void | Promise<void>;
}

interface Thread {
  id: string;
  cwd: string;
  parentThreadId?: string | null;
  threadSource?: string | null;
  ephemeral?: boolean;
  canAcceptDirectInput?: boolean;
  status: { type: string };
}
interface Owner {
  binding: Binding;
  connection?: ScodeConnection;
  mailbox?: Awaited<ReturnType<typeof openCodexMailboxOwner>>;
  error?: string;
  retryAt?: number;
  verified?: boolean;
  recoveryCheckAt?: number;
}
export interface CodexAutojoin {
  /** An empty status list is conclusive only with a live native inventory. */
  readonly inventoryAvailable: boolean;
  /** True only after closure or authoritative inventory with no qualified roots. */
  readonly canRetire: boolean;
  /** Host-supplied MCP metadata selects an already loaded root, never arguments. */
  connectionFor(threadId: unknown): ScodeConnection;
  mailboxFor(threadId: unknown): ScodeMailbox | undefined;
  status(): Array<{threadId: string; actor: string; state: string; receiverAttached: boolean; error?: string;
    receiver?: {pid:number; executable:string; sessionId:string; input:ScodeReceiveHealth; build?:ReturnType<typeof connectedScodeBuild>};
    mailbox?:CodexMailboxWakeStatus}>;
  refresh(): Promise<void>;
  close(): Promise<void>;
}

function rootThread(thread: Thread): boolean {
  // Neither cwd, source="cli", sessionId nor canAcceptDirectInput alone proves
  // root ownership. Feature workers may accept input too. Missing fields fail
  // closed instead of adopting a thread from an older native protocol.
  return thread.threadSource === 'user' && thread.parentThreadId === null
    && thread.ephemeral === false && thread.canAcceptDirectInput === true
    && ['idle', 'active'].includes(thread.status?.type);
}

/** One composition owner per native endpoint. The caller fences that owner;
 * individual MCP clients must not each run this inventory/receiver loop.
 * Lifetime is the loaded native root, including work that outlives a frontend.
 */
export async function connectCodexAutojoin(config: CodexAutojoinConfig): Promise<CodexAutojoin> {
  if (!path.isAbsolute(config.stateDirectory) || !Array.isArray(config.peers)
      || config.peers.some(peer => typeof peer !== 'string' || !peer)
      || (config.peerPolicy!==undefined && !['allowlist','node-namespace'].includes(config.peerPolicy))
      || !config.mailbox || typeof config.mailbox.qualified !== 'function'
      || !Number.isSafeInteger(config.mailbox.encodedResultBytes) || config.mailbox.encodedResultBytes < 4096
      || config.mailbox.encodedResultBytes > 65536
      || !Number.isSafeInteger(config.mailbox.encodedSubmissionBytes) || config.mailbox.encodedSubmissionBytes < 4096
      || config.mailbox.encodedSubmissionBytes > CODEX_MAILBOX_SUBMISSION_BYTES
      || typeof config.resolveAgent !== 'function'
      || (config.pollIntervalMs !== undefined && (!Number.isFinite(config.pollIntervalMs) || config.pollIntervalMs < 100))) {
    throw new Error('Invalid Codex autojoin configuration');
  }
  const bindings = readBindings(config.stateDirectory);
  const selected = config.mailbox.existingBinding;
  const existing = selected && bindings.get(selected.threadId);
  if (selected !== undefined) {
    if (!selected || !existing || existing.state !== 'ready' || existing.actor !== selected.actor
        || !existing.acp || existing.acp.sessionId !== selected.acpSessionId) {
      throw new Error('Selected mailbox requires the original ready thread, actor and ACP session binding');
    }
    boundProfile(existing);
  }
  const owners = new Map<string, Owner>();
  let closed = false;
  let chain = Promise.resolve();
  let refreshing: Promise<void> | undefined;
  let native: CodexConnection;
  let inventoryError: string | undefined;
  const report = (error: unknown) => { try { config.onError?.(error); } catch { /* Observer only. */ } };
  const save = (binding: Binding, create = false) => writeBinding(config.stateDirectory, binding, create);
  if (!existing) await settleInterruptedBindings(config.stateDirectory, bindings);
  const stopOwner = async (owner: Owner) => {
    // An ACK already sent to scode must settle before its transport closes.
    // Join the child even when the mailbox owner reports a drain failure;
    // that failure is the one reported.
    try { await owner.mailbox?.close(); }
    catch (drainFailure) {
      await owner.connection?.close().catch(() => {});
      throw drainFailure;
    }
    await owner.connection?.close();
  };
  /** Settle a binding that awaits recovery once its original operation has a
   * completed result. The owner stays the one writer of its bindings. */
  const recoveryNotes = new Map<string, string>();
  const adoptCompleted = async (binding: Binding, cwd: string): Promise<boolean> => {
    if (!config.completedAgent) return false;
    try {
      assertWorkspace(binding, cwd);
      const { result, profile } = config.completedAgent(Object.freeze({ version: 1, actor: binding.actor,
        operationId: binding.operationId, threadId: binding.threadId, workspace: binding.workspace }));
      const restored = completedBinding(binding, result, profile);
      await save(restored);
      Object.assign(binding, restored);
      recoveryNotes.delete(binding.threadId);
      return true;
    } catch (error) {
      // The same answer every few seconds is reported once.
      if (recoveryNotes.get(binding.threadId) !== String(error)) {
        recoveryNotes.set(binding.threadId, String(error));
        report(error);
      }
      return false;
    }
  };
  const open = async (thread: Thread) => {
    const binding = existing ?? await claimBinding(config.stateDirectory, bindings, { id: thread.id, cwd: thread.cwd, frontend: 'codex' });
    const owner: Owner = { binding };
    owners.set(thread.id, owner);
    try {
      if (!await config.mailbox.qualified(native, thread.id)) {
        throw new Error('native_unqualified: actual owning server and queue/tool presentation settings require qualification');
      }
      if (binding.state === 'recovery_required') await adoptCompleted(binding, thread.cwd);
      const started = performance.now();
      try {
        await provisionBinding(config.stateDirectory, binding, thread.cwd, claim => {
          if (closed) throw new CodexEnrollmentError('not_submitted', 'Owner closed before enrollment submission');
          return config.resolveAgent(claim);
        }, retryableEnrollment);
      } catch (error) {
        // Threads enroll one after another. Waiting as long as the attempt took
        // leaves the others at least half of the time when only one keeps hanging.
        if (binding.state === 'pending') owner.retryAt = performance.now() + Math.max(2000, performance.now() - started);
        throw error;
      }
      if (closed) return;
      const profile = selected?.scodeUpgrade
        ? await upgradedMailboxProfile(binding, selected.scodeUpgrade) : boundProfile(binding);
      if (closed) return;
      if (selected?.scodeUpgrade && !await config.mailbox.qualified(native, thread.id)) {
        throw new Error('native_unqualified: native attachment changed during executable verification');
      }
      if (closed) return;

      // Codex is the agent its peers address: the owned scode reports unread
      // peer mail for the mailbox owner instead of answering it with its own model.
      const connection = await connectScode({ ...profile, verifyNodeBinding: true, env: {
        ...profile.env,
        SUDOCODE_CODEX_PEER_ATTACHMENT: JSON.stringify({actor:binding.actor,workspace:path.basename(thread.cwd) || 'filesystem root'}),
      }, onPeerUnread: () => { void owner.mailbox?.evaluate('event'); },
      ...(config.peerPolicy === 'node-namespace' ? {} : { peerInputPeers: config.peers }) });
      owner.connection = connection;
      // Validate the actual executor before it can wake a native root.
      await verifyScodeNodeIdentity(connection, binding.actor);
      // The file name is the binding's durable wake identity.
      const mailbox = await openCodexMailboxOwner({ actor: binding.actor, threadId: thread.id, connection, native,
        wakeJournal: path.join(config.stateDirectory, `${thread.id}.callback.jsonl.wake.jsonl`), admission: config.mailbox, manualInbox: config.manualInbox });
      owner.mailbox = mailbox;
      owner.verified = true;
      void mailbox.evaluate();
      void connection.exited.then(exit => {
        if (closed || owners.get(thread.id) !== owner) return;
        owner.error ??= `Owned scode exited ${exit.code}/${exit.signal}; recovering the same session`;
        owner.retryAt = performance.now() + 5000;
      });
      if (closed) await stopOwner(owner);
    } catch (error) {
      owner.error = String(error);
      let cleanupKnown = !(error instanceof ScodeCleanupUnknownError);
      try { await stopOwner(owner); } catch (cleanupError) { cleanupKnown = false; report(cleanupError); }
      if (cleanupKnown && (binding.state === 'ready' || owner.error.includes('native_unqualified:'))) {
        owner.retryAt = performance.now() + 5000;
      }
      report(error);
    }
  };
  const loadedIds = async () => {
    const loaded = new Set<string>();
    let cursor: string | undefined;
    do {
      const page = await native.request<{data: string[]; nextCursor: string | null}>('thread/loaded/list', {cursor});
      if (!Array.isArray(page.data) || page.data.some(id => !identifier(id))
          || (page.nextCursor !== null && typeof page.nextCursor !== 'string')) throw new Error('Invalid native root inventory');
      for (const id of page.data) loaded.add(id);
      if (page.nextCursor && page.nextCursor === cursor) throw new Error('Native inventory cursor did not advance');
      cursor = page.nextCursor ?? undefined;
    } while (cursor);
    return loaded;
  };
  const refresh = () => {
    if (refreshing) return refreshing;
    chain = chain.then(async () => {
      if (closed) return;
      const loaded = await loadedIds();
      const threads = new Map<string, Thread>();
      for (const id of loaded) {
        if (closed) return;
        if (existing && id !== existing.threadId) continue;
        let thread: Thread;
        try {
          ({thread} = await native.request<{thread: Thread}>('thread/read', {threadId:id,includeTurns:false}));
        } catch (error) {
          const rpc = error instanceof CodexRequestError ? error.rpcError as {code?: unknown; message?: unknown} : undefined;
          // Native unload can race this read after a successful inventory.
          // Only an exact native refusal plus fresh confirmed absence permits
          // retirement. Other failures still invalidate the whole snapshot.
          // These are read-only observations; no command/enrollment is retried.
          if (rpc?.code !== -32600 || rpc.message !== `thread not loaded: ${id}`
              || (await loadedIds()).has(id)) throw error;
          loaded.delete(id);
          continue;
        }
        if (thread.id !== id || !path.isAbsolute(thread.cwd)) throw new Error('Native inventory identity mismatch');
        threads.set(id,thread);
      }
      const observed = [...threads.values()].map(thread => ({
        threadId:thread.id,qualified:rootThread(thread),status:thread.status?.type ?? null,
        parentThreadId:thread.parentThreadId,threadSource:thread.threadSource,
        ephemeral:thread.ephemeral,canAcceptDirectInput:thread.canAcceptDirectInput,
      }));
      const qualified = new Set(observed.filter(thread=>thread.qualified).map(thread=>thread.threadId));
      for (const [id, owner] of owners) {
        if (!loaded.has(id) || (owner.retryAt!==undefined && performance.now()>=owner.retryAt)) {
          await stopOwner(owner); owners.delete(id);
        }
      }
      for (const [id,thread] of threads) {
        if (closed) break;
        const owner = owners.get(id);
        if (owner?.error) {
          if (owner.binding.state !== 'recovery_required' || !qualified.has(id)
              || performance.now() < (owner.recoveryCheckAt ?? 0)) continue;
          owner.recoveryCheckAt = performance.now() + RECOVERY_CHECK_MS;
          if (!await adoptCompleted(owner.binding, thread.cwd)) continue;
          await stopOwner(owner); owners.delete(id);
          if (!closed) await open(thread);
          continue;
        }
        if (!qualified.has(id)) {
          if (owner) {await stopOwner(owner);owners.delete(id);}
        } else if (owner) {
          try {
            if (!await config.mailbox.qualified(native, id)) {
              throw new Error('native_unqualified: actual owning server or tool settings changed');
            }
            assertWorkspace(owner.binding,thread.cwd);
            if (owner.binding.state === 'ready') boundProfile(owner.binding, selected?.scodeUpgrade?.profileSha256);
          }
          catch (error) {
            owner.error=String(error);await stopOwner(owner);
            if (owner.error.includes('native_unqualified:')) owner.retryAt = performance.now() + 5000;
            report(error);
          }
        } else await open(thread);
      }
      inventoryError = undefined;
      // Run after policy decisions with primitive-only copies. An observer
      // cannot rewrite the classification used by this refresh or break it.
      try {void Promise.resolve(config.onInventory?.({loaded:[...loaded],roots:observed})).catch(report);}
      catch (error) {report(error);}
    }).catch(error=>{inventoryError=String(error);report(error);});
    refreshing = chain.finally(() => { refreshing = undefined; });
    return refreshing;
  };
  native = await connectRecoveringCodex(config.native, notification => {
    for (const owner of owners.values()) owner.mailbox?.notify(notification);
    if (['thread/started', 'thread/closed'].includes(notification.method)) void refresh();
  }, config.onProxyExitWait);
  const timer = setInterval(() => { void refresh(); }, config.pollIntervalMs ?? 1000);
  timer.unref();
  await refresh();
  let closePromise: Promise<void> | undefined;
  const close = () => closePromise ??= (async()=>{
    closed = true;
    clearInterval(timer);
    await chain;
    try {
      const results = await Promise.allSettled([...owners.values()].map(stopOwner));
      results.push(...await Promise.allSettled([native.close()]));
      const error = results.find(result => result.status === 'rejected');
      if(error?.status==='rejected')throw error.reason;
    } finally {
      try {config.onClosed?.();} catch(error) {report(error);}
    }
  })();

  const inventoryAvailable = () => !closed && native.connected && inventoryError === undefined;
  const connectionFor = (threadId: unknown): ScodeConnection => {
    if (!identifier(threadId)) throw new ScodeA2aError('Native MCP threadId metadata is required; no sender argument or cwd inference', 'not_submitted');
    if(!closed && !inventoryAvailable())throw new ScodeA2aError(
      `Native root inventory unavailable: ${inventoryError ?? 'proxy disconnected'}`,'not_submitted');
    const owner = owners.get(threadId);
    // Names the command and this thread only: the local paths are for the operator.
    if (!closed && config.completedAgent && owner?.error && owner.binding.state === 'recovery_required') {
      throw new ScodeA2aError('This conversation is not attached to the agent network: the outcome of its enrollment is unknown, '
        + `so it is not repeated automatically. The user can run scode-acp-bridge --recover-codex-binding ${threadId} --config FILE; `
        + 'the conversation then attaches by itself. scode-acp-bridge --observe-codex-owner --config FILE prints the exact command.', 'not_submitted');
    }
    if (closed || !owner?.verified || !owner.connection || owner.connection.closed || owner.error) {
      throw new ScodeA2aError(owner?.error ?? 'No authenticated Agent is attached to this loaded root', 'not_submitted');
    }
    return owner.connection;
  };
  return {
    get inventoryAvailable() {return inventoryAvailable();},
    get canRetire() {return closed || (inventoryAvailable() && owners.size === 0);},
    refresh,
    connectionFor,
    mailboxFor(threadId) {
      connectionFor(threadId);
      return owners.get(threadId as string)?.mailbox?.mailbox;
    },
    status: () => [...owners.values()].map(owner => {
      const input=owner.connection?.receiveHealth, mailbox=owner.mailbox?.status();
      return {threadId:owner.binding.threadId,actor:owner.binding.actor,
        receiverAttached:!!owner.verified && !!owner.connection && !owner.connection.closed,
        state:owner.error?.includes('native_unqualified:') || mailbox?.state==='native_unqualified' ? 'native_unqualified'
          : owner.error ? owner.binding.state === 'pending' ? 'waiting_for_identity'
          : owner.binding.state === 'recovery_required' ? 'recovery_required' : 'disconnected'
          : owner.connection?.closed ? 'disconnected'
          : mailbox?.state==='blocked' ? 'delivery_blocked'
          : mailbox?.state==='delivery_exhausted' ? 'delivery_exhausted'
          : !inventoryAvailable() ? 'native_unavailable'
          : input?.inputOwner==='session' && ['paused','error'].includes(input.state) ? 'input_blocked'
          : owner.verified ? 'connected' : 'connecting',error:owner.error,
        ...(owner.connection&&input?{receiver:{pid:owner.connection.pid,executable:owner.connection.executable,
          sessionId:owner.connection.sessionId,input,build:connectedScodeBuild(owner.connection)}}:{}),...(mailbox?{mailbox}:{})};
    }),
    close,
  };
}
