import * as fs from 'node:fs';
import * as path from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { assertWorkspace, bindProfile, boundProfile, claimBinding, identifier, provisionBinding, readBinding, readBindings, readProfile,
  settleInterruptedBindings, writeBinding, type CodexBinding } from './codexBindings';
import { retryableEnrollment } from './codexAutojoin';
import { enroll, requireSdkEnrollment } from './codexMcp';
import { ScodeRecoveryRequiredError, serveScodeMcp } from './mcp';
import { registerCommandShutdown } from './lifecycle';
import { openClaudeDelivery } from './claudeDelivery';
import { takeClaudeDeliveries } from './claudeWake';

/**
 * Every interactive Claude Code session joins the agent network as its own
 * Agent, the way each user root thread of Codex does, with no launch flag. Claude Code starts one MCP server
 * per session and names the session in CLAUDE_CODE_SESSION_ID (stable across
 * --continue/--resume), so the session id is the native root: the first start
 * enrolls `claude-<32 hex>` through the operator's adapter, later starts reuse
 * the original Agent and ACP session. The bridge owns the session's mailbox
 * (peerInput v3) and appends budgeted deliveries to the session's spool; the
 * `--claude-watch` SessionStart and CwdChanged hook has Claude Code watch the
 * spool and the `--claude-deliver` FileChanged hook (asyncRewake) hands each
 * new delivery to Claude, the counterpart of the `thread/queue/add` a Codex
 * attachment uses.
 */
export interface ClaudeAutojoinConfig {
  version: 1;
  mode: 'claude-autojoin';
  /** Private directory: bindings, and per session its spool and delivery log. */
  stateDirectory: string;
  auditLog: string;
  /** The same operator enrollment adapter Codex attachments use. */
  enrollmentArgv: string[];
  /** Mailbox offers carry every sender the Node stamped; there is no allowlist. */
  peerPolicy: 'node-namespace';
}

export function readClaudeAutojoinConfig(file: string): ClaudeAutojoinConfig {
  return validateClaudeAutojoinConfig(JSON.parse(fs.readFileSync(path.resolve(file), 'utf8')) as ClaudeAutojoinConfig);
}

export function validateClaudeAutojoinConfig(config: ClaudeAutojoinConfig): ClaudeAutojoinConfig {
  if (!config || config.version !== 1 || config.mode !== 'claude-autojoin'
      || typeof config.stateDirectory !== 'string' || !path.isAbsolute(config.stateDirectory)
      || typeof config.auditLog !== 'string' || !path.isAbsolute(config.auditLog)
      || !Array.isArray(config.enrollmentArgv) || !config.enrollmentArgv.length
      || config.enrollmentArgv.some(arg => typeof arg !== 'string' || !arg || arg.includes('\0'))
      || !path.isAbsolute(config.enrollmentArgv[0]) || config.peerPolicy !== 'node-namespace') {
    throw new Error('Claude autojoin config requires version:1, mode claude-autojoin, absolute stateDirectory/auditLog, '
      + 'an absolute enrollmentArgv and peerPolicy node-namespace');
  }
  return config;
}

/** Claude Code's human-driven entrypoints. Print-mode, SDK, CI and hosted
 * sessions have no user to address, like a Codex thread that is not a user
 * root, so they run without an Agent. A missing or other entrypoint fails
 * closed. The MCP entry and both hooks decide with this predicate. */
const INTERACTIVE_ENTRYPOINTS = new Set(['cli', 'claude-vscode', 'claude-desktop']);

export function joinsAgentNetwork(environment: NodeJS.ProcessEnv): boolean {
  return INTERACTIVE_ENTRYPOINTS.has(environment.CLAUDE_CODE_ENTRYPOINT ?? '');
}

/** The session's private spool, shared by its bridge and its hooks. */
export function claudeWakeSpool(config: ClaudeAutojoinConfig, sessionId: string): string {
  if (!identifier(sessionId)) throw new Error('A Claude Code session id is required');
  return path.join(config.stateDirectory, `${sessionId}.wake.jsonl`);
}

