import { spawn } from 'node:child_process';
import { setTimeout as delay } from 'node:timers/promises';
import { createHash, timingSafeEqual, randomBytes, randomUUID } from 'node:crypto';
import { appendFileSync, readFileSync, mkdirSync, statSync, writeFileSync } from 'node:fs';
import { connect, createServer, type Server, type Socket } from 'node:net';
import * as path from 'node:path';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { z } from 'zod';
import { codexOwnerObservation } from './codexOwnerObservation';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { codexMailboxAdmission } from './codexMailboxAdmission';
import { connectCodexAutojoin, retryableEnrollment, type CodexAgentClaim, type CodexAgentProfile, type CodexAutojoin } from './codexAutojoin';
import type { CodexMailboxAdmission } from './codexMailboxOwner';
import type { CodexMailboxPresentation } from './codexMailboxPresentation';
import { ADAPTER_LIMIT_MS, runEnrollmentCommand } from './enrollmentCommand';
import { completeIssuedCodexEnrollment, EnrollmentIncompleteError, readCompletedCodexEnrollment } from './codexEnrollment';
import { validateCodexConnectionConfig, CodexCleanupUnknownError, type CodexConnectionConfig } from './codexConnection';
import { PEER_INPUT_VERSION, ScodeCleanupUnknownError } from './scodeAcp';
import { registerCommandShutdown } from './lifecycle';
import { CURRENT_MAILBOX_PROFILE, usesManualInbox, type MailboxProfileVersion } from './mailboxPresentation';
import { registerScodeMcpTools } from './mcpTools';
import { readBridgeStatus, registerBridgeStatus } from './bridgeStatus';
import { timeout } from './timeout';
import { OWNER_RECOVERY, relayCodexMcp } from './codexMcpRelay';
import { prepareWindowsOwnerTask, startWindowsOwnerTask, type WindowsCodexOwnerPreparation } from './windowsCodexOwner';
import { ScodeA2aError } from './scodeA2a';
import { runCodexUserEntry } from './codexLaunch';
import { assertWorkspace, bindProfile, canonicalWorkspace, completedBinding, identifier, readBindings, readProfile, RECOVERY_CHECK_MS, writeBinding,
  type CodexBinding } from './codexBindings';

export interface CodexMcpConfig {
  version: MailboxProfileVersion;
  mode: 'codex-autojoin';
  native: CodexConnectionConfig;
  stateDirectory: string;
  auditLog: string;
  peers: string[];
  peerPolicy?: 'allowlist' | 'node-namespace';
  /** Marks the file as a mailbox profile and names the scode `peerInput`
   * protocol its receivers speak. The owner verifies durable queued inputs. */
  peerInputVersion: typeof PEER_INPUT_VERSION;
  /** Explicit operator-owned adapter to the existing authorized enrollment path. */
  enrollmentArgv: string[];
  endpoint: {port: number; token: string};
}

/** The initializer and one-time installation consume the same native commands. */
export function codexMcpInstallationCommands(file: string, entry: string): {
  native: CodexConnectionConfig; registrationArgv: string[]; nativePreparationArgv: string[];
} {
  const {config} = readMailboxProfile(file);
  if (!path.isAbsolute(entry) || !statSync(entry).isFile()) throw new Error('An existing absolute bridge entry is required');
  return {native:config.native,...nativeCommands(file,config.native.codexArgv,entry)};
}

function nativeCommands(file:string,codexArgv:string[],entry:string):{
  registrationArgv:string[];nativePreparationArgv:string[];nativeProxyArgv:string[];userEntryArgv:string[];
} {
  return {registrationArgv:[...codexArgv,'mcp','add','nexus_scode','--',process.execPath,entry,'--codex','--config',file],
    nativePreparationArgv:[...codexArgv,'app-server','daemon','start'],
    nativeProxyArgv:[...codexArgv,'app-server','proxy'],
    userEntryArgv:[process.execPath,entry,'--launch-codex','--config',file,'--']};
}

/** Prepare the portable private config and the native global-MCP command.
 * Deliberately do not change a running controller, node or global configuration.
 */
