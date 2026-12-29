import { appendFileSync, readFileSync } from 'node:fs';
import * as path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { connectedScodeBuild, connectScode, ScodeCleanupUnknownError, SCODE_PROFILE_OPTIONS,
  type ScodeAcpConfig, type ScodeConnection, type ScodePeerUnread } from './scodeAcp';
import type { ScodeMailbox } from './scodeMailbox';
import { listScodeAgents, requireScodeNodeIdentity, ScodeA2aError } from './scodeA2a';
import { registerScodeMcpTools } from './mcpTools';
import { registerCommandShutdown } from './lifecycle';
import { acquireReceiverOwner, validateReceiverOwner, ReceiverOwnerCleanupUnknownError, type ReceiverOwnerIdentity, type ReceiverOwnerLease } from './receiverOwner';
import type { ClaudeDelivery } from './claudeDelivery';
import { RECOVERY_CHECK_MS } from './codexBindings';

export interface ScodeMcpConfig extends ScodeAcpConfig {
  version: 1;
  auditLog: string;
  /** Optional binding for a receiver attached to an existing Windows frontend.
   * The identity stays in this same config, never in a guard sidecar. */
  receiverOwner?: ReceiverOwnerIdentity;
}

/** Every top-level key a fixed-session config file may carry: the three this
 * entry reads itself and the options a profile file holds. */
const CONFIG_FILE_KEYS: readonly (keyof ScodeMcpConfig)[] = ['version', 'auditLog', 'receiverOwner', ...SCODE_PROFILE_OPTIONS];

function readConfig(file: string): ScodeMcpConfig {
  const resolved = path.resolve(file);
  const config = JSON.parse(readFileSync(resolved, 'utf8')) as ScodeMcpConfig;
  if (!config || config.version !== 1 || typeof config.acpSessionId !== 'string' || !config.acpSessionId.trim()
      || typeof config.auditLog !== 'string' || !path.isAbsolute(config.auditLog)) {
    throw new Error('MCP config requires version:1, an existing acpSessionId and an absolute auditLog');
  }
  // A file with a key this entry does not read is refused by that key:
  // started as written, the entry would not do what the file asks for.
  const unsupported = Object.keys(config).find(key => !(CONFIG_FILE_KEYS as readonly string[]).includes(key));
  if (unsupported !== undefined) {
    throw new Error(`MCP config ${resolved} has the key ${JSON.stringify(unsupported)}, which this entry does not support. `
      + 'Nothing is started from this file.');
  }
  if (config.receiverOwner !== undefined) validateReceiverOwner(config.receiverOwner);
  return config;
}

/** The scode launch options of a config: every key except the three this
 * entry reads itself. */
function scodeOptions(config: ScodeMcpConfig): ScodeAcpConfig {
  const { version, auditLog, receiverOwner, ...options } = config;
  return options;
}

/** What serving needs before it is attached: where to audit and how peers are delivered. */
export interface ScodeMcpFrame {
  auditLog: string;
  /** The MCP client (Claude Code) is the agent its peers address: this host
   * owns the session's mailbox (peerInput v3) and delivers its offers. */
  claude?: ClaudeDelivery;
}

/** Attachment waits for a command that somebody has to run. Until its result is
 * there, each attempt only reads local records. */
export class ScodeRecoveryRequiredError extends Error {
  constructor(detail: string, readonly argv: readonly string[]) { super(detail); }
}

const ATTACH_RETRY_MAX_MS = 60_000;

/** One MCP stdio server owns one existing native session and its full CLI. */
export async function runScodeMcp(file: string, lifecycle: {
  registerShutdown?: typeof registerCommandShutdown;
} = {}): Promise<void> {
  const config = readConfig(file);
  await serveScodeMcp({ auditLog: config.auditLog }, async () => config, lifecycle);
}

/**
 * Serve MCP at once and attach to the agent network in the background, with
 * bounded backoff, the way a Codex owner keeps refreshing its threads: a session
 * that starts while its Node or enrollment authority is unreachable joins once
 * they return. Tool calls refuse as not_submitted while attachment is unavailable.
 * Once a profile is resolved, reconnection retains that exact session and waits for
 * joined child cleanup. In-flight Unknown commands are never replayed.
 */
