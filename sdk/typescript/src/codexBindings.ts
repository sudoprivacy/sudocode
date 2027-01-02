import { createHash, randomBytes, randomUUID } from 'node:crypto';
import { channel } from 'node:diagnostics_channel';
import { closeSync, createReadStream, fsyncSync, linkSync, mkdirSync, openSync, readFileSync, readdirSync,
  realpathSync, unlinkSync, writeSync } from 'node:fs';
import { rename } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual } from 'node:util';
import * as path from 'node:path';
import { SCODE_PROFILE_OPTIONS, type ScodeAcpConfig } from './scodeAcp';

// One local observation per blocked publication. Never expose a binding,
// path, actor or error object on the process-wide diagnostics channel.
const bindingRetry = channel('sudocode.codex.binding.retry');

export interface CodexAgentClaim {
  version: 1;
  actor: string;
  operationId: string;
  threadId: string;
  workspace: string;
}

/** The installed operator may select a private ACP context without granting it
 * access to the native project. This is a trusted local response, not a claim
 * from a peer and not a signature or additional-directory permission.
 */
export interface CodexWorkspaceBinding {
  version: 1;
  actor: string;
  operationId: string;
  threadId: string;
  nativeCanonicalWorkspace: string;
  acpCanonicalWorkspace: string;
}

export interface CodexBinding extends Omit<CodexAgentClaim, 'version'> {
  version: 2;
  origin: 'enrollment' | 'existing';
  canonicalWorkspace: string;
  state: 'pending' | 'provisioning' | 'ready' | 'recovery_required';
  configFile?: string;
  acp?: { sessionId: string; workspace: string; canonicalWorkspace: string };
  workspaceBinding?: CodexWorkspaceBinding;
}

export function identifier(value: unknown): value is string {
  return typeof value === 'string' && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(value);
}

export function canonicalWorkspace(value: unknown): string {
  if (typeof value !== 'string' || !path.isAbsolute(value)) throw new Error('An absolute workspace is required');
  return realpathSync.native(value);
}

function sessionId(value: unknown): value is string {
  return typeof value === 'string' && !!value && value === value.trim() && !value.includes('\0');
}

export function assertWorkspace(binding: CodexBinding, workspace: unknown): void {
  if (canonicalWorkspace(workspace) !== binding.canonicalWorkspace
      || canonicalWorkspace(binding.workspace) !== binding.canonicalWorkspace) {
    throw new Error('Native root workspace differs from its durable binding');
  }
}

/** An enrollment can fill in a previously unknown profile, but a running
 * attachment cannot change the claim its mailbox and journal belong to. */
export function assertBindingContinuation(original: CodexBinding, next: CodexBinding): void {
  const keys = ['version', 'origin', 'threadId', 'actor', 'operationId', 'workspace',
    'canonicalWorkspace', 'configFile', 'acp', 'workspaceBinding'] as const;
  if (keys.some(key => original[key] !== undefined && !isDeepStrictEqual(original[key], next[key]))
      || (original.state === 'ready' && !isDeepStrictEqual(original, next))) {
    throw new Error('Completed enrollment differs from a previously frozen binding');
  }
}

/** The profile a file holds. The file may be the config file of a
 * fixed-session entry: the profile is the options a profile file holds, and
 * the file's other keys are that entry's. */
export function readProfile(file: string, expectedSha256?: string): ScodeAcpConfig {
  const bytes = readFileSync(file);
  if (expectedSha256 !== undefined && createHash('sha256').update(bytes).digest('hex') !== expectedSha256) {
    throw new Error('Existing ACP profile differs from the selected mailbox upgrade');
  }
  const content = Object(JSON.parse(bytes.toString('utf8'))) as Record<string, unknown>;
  return Object.fromEntries(SCODE_PROFILE_OPTIONS.filter(name => name in content)
    .map(name => [name, content[name]])) as unknown as ScodeAcpConfig;
}

/** Freeze the original ACP context before connecting; imports may have a
 * deliberately different workspace, while new enrollments retain their claim.
 */