export function prepareCodexMcp(file: string, nativeCommand: string | string[] | CodexConnectionConfig, enrollmentArgv: string[], peers: string[],
  entry: string, port = 23262, peerPolicy: CodexMcpConfig['peerPolicy'] = 'allowlist', commandEntry?:string): {
    configFile: string; registrationArgv: string[]; nativePreparationArgv: string[]; nativeProxyArgv: string[];
    ownerPreparationArgv?: string[]; userEntryArgv: string[]; installationArgv?:string[]; installed: false;
  } {
  const native = typeof nativeCommand === 'string' ? {codexArgv:[nativeCommand]}
    : Array.isArray(nativeCommand) ? {codexArgv:nativeCommand} : nativeCommand;
  validateCodexConnectionConfig(native);
  const codexArgv = native.codexArgv;
  if(commandEntry!==undefined && (!path.isAbsolute(commandEntry)||/[\0\r\n]/.test(commandEntry)))throw new Error('An absolute ordinary Codex command path is required');
  if(![file,codexArgv[0],entry].every(value=>typeof value==='string'&&path.isAbsolute(value))
      || !statSync(codexArgv[0]).isFile() || !statSync(entry).isFile())throw new Error('Existing absolute native executable/entry and private config paths are required');
  const parent = path.dirname(file);
  mkdirSync(parent,{recursive:true,mode:0o700});
  const config: CodexMcpConfig = {version:CURRENT_MAILBOX_PROFILE,mode:'codex-autojoin',native,
    stateDirectory:path.join(parent,'codex-agents'),auditLog:path.join(parent,'codex-network.jsonl'),
    peers,peerPolicy,peerInputVersion:PEER_INPUT_VERSION,enrollmentArgv,
    endpoint:{port,token:randomBytes(32).toString('hex')}};
  // Validate before publishing. This initializer neither runs the enrollment
  // command nor copies its authority into the runtime package.
  validateRuntimeShape(config);
  writeFileSync(file,JSON.stringify(config,null,2)+'\n',{flag:'wx',mode:0o600});
  return {configFile:file,...(process.platform==='win32'
      ? {ownerPreparationArgv:[process.execPath,entry,'--prepare-codex-owner','--config',file]} : {}),
    ...nativeCommands(file,codexArgv,entry),...(commandEntry
      ?{installationArgv:[process.execPath,entry,'--install-codex','--config',file,'--command-entry',commandEntry]}:{}),installed:false};
}

/** Validate the same private runtime before preparing its Windows owner action. */
export function prepareWindowsCodexOwner(file: string, entry: string): WindowsCodexOwnerPreparation {
  readMailboxProfile(file);
  return prepareWindowsOwnerTask(file, entry);
}

/** The ordinary user entry starts Codex with the native prefix of a runtime
 * file of valid shape. It serves no peer messages, so it starts from a file
 * whether or not the file is a mailbox profile. */
export async function launchCodexFromConfig(file: string, args: string[]): Promise<number> {
  return runCodexUserEntry(readRuntimeFile(file).config.native,args);
}

export interface ExistingCodexAgentBinding {
  threadId: string;
  workspace: string;
  actor: string;
  configFile: string;
  acpSessionId: string;
}

/** Prepare one explicit legacy mapping, without connecting either session.
 * The normal owner's same exclusive endpoint prevents an import while it runs.
 */
export async function prepareExistingCodexBinding(file: string, existing: ExistingCodexAgentBinding): Promise<{
  prepared: true; startedAgent: false; threadId: string; actor: string; acpSessionId: string;
}> {
  const {config} = readMailboxProfile(file);
  if (!existing || Object.keys(existing).some(key=>!['threadId','workspace','actor','configFile','acpSessionId'].includes(key))
      || !identifier(existing.threadId) || typeof existing.actor !== 'string'
      || !/^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/.test(existing.actor)
      || typeof existing.workspace !== 'string' || !path.isAbsolute(existing.workspace)
      || typeof existing.configFile !== 'string' || !path.isAbsolute(existing.configFile)
      || typeof existing.acpSessionId !== 'string' || !existing.acpSessionId.trim()) {
    throw new Error('An explicit existing thread, actor, native workspace, ACP profile and session are required');
  }
  return withStoppedOwner(config, async () => {
    const bindings = readBindings(config.stateDirectory);
    if (bindings.has(existing.threadId) || [...bindings.values()].some(binding=>binding.actor===existing.actor)) {
      throw new Error('An existing thread or actor binding cannot be overwritten or assigned twice');
    }
    const profile = readProfile(existing.configFile);
    if (profile.acpSessionId !== existing.acpSessionId) throw new Error('Existing ACP session differs from the explicit import');
    const binding: CodexBinding = {version:2,origin:'existing',operationId:randomUUID(),
      threadId:existing.threadId,workspace:existing.workspace,canonicalWorkspace:canonicalWorkspace(existing.workspace),
      actor:existing.actor,configFile:existing.configFile,state:'ready'};
    bindProfile(binding, profile);
    await writeBinding(config.stateDirectory, binding, true);
    return {prepared:true,startedAgent:false,threadId:existing.threadId,actor:existing.actor,acpSessionId:existing.acpSessionId};
  });
}