export async function runClaudeMcp(file: string, environment: NodeJS.ProcessEnv = process.env, lifecycle: {
  registerShutdown?: typeof registerCommandShutdown;
} = {}): Promise<void> {
  const config = readClaudeAutojoinConfig(file);
  if (!joinsAgentNetwork(environment)) {
    // Claude Code still starts the entry; a server without tools adds nothing.
    await new McpServer({ name: 'nexus-scode', version: '1.0.0' }).connect(new StdioServerTransport());
    return;
  }
  const sessionId = environment.CLAUDE_CODE_SESSION_ID ?? '';
  if (!identifier(sessionId)) throw new Error('--claude runs as a Claude Code MCP server; CLAUDE_CODE_SESSION_ID is missing');
  const workspace = environment.CLAUDE_PROJECT_DIR || process.cwd();
  const bindingDirectory = path.join(config.stateDirectory, 'bindings');
  const bindings = readBindings(bindingDirectory);
  // The directory is shared: another session's `provisioning` may belong to its running bridge.
  const own = bindings.get(sessionId);
  if (own) await settleInterruptedBindings(bindingDirectory, new Map([[sessionId, own]]));
  const binding = await claimBinding(bindingDirectory, bindings, { id: sessionId, cwd: workspace, frontend: 'claude' });
  const delivery = openClaudeDelivery({ stateDirectory: config.stateDirectory, sessionId, actor: binding.actor,
    spool: claudeWakeSpool(config, sessionId) });
  try {
    await serveScodeMcp({ auditLog: config.auditLog, claude: delivery }, async () => {
      if (binding.state === 'recovery_required') {
        // The file has the outcome once --recover-claude-binding has finished, or
        // once this session's previous bridge has: a stopping bridge still waits
        // for its adapter, and `pending` says that the operation may run again.
        const saved = readBinding(bindingDirectory, `${sessionId}.json`);
        if (saved.state !== 'ready' && saved.state !== 'pending') {
          throw new ScodeRecoveryRequiredError('The outcome of this session\'s enrollment is unknown, so it is not repeated automatically',
            [process.execPath, path.resolve(process.argv[1]), '--recover-claude-binding', sessionId, '--config', path.resolve(file)]);
        }
        Object.assign(binding, saved);
      }
      // A retryable failure keeps the binding pending, so the next attempt drives the same operation.
      await provisionBinding(bindingDirectory, binding, workspace, claim => enroll(config.enrollmentArgv, claim),
        retryableEnrollment);
      const profile = boundProfile(binding);
      // The owned scode publishes this as the session's peer label.
      return { ...profile, env: { ...profile.env, SUDOCODE_CODEX_PEER_ATTACHMENT: JSON.stringify({
        actor: binding.actor, workspace: path.basename(workspace) || 'filesystem root', frontend: 'Claude Code' }) },
      version: 1, auditLog: config.auditLog };
    }, lifecycle);
  } finally { await delivery.close(); }
}

/** Claude Code's JSON hook input names the session and the hook event, and for FileChanged the path and event. */
function hookInput(text: string): { session_id?: unknown; hook_event_name?: unknown; file_path?: unknown; event?: unknown } {
  const value = JSON.parse(text || '{}') as unknown;
  return value && typeof value === 'object' ? value : {};
}

const samePath = (left: string, right: string) => {
  if (path.resolve(left) === path.resolve(right)) return true;
  try { return fs.realpathSync(left) === fs.realpathSync(right); } catch { return false; }
};

/** The hook events whose output names the spool in `watchPaths`. On every
 * working-directory change, including a shell that returns to the project
 * after a command ran elsewhere, Claude Code rebuilds the dynamic watch list
 * from the CwdChanged hooks' output alone and drops what SessionStart named. */
const WATCH_EVENTS = new Set(['SessionStart', 'CwdChanged']);

/** SessionStart and CwdChanged: the JSON that has Claude Code watch this
 * session's spool, or nothing for a session without an Agent. Local files
 * only: no network, no scode. */