export function bindProfile(binding: CodexBinding, profile: ScodeAcpConfig, workspaceBinding?: CodexWorkspaceBinding): void {
  if (!sessionId(profile.acpSessionId)) throw new Error('An explicit existing ACP session ID is required');
  const canonical = canonicalWorkspace(profile.workspace);
  if (workspaceBinding !== undefined) {
    assertWorkspaceBinding(binding, canonical, workspaceBinding);
    binding.workspaceBinding = workspaceBinding;
  }
  if (binding.origin === 'enrollment' && !binding.workspaceBinding && canonical !== binding.canonicalWorkspace) {
    throw new Error('Enrolled ACP workspace differs from its native workspace claim');
  }
  binding.acp = { sessionId: profile.acpSessionId, workspace: profile.workspace, canonicalWorkspace: canonical };
}

function assertWorkspaceBinding(binding: CodexBinding, acpWorkspace: string, proof: CodexWorkspaceBinding): void {
  if (binding.origin !== 'enrollment' || !proof || proof.version !== 1
      || Object.keys(proof).sort().join(',') !== 'acpCanonicalWorkspace,actor,nativeCanonicalWorkspace,operationId,threadId,version'
      || proof.actor !== binding.actor || proof.operationId !== binding.operationId || proof.threadId !== binding.threadId
      || proof.nativeCanonicalWorkspace !== binding.canonicalWorkspace || proof.acpCanonicalWorkspace !== acpWorkspace) {
    throw new Error('Operator workspace binding differs from the original claim or ACP workspace');
  }
}

export function boundProfile(binding: CodexBinding, expectedSha256?: string): ScodeAcpConfig {
  if (!binding.configFile || !binding.acp) throw new Error('Durable binding lacks its frozen ACP context');
  const profile = readProfile(binding.configFile, expectedSha256);
  if (profile.acpSessionId !== binding.acp.sessionId) throw new Error('ACP session differs from its durable binding');
  if (canonicalWorkspace(profile.workspace) !== binding.acp.canonicalWorkspace
      || canonicalWorkspace(binding.acp.workspace) !== binding.acp.canonicalWorkspace) {
    throw new Error('ACP workspace differs from its durable binding');
  }
  if (binding.workspaceBinding) assertWorkspaceBinding(binding, binding.acp.canonicalWorkspace, binding.workspaceBinding);
  return profile;
}

/** Select a verified scode executable for this attachment only. Keep the
 * existing profile, workspace, ACP session, arguments and environment. */
export interface MailboxScodeUpgrade {
  readonly executable: string;
  readonly executableSha256: string;
  readonly profileSha256: string;
}

export async function upgradedMailboxProfile(binding: CodexBinding, upgrade: MailboxScodeUpgrade): Promise<ScodeAcpConfig> {
  if (!upgrade || typeof upgrade.executable !== 'string' || !path.isAbsolute(upgrade.executable) || !/^[a-f0-9]{64}$/.test(upgrade.executableSha256)
      || !/^[a-f0-9]{64}$/.test(upgrade.profileSha256)) throw new Error('Invalid mailbox executable selection');
  const profile = boundProfile(binding, upgrade.profileSha256);
  if (!Array.isArray(profile.scodeArgv) || typeof profile.scodeArgv[0] !== 'string' || !path.isAbsolute(profile.scodeArgv[0])) {
    throw new Error('Existing ACP profile must select its executable by absolute path');
  }
  const executable = realpathSync.native(upgrade.executable);
  const digest = createHash('sha256');
  for await (const bytes of createReadStream(executable)) digest.update(bytes);
  if (digest.digest('hex') !== upgrade.executableSha256) throw new Error('Selected scode executable digest changed');
  return { ...profile, scodeArgv: [executable, ...profile.scodeArgv.slice(1)] };
}