/** This package's own adapter: recovery relies on what it promises about a repeated operation. */
function sdkEnrollment(argv: string[]): boolean {
  return argv.length === 5 && path.isAbsolute(argv[1]) && argv[2] === '--enroll-codex'
    && argv[3] === '--config' && path.isAbsolute(argv[4]);
}
export function requireSdkEnrollment(argv: string[]): void {
  if (!sdkEnrollment(argv)) throw new Error('Binding recovery requires the configured SDK enrollment operator');
}

/** Long enough for a running owner's next check and its refresh. */
const OWNER_SETTLE_MS = 2 * RECOVERY_CHECK_MS;

/** Finish one thread's original enrollment and settle its binding. First the
 * operation is completed through the adapter, unless it already is: the Node
 * operator answers from its receipt and never resubmits an issuance it may have
 * sent. Then the one writer settles the binding: this command while it holds the
 * owner's endpoint, or else the running owner, which adopts the result when the
 * thread is loaded. `completed` says that no owner has settled it yet. */
export async function recoverCompletedCodexBinding(file: string, threadId: string, originalGrant?: string) {
  if (!identifier(threadId)) throw new Error('An original Codex thread ID is required');
  const {config} = readMailboxProfile(file);
  const argv = config.enrollmentArgv;
  requireSdkEnrollment(argv);
  const read = () => {
    const binding = readBindings(config.stateDirectory).get(threadId);
    if (!binding || binding.origin !== 'enrollment' || !['recovery_required','ready'].includes(binding.state)) {
      throw new Error('An original enrollment awaiting recovery or already ready is required');
    }
    assertWorkspace(binding, binding.workspace);
    const {actor,operationId,workspace} = binding;
    return {binding, claim: {version:1,actor,operationId,threadId,workspace} as CodexAgentClaim};
  };
  const completed = () => {
    const {binding,claim} = read();
    const {result,profile} = readCompletedCodexEnrollment(argv[4],claim);
    return {binding, restored: completedBinding(binding,result,profile)};
  };
  const report = (state: 'ready'|'completed', {actor,operationId,acp}: CodexBinding) =>
    ({state,threadId,actor,operationId,acpSessionId:acp!.sessionId});
  const settle = () => withStoppedOwner(config, async () => {
    const {binding,restored} = completed();
    if (binding.state !== 'ready') await writeBinding(config.stateDirectory, restored);
    return report('ready', restored);
  });
  if (originalGrant !== undefined) {
    // Another operator's grant starts ACP here, so no owner may run beside it.
    return withStoppedOwner(config, async () => {
      const {binding,claim} = read();
      if (binding.state === 'recovery_required'
          && binding.configFile === undefined && binding.acp === undefined && binding.workspaceBinding === undefined) {
        await completeIssuedCodexEnrollment(argv[4],originalGrant,claim);
      }
      const {restored} = completed();
      if (binding.state !== 'ready') await writeBinding(config.stateDirectory, restored);
      return report('ready', restored);
    });
  }
  try { completed(); }
  catch (error) {
    const {binding,claim} = read();
    // A ready binding has had its enrollment: it is verified, never enrolled again.
    if (!(error instanceof EnrollmentIncompleteError) || binding.state === 'ready') throw error;
    await enroll(argv, claim).catch(error => {
      if (!retryableEnrollment(error)) throw error;
      throw new Error(`The enrollment did not finish; run the same command again. ${String(error)}`, {cause:error});
    });
  }
  // An owner can start or exit at any time, so both ways stay open until one has settled it.
  for (const deadline = performance.now() + OWNER_SETTLE_MS;;) {
    try { return await settle(); }
    catch (error) { if (!(error instanceof CodexOwnerRunningError)) throw error; }
    const {binding,restored} = completed();
    if (binding.state === 'ready') return report('ready', restored);
    if (performance.now() >= deadline) return {...report('completed', restored),
      next:'The running Codex bridge attaches this conversation when it is open in Codex.'};
    await delay(250);
  }
}