export function claudeWatch(file: string, input: string, environment: NodeJS.ProcessEnv = process.env): string | undefined {
  const config = readClaudeAutojoinConfig(file);
  if (!joinsAgentNetwork(environment)) return undefined;
  const hook = hookInput(input);
  const event = hook.hook_event_name;
  if (typeof event !== 'string' || !WATCH_EVENTS.has(event)) {
    throw new Error('--claude-watch serves the SessionStart and CwdChanged hooks');
  }
  const spool = claudeWakeSpool(config, String(hook.session_id ?? ''));
  // The watched path exists before the bridge's first delivery.
  fs.mkdirSync(config.stateDirectory, { recursive: true, mode: 0o700 });
  fs.writeFileSync(spool, '', { flag: 'a', mode: 0o600 });
  return JSON.stringify({ hookSpecificOutput: { hookEventName: event, watchPaths: [spool] } });
}

/** FileChanged: the text of this session's new deliveries, each claimed by
 * exactly one run, or nothing for another path, a removal or no new entry. */
export function claudeDeliver(file: string, input: string, environment: NodeJS.ProcessEnv = process.env): string | undefined {
  const config = readClaudeAutojoinConfig(file);
  if (!joinsAgentNetwork(environment)) return undefined;
  const event = hookInput(input);
  const spool = claudeWakeSpool(config, String(event.session_id ?? ''));
  if (event.event === 'unlink' || typeof event.file_path !== 'string' || !samePath(event.file_path, spool)) return undefined;
  return takeClaudeDeliveries(spool);
}

/** Finish one session's original enrollment whose outcome its bridge does not
 * know. The adapter runs the same operation again: the Node operator answers
 * from its receipt and never resubmits an issuance it may have sent, so this
 * issues no second credential. An operation the operator never received is
 * issued now, for the first time. Without a completed result the binding stays
 * as it is. A running bridge finds the result by itself. */
export async function recoverClaudeBinding(file: string, sessionId: string) {
  if (!identifier(sessionId)) throw new Error('An original Claude Code session ID is required');
  const config = readClaudeAutojoinConfig(file);
  requireSdkEnrollment(config.enrollmentArgv);
  const directory = path.join(config.stateDirectory, 'bindings');
  const binding = readBindings(directory).get(sessionId);
  if (!binding || binding.origin !== 'enrollment' || !['recovery_required', 'ready'].includes(binding.state)) {
    throw new Error(binding && binding.origin === 'enrollment'
      ? `This enrollment is ${binding.state}, not recovery_required; the session's bridge continues it by itself`
      : 'No original enrollment is recorded for this Claude Code session');
  }
  const { actor, operationId, workspace } = binding;
  let ready = binding;
  if (binding.state !== 'ready') {
    assertWorkspace(binding, workspace);
    const result = await enroll(config.enrollmentArgv, { version: 1, actor, operationId, threadId: sessionId, workspace })
      .catch(error => {
        if (!retryableEnrollment(error)) throw error;
        throw new Error(`The enrollment did not finish; run the same command again. ${String(error)}`, { cause: error });
      });
    if (result.actor !== actor || !path.isAbsolute(result.configFile)) throw new Error('Enrollment returned another actor or a nonabsolute profile');
    const restored: CodexBinding = { ...binding, state: 'ready', configFile: result.configFile };
    bindProfile(restored, readProfile(result.configFile), result.workspaceBinding);
    if ((binding.configFile !== undefined && binding.configFile !== restored.configFile)
        || (binding.acp !== undefined && !isDeepStrictEqual(binding.acp, restored.acp))
        || (binding.workspaceBinding !== undefined && !isDeepStrictEqual(binding.workspaceBinding, restored.workspaceBinding))) {
      throw new Error('Completed enrollment differs from a previously frozen binding');
    }
    await writeBinding(directory, restored);
    ready = restored;
  }
  return { state: 'ready', sessionId, actor, operationId, acpSessionId: ready.acp!.sessionId };
}