export async function writeBinding(directory: string, binding: CodexBinding, create = false): Promise<void> {
  mkdirSync(directory, { recursive: true, mode: 0o700 });
  const file = path.join(directory, `${binding.threadId}.json`);
  const original = create ? undefined : readFileSync(file);
  if (original) {
    const previous = JSON.parse(original.toString('utf8')) as CodexBinding;
    if (['version','origin','threadId','actor','operationId','workspace','canonicalWorkspace']
      .some(key => previous[key as keyof CodexBinding] !== binding[key as keyof CodexBinding])) {
      throw new Error('Durable binding identity changed before local publication');
    }
    // A completed enrollment is final: a late writer that still holds an older outcome cannot undo it.
    if (previous.state === 'ready' && binding.state !== 'ready') throw new Error('Durable binding is already ready');
  }
  const temporary = `${file}.${randomUUID()}.tmp`;
  const handle = openSync(temporary, 'wx', 0o600);
  try {
    try { writeSync(handle, JSON.stringify(binding) + '\n'); fsyncSync(handle); }
    finally { closeSync(handle); }
    // Exclusive initial publication cannot overwrite an existing mapping.
    if (create) linkSync(temporary, file);
    else {
      // Windows can temporarily deny replacement while another process holds
      // the destination without delete sharing. Retry only publication of the
      // same fsynced bytes, never enrollment, ACP or a native input operation.
      // The sole owner still fences this file; changed bytes refuse recovery.
      const deadline = performance.now() + 1000;
      let firstError: unknown;
      for (;;) {
        if (!readFileSync(file).equals(original!)) {
          throw new Error('Durable binding changed during local publication', {cause:firstError});
        }
        try { await rename(temporary, file); break; }
        catch (error) {
          const first = firstError === undefined;
          firstError ??= error;
          const code = (error as NodeJS.ErrnoException).code ?? '';
          if (process.platform !== 'win32'
              || !['EPERM', 'EACCES', 'EBUSY'].includes(code)
              || performance.now() >= deadline) throw firstError;
          if (first && bindingRetry.hasSubscribers) bindingRetry.publish({state: binding.state, code});
          await delay(Math.min(20, Math.max(1, deadline - performance.now())));
        }
      }
    }
    if (create) unlinkSync(temporary);
    if (process.platform !== 'win32') {
      const parent = openSync(directory, 'r');
      try { fsyncSync(parent); } finally { closeSync(parent); }
    }
  } finally {
    try { unlinkSync(temporary); }
    catch (error) { if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error; }
  }
}

/** One root's binding, checked. `file` is its name in the directory. */
export function readBinding(directory: string, file: string): CodexBinding {
  const binding = JSON.parse(readFileSync(path.join(directory, file), 'utf8')) as CodexBinding;
  if (typeof binding.canonicalWorkspace !== 'string' || !path.isAbsolute(binding.canonicalWorkspace)) {
    throw new Error(`Durable Codex binding lacks a canonical workspace; operator migration required: ${file}`);
  }
  if (binding.version !== 2) throw new Error(`Durable Codex binding requires explicit operator migration: ${file}`);
  if (!identifier(binding.threadId) || file !== `${binding.threadId}.json`
      || typeof binding.actor !== 'string' || !/^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/.test(binding.actor)
      || !identifier(binding.operationId)
      || typeof binding.workspace !== 'string' || !path.isAbsolute(binding.workspace)
      || !['enrollment', 'existing'].includes(binding.origin)
      || !['pending', 'provisioning', 'ready', 'recovery_required'].includes(binding.state)
      || (binding.state === 'ready' && (!binding.configFile || !path.isAbsolute(binding.configFile)
        || !binding.acp || !sessionId(binding.acp.sessionId) || !path.isAbsolute(binding.acp.workspace)
        || !path.isAbsolute(binding.acp.canonicalWorkspace)))
      || (binding.origin === 'existing' && binding.state !== 'ready')
      || (binding.origin === 'enrollment' && !binding.workspaceBinding && binding.acp && binding.acp.canonicalWorkspace !== binding.canonicalWorkspace)) {
    throw new Error(`Invalid durable Codex binding: ${file}`);
  }
  if (binding.workspaceBinding) {
    if (!binding.acp) throw new Error(`Operator workspace binding lacks ACP context: ${file}`);
    assertWorkspaceBinding(binding, binding.acp.canonicalWorkspace, binding.workspaceBinding);
  }
  return binding;
}

export function readBindings(directory: string): Map<string, CodexBinding> {
  mkdirSync(directory, { recursive: true, mode: 0o700 });
  const result = new Map<string, CodexBinding>();
  const actors = new Set<string>();
  for (const file of readdirSync(directory).filter(file => file.endsWith('.json'))) {
    const binding = readBinding(directory, file);
    if (actors.has(binding.actor)) throw new Error(`Duplicate durable Codex binding: ${file}`);
    actors.add(binding.actor); result.set(binding.threadId, binding);
  }
  return result;
}

/** A native root that receives its own Agent: a Codex thread or a Claude Code session. */
export interface NativeRoot { id: string; cwd: string; frontend: 'codex' | 'claude' }

/** The enrollment authority's answer for one claim (see enrollCodexAgent). */
export interface ProvisionedAgent { actor: string; configFile: string; workspaceBinding?: CodexWorkspaceBinding }