async function withStoppedOwner<T>(config: CodexMcpConfig, action: () => Promise<T>): Promise<T> {
  const listener = createServer(socket=>socket.destroy());
  await claimOwner(listener, config.endpoint.port);
  try {return await action();}
  finally {await new Promise<void>((resolve,reject)=>listener.close(error=>error?reject(error):resolve()));}
}

class CodexOwnerRunningError extends Error {}

async function claimOwner(listener: Server, port: number): Promise<void> {
  try {
    await new Promise<void>((resolve,reject)=>{
      listener.once('error',reject);listener.listen(port,'127.0.0.1',resolve);
    });
  } catch (error) {
    listener.close();
    if ((error as NodeJS.ErrnoException).code === 'EADDRINUSE') {
      throw new CodexOwnerRunningError('The Codex bridge owner is already running; wait for its natural exit before preparing a binding');
    }
    throw error;
  }
}

/** What is wrong with a bridge config that is not a mailbox profile, or
 * undefined for one. The bridge starts nothing from a file this names. */
export function mailboxProfileDefect(file: string, config: {peerInputVersion?: unknown}): string | undefined {
  if (config.peerInputVersion === PEER_INPUT_VERSION) return undefined;
  const found = config.peerInputVersion === undefined ? 'absent' : JSON.stringify(config.peerInputVersion);
  return `Codex bridge config ${file} is not a mailbox profile: "peerInputVersion" must be ${PEER_INPUT_VERSION} and is ${found}.`;
}

/** What an operator checks in `folder`, the state directory of a file that is
 * not a mailbox profile, before the file is replaced: a peer message its
 * bridge accepted and did not present stays there and is read by nothing in
 * this package. */
export function unpresentedPeerMessageCheck(folder: string): string {
  return `Before the file is replaced, look in ${folder} for folders named <thread id>.callback.jsonl.inbox. `
    + 'An entry in one of them that contains "state":"pending" is a peer message that was accepted and has not been presented. '
    + 'This package does not present it; the bridge of the package that ran before does, when that thread is resumed in Codex. '
    + 'So resume that thread first and wait until the entry contains "state":"done". '
    + 'Once the file is replaced nothing presents it.';
}

/** How to replace a file that is not a mailbox profile and keeps its state
 * in `stateDirectory`. Every step depends only on the file, so it holds
 * wherever the file was written. */
function mailboxProfileRecovery(stateDirectory: string): string {
  return `Nothing is started from this file. ${unpresentedPeerMessageCheck(stateDirectory)} `
    + 'To replace the file, close every Codex session and wait until '
    + 'the bridge started from this file has stopped, move the file aside, and write it again with the command that wrote it: '
    + '--init-codex with the same arguments, or "scode a2a setup codex" for a file in its config root. '
    + 'The codex-agents folder beside the file is kept, so every conversation keeps its agent name.';
}

/** A runtime file of valid shape. It is a mailbox profile when its
 * `peerInputVersion` is the marker. */
type CodexRuntimeFile = Omit<CodexMcpConfig, 'peerInputVersion'> & {peerInputVersion?: unknown};

function validateRuntimeShape(config: CodexRuntimeFile): void {
  usesManualInbox(config?.version);
  if (config.mode !== 'codex-autojoin'
      || !path.isAbsolute(config.stateDirectory) || !path.isAbsolute(config.auditLog)
      || !Array.isArray(config.enrollmentArgv) || !config.enrollmentArgv.length
      || config.enrollmentArgv.some(arg => typeof arg !== 'string' || !arg || arg.includes('\0'))
      || !path.isAbsolute(config.enrollmentArgv[0])
      || !Array.isArray(config.peers) || config.peers.some(peer=>typeof peer!=='string'||!peer)
      || (config.peerPolicy!==undefined && !['allowlist','node-namespace'].includes(config.peerPolicy))
      || !Number.isInteger(config.endpoint?.port) || config.endpoint.port < 1024 || config.endpoint.port > 65535
      || !/^[0-9a-f]{64}$/.test(config.endpoint.token)) throw new Error('Invalid Codex autojoin MCP configuration');
  validateCodexConnectionConfig(config.native);
}