export async function serveScodeMcp(frame: ScodeMcpFrame, resolve: () => Promise<ScodeMcpConfig>, lifecycle: {
  registerShutdown?: typeof registerCommandShutdown;
} = {}): Promise<void> {
  const audit = (entry: Record<string, unknown>) => appendFileSync(frame.auditLog,
    JSON.stringify({ at: new Date().toISOString(), provenance: 'external-command', ...entry })+'\n', { mode: 0o600 });
  // Check the audit destination before spawning an owner or submitting a command.
  audit({ phase: 'starting' });
  const claude = frame.claude;
  let config: ScodeMcpConfig | undefined;
  const server = new McpServer({ name: 'nexus-scode', version: '1.0.0' });
  const abort = new AbortController();
  let scode: ScodeConnection | undefined;
  let mailbox: ScodeMailbox | undefined;
  let ownerTask: Promise<void> | undefined;
  let ownerLease: ReceiverOwnerLease | undefined;
  let cleanupUnknown: unknown;
  let ownerError: string | undefined;
  let recovery: readonly string[] | undefined;
  let initialized = false;
  let observed: { updates: unknown[]; bytes: number; truncated: boolean } | undefined;
  let stopping: Promise<void> | undefined;
  let finish = () => {};
  const finished = new Promise<void>(resolve => { finish = resolve; });
  const stop = () => {
    stopping ??= (async () => {
      abort.abort();
      await ownerTask;
      try { await scode?.close(); } catch (error) { cleanupUnknown = error; }
      if (cleanupUnknown) throw cleanupUnknown;
      // Graceful shutdown includes the ownership lease, not just the MCP
      // transport. The signal adapter must await its actual cleanup outcome.
      await ownerLease?.close();
      // Keep the MCP endpoint available on UNKNOWN. Closing it first can ask
      // the frontend to dispose this process before ownership is reconciled.
      await server.close();
    })().finally(finish);
    return stopping;
  };
  const removeShutdown = (lifecycle.registerShutdown ?? registerCommandShutdown)(stop);
  const onEof = () => { void stop().catch(error => process.stderr.write(`${String(error)}\n`)); };
  process.stdin.once('end', onEof);
  try {
    // Only this already-bound session may reconnect. A command submitted on a
    // dead connection is never replayed.
    ownerTask = (async () => {
      let attachRetryMs = 1000;
      while (!abort.signal.aborted && !config) {
        try { config = await resolve(); recovery = undefined; }
        catch (error) {
          const known = recovery !== undefined && ownerError === String(error);
          ownerError = String(error);
          recovery = error instanceof ScodeRecoveryRequiredError ? error.argv : undefined;
          if (!recovery || !known) audit({ phase: 'attach_error', error: ownerError, ...(recovery ? { recovery } : {}) });
          await delay(recovery ? RECOVERY_CHECK_MS : attachRetryMs, undefined, { signal: abort.signal }).catch(error => {
            if (!abort.signal.aborted) throw error;
          });
          if (!recovery) attachRetryMs = Math.min(ATTACH_RETRY_MAX_MS, attachRetryMs * 2);
        }
      }
      if (abort.signal.aborted || !config) return;
      if (config.receiverOwner) {
        ownerLease = await acquireReceiverOwner(config.receiverOwner, config.acpSessionId!, abort.signal);
        audit({ phase: 'receiver_owner_bound', identity: config.receiverOwner, monitorPid: ownerLease.monitorPid });
        void ownerLease.ended.then(result => {
          // A monitor error means UNKNOWN, never proof that the frontend died.
          try { audit({ phase: 'receiver_owner_ended', ...result }); }
          catch (error) { process.stderr.write(`Owner observation persistence failed: ${String(error)}\n`); }
          void stop().catch(error => process.stderr.write(`${String(error)}\n`));
        });
      }
      let retryMs = 5000;
      while (!abort.signal.aborted) {
        let candidate: ScodeConnection | undefined;
        try {
          audit({ phase: 'connecting', sessionId: config.acpSessionId });
          // A Claude Code session is the agent its peers address, so scode
          // reports their unread mail instead of answering it.
          candidate = await connectScode({ ...scodeOptions(config), signal: abort.signal,
            ...(claude ? { onPeerUnread: (event: ScodePeerUnread) => claude.unread(event.unread) } : {}) }, notification => {
            if (observed && notification.update.sessionUpdate !== 'agent_thought_chunk') {
              const bytes = Buffer.byteLength(JSON.stringify(notification));
              if (observed.bytes+bytes <= 512 * 1024) { observed.updates.push(notification); observed.bytes += bytes; }
              else observed.truncated = true;
            }
            // MCP delivery is an event, not a prompt result. This notification
            // alone does not claim to wake an idle frontend.
            if (initialized) void server.server.notification({ method: 'notifications/scode/session_update', params: { notification } })
              .catch(error => process.stderr.write(`scode notification: ${String(error)}\n`));
          });
          if (claude) {
            // Offers span the whole Node namespace: open the mailbox only after
            // the session proves it is the bound Agent on its Node.
            requireScodeNodeIdentity(candidate, await listScodeAgents(candidate, {}), claude.actor);
            if (abort.signal.aborted) break;
            mailbox = claude.attach(candidate);
          }
          if (abort.signal.aborted) break;
          audit({ phase: 'connected', sessionId: candidate.sessionId, pid: candidate.pid });
          scode = candidate;
          ownerError = undefined;
          const exit = await candidate.exited;
          scode = undefined;
          ownerError = `scode exited ${exit.code}/${exit.signal}`;
          audit({ phase: 'child_exited', sessionId: candidate.sessionId, pid: candidate.pid, ...exit });
          retryMs = 5000;
        } catch (error) {
          ownerError = String(error);
          process.stderr.write(`scode owner: ${ownerError}\n`);
          if (error instanceof ScodeCleanupUnknownError) throw error;
          audit({ phase: 'connection_failed', sessionId: config.acpSessionId, error: ownerError });
        } finally {
          scode = undefined;
          mailbox = undefined;
          // An acknowledgement already sent to scode settles before its transport closes.
          await claude?.detach();
          // A failed close stops this supervisor; it must not make a second owner.
          try { await candidate?.close(); }
          catch (error) { cleanupUnknown = error; throw error; }
        }
        await delay(retryMs, undefined, { signal: abort.signal }).catch(error => {
          if (!abort.signal.aborted) throw error;
        });
        retryMs = Math.min(30000, retryMs * 2);
      }
    })().catch(error => {
      ownerError = String(error);
      // The original process must remain the exclusive receiver owner when a
      // child close was not observed. Stopping MCP must not release its lock
      // and silently permit a replacement while that child might still live.
      if (error instanceof ScodeCleanupUnknownError || error instanceof ReceiverOwnerCleanupUnknownError) cleanupUnknown = error;
      process.stderr.write(`scode recovery stopped: ${ownerError}\n`);
    });
    // MCP initialization must not wait for ACP/native availability. A slow
    // first attempt can exceed the frontend's MCP startup timeout and kill the
    // very supervisor that should recover it. Tools expose not_submitted until
    // the original session is connected; commands are never buffered/replayed.
    if (abort.signal.aborted) return;
    let promptActive = false;
    registerScodeMcpTools(server, () => {
      claude?.called();
      if (!scode || scode.closed) throw new ScodeA2aError(
        `Not attached to the agent network yet (${ownerError ?? 'attaching'}); ${recovery
          ? `it stays detached until this command succeeds, and then attaches by itself: ${JSON.stringify(recovery)}`
          : 'original session recovery continues in the background'}`, 'not_submitted');
      return { connection: scode, auditLog: frame.auditLog, ...(claude ? { nativeThreadId: claude.threadId, mailbox } : {}) };
    }, async (connection, text) => {
      if (promptActive) return { isError: true, content: [{ type: 'text' as const, text: 'busy: a foreground prompt is already running' }] };
      promptActive = true;
      observed = { updates: [], bytes: 0, truncated: false };
      try {
        const result = await connection.request('session/prompt', {
          sessionId: connection.sessionId, prompt: [{ type: 'text', text }],
        });
        return { content: [{ type: 'text' as const, text: JSON.stringify({ result,
          // Native background notifications can overlap a foreground prompt.
          // This bounded observation is not a correlated final answer.
          observedNotifications: observed.updates, truncated: observed.truncated,
        }) }] };
      } catch (error) {
        return { isError: true, content: [{ type: 'text' as const,
          text: `${String(error)}; inspect actual tool receipts before retrying a task with side effects` }] };
      } finally { promptActive = false; observed = undefined; }
    }, () => {
      claude?.called();
      return { pid: scode?.pid, acpSessionId: config?.acpSessionId, closed: !scode || scode.closed,
        build: connectedScodeBuild(scode),
        ...(!config ? { outcome: 'not_submitted', error: `Not attached to the agent network yet (${ownerError ?? 'attaching'})` }
          : { error: ownerError }), ...(recovery ? { notifications: 'recovery-required', recovery }
            : { notifications: 'recovering-same-session' }), automaticCommandRetry: false,
        ...(claude ? { delivery: claude.status() } : {}) };
    }, !!claude);
    server.server.onclose = onEof;
    server.server.oninitialized = () => { initialized = true; };
    await server.connect(new StdioServerTransport());
    await finished;
  } finally {
    let cleanupComplete = false;
    try { await stop(); cleanupComplete = true; }
    finally {
      // Keep the same rejected shutdown registered while an OS lock remains;
      // a later signal cannot treat an absent handler as successful cleanup.
      if (cleanupComplete) removeShutdown();
      else process.stderr.write('Receiver ownership retained: cleanup UNKNOWN\n');
      process.stdin.removeListener('end', onEof);
    }
  }
}