/** Verify a completed operator result before changing either the running
 * claim or its durable record. Recovery and the first enrollment agree. */
export function completedBinding(binding: CodexBinding, result: ProvisionedAgent, profile?: ScodeAcpConfig): CodexBinding {
  if (result.actor !== binding.actor || !path.isAbsolute(result.configFile)) throw new Error('Enrollment returned another actor or a nonabsolute profile');
  const restored: CodexBinding = { ...binding, state: 'ready', configFile: result.configFile };
  bindProfile(restored, profile ?? readProfile(result.configFile), result.workspaceBinding);
  assertBindingContinuation(binding, restored);
  return restored;
}

/** How often a running bridge reads the local records of an enrollment that awaits recovery. */
export const RECOVERY_CHECK_MS = 5_000;

/** Names operator enrollment issues: `<frontend>-<32 hex>` (before readable
 * names) or `<frontend>-<workspace slug>-<8 hex>`. */
export const ENROLLED_ACTOR = /^(?:codex|claude)-(?:[0-9a-f]{32}|[a-z0-9][a-z0-9-]{0,23}-[0-9a-f]{8})$/;

/** A new actor names its workspace folder so a peer list shows who it is. */
export function mintActor(root: NativeRoot): string {
  const slug = path.win32.basename(root.cwd).toLowerCase().replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+/, '').slice(0, 24).replace(/-+$/, '') || 'workspace';
  return `${root.frontend}-${slug}-${randomBytes(4).toString('hex')}`;
}

/** Return the root's durable binding, persisting a new pending one first. */
export async function claimBinding(directory: string, bindings: Map<string, CodexBinding>, root: NativeRoot): Promise<CodexBinding> {
  const existing = bindings.get(root.id);
  if (existing) return existing;
  const binding: CodexBinding = { version: 2, origin: 'enrollment', actor: mintActor(root),
    operationId: randomUUID(), threadId: root.id, workspace: root.cwd,
    canonicalWorkspace: canonicalWorkspace(root.cwd), state: 'pending' };
  // Persist the original operation BEFORE asking any enrollment authority.
  await writeBinding(directory, binding, true);
  bindings.set(root.id, binding);
  return binding;
}

/** A binding loaded as `provisioning` belongs to an owner that stopped mid
 * enrollment; its outcome is unknown to this owner, so it needs recovery. */
export async function settleInterruptedBindings(directory: string, bindings: Map<string, CodexBinding>): Promise<void> {
  for (const binding of bindings.values()) {
    if (binding.state !== 'provisioning') continue;
    // That owner may have finished since the directory was read.
    const current = readBinding(directory, `${binding.threadId}.json`);
    assertBindingContinuation(binding, current);
    Object.assign(binding, current);
    if (binding.state !== 'provisioning') continue;
    binding.state = 'recovery_required';
    await writeBinding(directory, binding);
  }
}

/** Bring a binding to `ready` through its original operation. A failure the
 * authority calls retryable (nothing issued, or a resumable issued operation)
 * stays pending for the same operation; any other failure is
 * recovery_required, so an uncertain issuance is never replayed or reminted. */
export async function provisionBinding(directory: string, binding: CodexBinding, cwd: string,
  resolveAgent: (claim: Readonly<CodexAgentClaim>) => Promise<ProvisionedAgent>,
  retryable: (error: unknown) => boolean): Promise<void> {
  assertWorkspace(binding, cwd);
  if (binding.state === 'recovery_required') throw new Error('Prior enrollment outcome is unknown; operator recovery of the original actor/operation is required');
  if (binding.state !== 'pending') return;
  binding.state = 'provisioning';
  await writeBinding(directory, binding);
  try {
    const profile = await resolveAgent(Object.freeze({ version: 1, actor: binding.actor,
      operationId: binding.operationId, threadId: binding.threadId, workspace: binding.workspace }));
    Object.assign(binding, completedBinding(binding, profile));
    await writeBinding(directory, binding);
  } catch (error) {
    binding.state = retryable(error) ? 'pending' : 'recovery_required';
    try { await writeBinding(directory, binding); }
    catch (persistenceError) {
      throw new AggregateError([error, persistenceError], 'Enrollment outcome and recovery-state persistence both failed', { cause: error });
    }
    throw error;
  }
}