function requireMailboxProfile(config: CodexRuntimeFile, file: string): asserts config is CodexMcpConfig {
  const defect = mailboxProfileDefect(file, config);
  if (defect) throw new Error(`${defect} ${mailboxProfileRecovery(config.stateDirectory)}`);
}

/** Read a runtime file and check its shape. The launcher reads the file this
 * way: it starts the ordinary Codex command and uses only `native`. */
function readRuntimeFile(file: string): {config: CodexRuntimeFile; sha256: string} {
  if (!path.isAbsolute(file)) throw new Error('An absolute private Codex MCP config is required');
  const bytes = readFileSync(file);
  const config = JSON.parse(bytes.toString('utf8')) as CodexRuntimeFile;
  validateRuntimeShape(config);
  return {config,sha256:createHash('sha256').update(bytes).digest('hex')};
}

/** Read a runtime file of valid shape that is a mailbox profile. Every entry
 * that serves, observes, installs or changes the bridge reads the file this way. */
function readMailboxProfile(file: string): {config: CodexMcpConfig; sha256: string} {
  const {config,sha256} = readRuntimeFile(file);
  requireMailboxProfile(config,file);
  return {config,sha256};
}

function equal(a: unknown, b: string): boolean {
  return typeof a === 'string' && Buffer.byteLength(a) === Buffer.byteLength(b)
    && timingSafeEqual(Buffer.from(a),Buffer.from(b));
}

class OwnerHandshakeError extends Error {
  constructor(reason: string, readonly transient = false) {
    super(reason + '. ' + OWNER_RECOVERY);
  }
}

/** Exactly one bounded header precedes the standard MCP newline stream. */
function readHeader(socket: Socket): Promise<unknown> {
  return new Promise((resolve,reject) => {
    let buffer = Buffer.alloc(0);
    const cleanup = () => {socket.removeListener('data',data);socket.removeListener('error',error);socket.removeListener('end',end);socket.removeListener('close',end);};
    const error = (error: Error) => {cleanup();reject(error);};
    const end = () => error(new OwnerHandshakeError('Local bridge closed before authentication', true));
    const data = (bytes: Buffer) => {
      buffer = Buffer.concat([buffer,bytes]);
      const newline = buffer.indexOf(10);
      if (buffer.length > 4096 && newline < 0) {error(new Error('Oversized local authentication header'));return;}
      if (newline < 0) return;
      cleanup();socket.pause();
      try {
        if (newline > 4096) throw new Error('Oversized local authentication header');
        const result: unknown = JSON.parse(buffer.subarray(0,newline).toString('utf8'));
        socket.unshift(buffer.subarray(newline+1));resolve(result);
      } catch(e) {reject(e);}
    };
    socket.on('data',data);socket.once('error',error);socket.once('end',end);socket.once('close',end);socket.resume();
  });
}

/** Run the operator's enrollment adapter for one claim and check its answer's shape. */
export async function enroll(argv: string[], claim: CodexAgentClaim): Promise<CodexAgentProfile> {
  const profile = await runEnrollmentCommand(argv, claim, ADAPTER_LIMIT_MS) as CodexAgentProfile;
  if(!profile || Object.keys(profile).some(key=>!['actor','configFile','workspaceBinding'].includes(key))) throw new Error('Invalid enrollment response');
  return profile;
}

/** One per-user owner, elected by an exclusive loopback bind. It owns the native
 * observer and all Agent receivers; stdio clients only forward the MCP stream.
 * Each receiver is admitted by `codexMailboxAdmission`; an embedding operator
 * can supply another provider here, which takes precedence. The same provider
 * gates the selected receiver and its inbox calls. It never comes from a stdio
 * client.
 */
export async function runCodexMcpOwner(file: string, mailbox?: CodexMailboxAdmission, presentation?: CodexMailboxPresentation): Promise<void> {
  if (presentation && !mailbox) throw new Error('Presentation measurement requires a caller-supplied mailbox admission');
  const {config,sha256} = readMailboxProfile(file);
  const manualInbox = usesManualInbox(config.version);
  if (presentation && !manualInbox) throw new Error('Inbox measurement requires a recovery profile');
  const admission = mailbox ?? codexMailboxAdmission();
  const audit = (entry: unknown) => appendFileSync(config.auditLog,JSON.stringify({
    ...entry as object,at:new Date().toISOString(),provenance:'codex-autojoin-owner',pid:process.pid,
  })+'\n',{mode:0o600});
  // Audit failure must prevent opening the shared command endpoint.
  audit({phase:'starting',parentPid:process.ppid});
  const observe = (entry: unknown) => {
    try {audit(entry);} catch { /* Diagnostics cannot prevent runtime cleanup. */ }
  };
  let network: CodexAutojoin | undefined;
  let waitingForProxyExitPid: number | undefined;
  let networkTask: Promise<CodexAutojoin> | undefined;
  let idleTimer: ReturnType<typeof setTimeout> | undefined;
  let stopping: Promise<void> | undefined;
  let lastInventory: string | undefined;
  const sockets = new Set<Socket>();
  // Keep observers and incomplete handshakes in the cleanup set only.
  // An operator polling health must never extend the frontend idle timer.
  const frontends = new Set<Socket>();
  let finish = () => {};
  const finished = new Promise<void>(resolve=>{finish=resolve;});
  const stop = (reason: string) => stopping ??= (async()=>{
    observe({phase:'stopping',reason,agents:network?.status()??[]});
    clearTimeout(idleTimer);
    for(const socket of sockets)socket.destroy();
    // Startup may still own processes. Drain it before releasing the endpoint;
    // an early signal must not let a second inventory owner start alongside it.
    let owner = network;
    if (!owner && networkTask) {
      try { owner = await networkTask; }
      catch (error) {
        if (error instanceof CodexCleanupUnknownError || error instanceof ScodeCleanupUnknownError) throw error;
      }
    }
    await owner?.close();
    await new Promise<void>((resolve,reject)=>listener.close(error=>error?reject(error):resolve()));
    observe({phase:'stopped',reason});
  })().finally(finish);
  const scheduleExit = () => {
    clearTimeout(idleTimer);
    if (stopping) return;
    if(!frontends.size)idleTimer=setTimeout(()=>{
      void (async()=>{
        await network?.refresh();
        if(frontends.size)return;
        if(network?.canRetire)await stop('no_qualified_native_roots');
        else scheduleExit();
      })().catch(()=>scheduleExit());
    },5000);
  };
  const listener = createServer(socket=>{
    if (stopping) { socket.destroy(); return; }
    sockets.add(socket);
    socket.on('error',()=>{});
    socket.once('close', () => {
      sockets.delete(socket);
      if (frontends.delete(socket)) scheduleExit();
    });
    void (async()=>{
      const hello = await timeout(readHeader(socket),3000,'Local MCP authentication') as {
        profile?: {token?: unknown; sha256?: unknown}; registrationId?: unknown; role?: unknown;
        token?: unknown; configSha256?: unknown;
      };
      // Scope credentials to this handshake so legacy owners also reject new
      // connections before they can register an observer as a frontend.
      if (!equal(hello?.profile?.token, config.endpoint.token) || !equal(hello?.profile?.sha256, sha256)) {
        // Older clients can only report EOF. Leave a local diagnostic when
        // the legacy credentials match. Never welcome them or echo secrets.
        if (hello?.profile === undefined && equal(hello?.token, config.endpoint.token)
            && equal(hello?.configSha256, sha256)) {
          observe({phase:'incompatible_client', reason:'legacy_handshake', recovery:OWNER_RECOVERY});
        }
        throw new Error('Local MCP owner configuration/authentication mismatch');
      }
      const registrationId = hello.registrationId;
      if (registrationId !== undefined && !identifier(registrationId)) throw new Error('Invalid MCP registration ID');
      if (stopping || socket.destroyed) { socket.destroy(); return; }
      const { role } = hello;
      if (role !== 'frontend' && !(role === 'observer' && registrationId === undefined)) {
        throw new Error('Invalid MCP connection role');
      }
      const server = new McpServer({name:'nexus-scode',version:'1.0.0',
        ...(registrationId ? { description: 'SCode registration ' + registrationId } : {})});
      if (role === 'observer') {
        // Selected only by the local authenticated handshake. No tool, thread
        // binding or mailbox presentation can turn a frontend into an observer.
        registerBridgeStatus(server, () => ({
          mode: 'codex-autojoin', ownerPid: process.pid, agents: network?.status() ?? [],
          state: waitingForProxyExitPid !== undefined ? 'waiting_for_proxy_exit'
            : !network ? 'connecting' : network.inventoryAvailable ? 'observing' : 'native_unavailable',
          waitingForProxyExitPid, frontendPresence: 'not inferred; ownership follows loaded native roots',
        }));
      } else {
        frontends.add(socket);
        clearTimeout(idleTimer);
        const measurement = presentation?.attach(registrationId, mailbox?.existingBinding?.threadId);
        if (measurement) {
          socket.once('close', measurement.close);
          server.server.registerCapabilities(measurement.capabilities);
        }
        registerScodeMcpTools(server, async extra => {
          if (!network) throw new ScodeA2aError('Native inventory is not ready; no A2A command was submitted', 'not_submitted');
          await network.refresh();
          return {connection:network.connectionFor(extra._meta?.threadId),nativeThreadId:extra._meta?.threadId as string,
            mailbox:network.mailboxFor(extra._meta?.threadId), auditLog:config.auditLog};
        }, manualInbox, measurement?.read);
      }
      socket.write(JSON.stringify({ready:true,registrationId,role})+'\n');
      await server.connect(new StdioServerTransport(socket,socket));
      socket.resume();
    })().catch(()=>socket.destroy());
  });
  await claimOwner(listener, config.endpoint.port);
  let removeShutdown = () => {};
  const onCrash = (error: Error, origin: string) => observe({phase:'owner_crash',origin,error:String(error)});
  try {
    audit({phase:'listening'});
    removeShutdown = registerCommandShutdown(() => stop('command_shutdown'));
    process.on('uncaughtExceptionMonitor',onCrash);
    scheduleExit();
    networkTask = connectCodexAutojoin({native:config.native,stateDirectory:config.stateDirectory,peers:config.peers,
      peerPolicy:config.peerPolicy,mailbox:admission,manualInbox,
      onClosed:()=>{void stop('native_connection_closed').catch(error=>observe({phase:'cleanup_unknown',error:String(error)}));},
      onProxyExitWait:pid=>{waitingForProxyExitPid=pid;},
      onInventory:observation=>{
        const value=JSON.stringify(observation);
        if(value!==lastInventory){observe({phase:'native_inventory',...observation});lastInventory=value;}
      },
      resolveAgent:claim=>enroll(config.enrollmentArgv,claim),
      ...(sdkEnrollment(config.enrollmentArgv)
        ? {completedAgent:(claim: CodexAgentClaim)=>readCompletedCodexEnrollment(config.enrollmentArgv[4],claim)} : {}),
      onError:error=>observe({phase:'attachment_error',error:String(error)})});
    network = await networkTask;
    if(stopping)await network.close();
    await finished;
  } finally {
    let cleanupComplete = false;
    try { await stop('owner_finally'); cleanupComplete = true; }
    finally {
      if (cleanupComplete) removeShutdown();
      process.removeListener('uncaughtExceptionMonitor',onCrash);
    }
  }
}

async function dial(port: number, signal?: AbortSignal): Promise<Socket> {
  return new Promise((resolve,reject)=>{
    const socket=connect({port,host:'127.0.0.1',signal});
    socket.once('connect',()=>{socket.removeListener('error',reject);resolve(socket);});
    socket.once('error',reject);
  });
}

async function connectMcpOwner(config: CodexMcpConfig, sha256: string, file: string, entry: string,
  registrationId?: string, signal?: AbortSignal): Promise<Socket> {
  let socket: Socket;
  try {socket=await dial(config.endpoint.port,signal);}
  catch(error) {
    if((error as NodeJS.ErrnoException).code!=='ECONNREFUSED')throw error;
    signal?.throwIfAborted();
    const end=Date.now()+5000;
    let launchError: unknown;
    if(process.platform==='win32'){
      // A detached Windows child still belongs to its MCP parent's native Job.
      // Only the explicitly registered user task may launch the shared owner.
      try{await startWindowsOwnerTask(file,end);}catch(error){launchError=error;}
    }else{
      const child=spawn(process.execPath,[entry,'--config',file,'--codex-owner'],{
        stdio:'ignore',detached:true,windowsHide:true,shell:false,
      });
      child.on('error',()=>{});child.unref();
    }
    for(;;){
      try {socket=await dial(config.endpoint.port,signal);break;}
      catch(e){
        if((e as NodeJS.ErrnoException).code!=='ECONNREFUSED' || Date.now()>end)throw launchError??e;
        await delay(50, undefined, {signal});
      }
    }
  }
  return authenticateOwner(socket, config, sha256, {role:'frontend', registrationId});
}

async function authenticateOwner(socket: Socket, config: CodexMcpConfig, sha256: string,
  mode: {role: 'frontend'; registrationId?: string} | {role: 'observer'; registrationId?: never}): Promise<Socket> {
  socket.on('error',()=>{});
  try {
    const welcome=readHeader(socket);
    socket.write(JSON.stringify({profile:{token:config.endpoint.token,sha256},...mode})+'\n');
    const reply = await timeout(welcome,3000,'Local MCP owner handshake') as {
      ready?: unknown; registrationId?: unknown; role?: unknown;
    };
    if (reply?.ready !== true || reply.registrationId !== mode.registrationId || reply.role !== mode.role) {
      throw new OwnerHandshakeError('Invalid local MCP owner, connection role or registration');
    }
    return socket;
  } catch (error) {
    socket.destroy();
    if (error instanceof OwnerHandshakeError) throw error;
    const code = (error as NodeJS.ErrnoException)?.code;
    // JSON parse errors can include arbitrary fragments of the remote header.
    throw new OwnerHandshakeError('Local MCP owner handshake failed', code === 'ECONNRESET' || code === 'EPIPE');
  }
}

/** Read the existing owner without entering its election or enrollment path. */
export async function observeCodexOwner(file: string) {
  // Authenticate the observer and choose the recovery command from the
  // same profile snapshot. Never expose the operator's argv to the model.
  const profile = readMailboxProfile(file);
  const status = await queryOwnerStatus(profile);
  return codexOwnerObservation(status, !sdkEnrollment(profile.config.enrollmentArgv) ? undefined : threadId =>
    [process.execPath, path.resolve(process.argv[1]), '--recover-codex-binding', threadId, '--config', path.resolve(file)]);
}

/** Full diagnostics require the local owner profile. Never route via the frontend. */
export async function readCodexOwnerStatus(file: string) {
  return queryOwnerStatus(readMailboxProfile(file));
}

async function queryOwnerStatus({config, sha256}: ReturnType<typeof readMailboxProfile>) {
  const socket = await dial(config.endpoint.port, AbortSignal.timeout(3000));
  const client = new Client({name: 'scode-owner-observer', version: '1'});
  try {
    await authenticateOwner(socket, config, sha256, {role:'observer'});
    const transport = new StdioServerTransport(socket, socket);
    const ready = client.connect(transport);
    socket.resume();
    await timeout(ready, 5000, 'Owner initialization');
    const caps = client.getServerCapabilities();
    if (caps?.tools || !caps?.resources) throw new Error('Expected an observation-only owner connection');
    const status = await readBridgeStatus(client);
    if (status.mode !== 'codex-autojoin' || !Array.isArray(status.agents)
      || typeof status.ownerPid !== 'number' || !Number.isSafeInteger(status.ownerPid) || status.ownerPid <= 0
      || (status.waitingForProxyExitPid !== undefined && typeof status.waitingForProxyExitPid !== 'number')) {
      throw new Error('Owner status unavailable');
    }
    return { ...status, state: status.state, ownerPid: status.ownerPid, waitingForProxyExitPid: status.waitingForProxyExitPid,
      agents: status.agents as ReturnType<CodexAutojoin['status']> };
  } finally {
    socket.destroy();
    await client.close();
  }
}

/** A global Codex MCP entry. Startup performs no inference and never infers a
 * thread from cwd/env. Host tool-call _meta is passed through byte for byte.
 */
export async function runCodexMcp(file: string, entry: string, registrationId?: string): Promise<void> {
  if (registrationId !== undefined && !identifier(registrationId)) throw new Error('Invalid MCP registration ID');
  const {config,sha256} = readMailboxProfile(file);
  const connectOwner = (signal?: AbortSignal) => connectMcpOwner(config, sha256, file, entry, registrationId, signal);
  const first = await connectOwner();
  await relayCodexMcp(first, async signal => {
    // A stopping owner can still hold the port while draining its receivers.
    // Its early EOF precedes the next owner's election.
    const deadline = performance.now() + 5000;
    for (;;) {
      signal.throwIfAborted();
      try { return await connectOwner(signal); }
      catch (error) {
        const code = (error as NodeJS.ErrnoException).code;
        if (performance.now() >= deadline || !(code === 'ECONNRESET' || code === 'EPIPE'
            || (error instanceof OwnerHandshakeError && error.transient))) throw error;
        await delay(100, undefined, {signal});
      }
    }
  });
}
