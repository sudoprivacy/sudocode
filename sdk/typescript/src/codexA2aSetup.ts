import { execFile } from 'node:child_process';
import { accessSync, constants, existsSync, lstatSync, mkdirSync, readFileSync, readlinkSync, realpathSync, statSync, writeFileSync } from 'node:fs';
import * as net from 'node:net';
import * as os from 'node:os';
import * as path from 'node:path';
import { promisify } from 'node:util';
import { atomicWrite, attachment, attachmentEnvironment, findWindowsCommand, journalLine, notAttached, prepareSharedSetup, recordAttachment,
  samePath, setupConfigRoot, setupFailure, SetupStop, shellWord, splitShellWords, windowsCommandArgv, windowsCommandStop,
  type SetupOptions, type SetupResult, type SetupStep } from './a2aSetup';
import { readBindings } from './codexBindings';
import { codexMcpInstallationCommands, mailboxProfileDefect, observeCodexOwner, prepareCodexMcp, unpresentedPeerMessageCheck,
  type CodexMcpConfig } from './codexMcp';
import { installCodexNotice } from './codexNotice';
import { checkCodexNative } from './codexSetup';
import { prepareWindowsOwnerTask, registerWindowsOwnerTask, systemExecutable, windowsOwnerAction, windowsOwnerTaskName,
  windowsOwnerTaskStanding } from './windowsCodexOwner';

const execute = promisify(execFile);
const SERVER = 'nexus_scode';
const TOOLS = ['scode_inbox', 'scode_send', 'scode_agent_list', 'scode_status'] as const;
const DEFAULT_PORT = 23262;

export interface CodexSetupOptions extends SetupOptions {
  codexCommand?: string;
  /** Test seam and advanced use: the native `codex` command as a full argv. */
  codexArgv?: string[];
  /** Loopback port of the per-user bridge owner (default 23262). */
  port?: number;
  /** Install a launcher at this `codex` path, for users who start Codex with `-c approvals_reviewer=user`. */
  commandEntry?: string;
  /** Let Codex call the bridge's four tools without asking. */
  approveTools?: boolean;
}

type Standing = 'absent' | 'current' | 'ours_other_sdk' | 'foreign';

/** The bridge config setup keeps for Codex under its config root. */
export function codexBridgeConfig(root: string): string {
  return path.join(root, 'codex', 'runtime.json');
}

function smallText(file: string): string | undefined {
  try {
    const metadata = statSync(file);
    if (!metadata.isFile() || metadata.size > 65536) return undefined;
    const bytes = readFileSync(file);
    return bytes.includes(0) ? undefined : bytes.toString('utf8');
  } catch { return undefined; }
}

/** `[node, entry, --launch-codex, --config, file, --]` when `file` is a launcher this package writes. */
function launcherWords(file: string): string[] | undefined {
  const line = smallText(file)?.split('\n').find(candidate => candidate.startsWith('exec '));
  if (!line) return undefined;
  const words = splitShellWords(line.slice(5));
  return words.length >= 6 && words[2] === '--launch-codex' && words[3] === '--config' && words[5] === '--' ? words : undefined;
}

function launcherScript(entry: string, configFile: string): string {
  return '#!/bin/sh\nexec ' + [process.execPath, entry, '--launch-codex', '--config', configFile, '--'].map(shellWord).join(' ') + ' "$@"\n';
}

/** The native Codex command behind `candidate`, as an argv no launcher of ours is part of. */
function nativeArgv(candidate: string): string[] {
  const real = realpathSync.native(candidate);
  return /\.[cm]?js$/.test(real) ? [process.execPath, real] : [real];
}

/** The first native `codex` on PATH, and the first launcher of ours that shadows it.
 * On Windows the first codex on PATH decides: a later one is never used in
 * its place, so `unreadable` names a script whose program cannot be read. */
function findCodex(environment: NodeJS.ProcessEnv): { argv?: string[]; launcher?: string; unreadable?: string } {
  if (process.platform === 'win32') {
    const file = findWindowsCommand('codex', environment.PATH ?? environment.Path ?? '');
    const argv = file === undefined ? undefined : windowsCommandArgv(file);
    return argv ? { argv } : file === undefined ? {} : { unreadable: file };
  }
  let launcher: string | undefined;
  for (const directory of (environment.PATH ?? environment.Path ?? '').split(path.delimiter)) {
    if (!directory || !path.isAbsolute(directory)) continue;
    const candidate = path.join(directory, 'codex');
    try { if (!statSync(candidate).isFile()) continue; accessSync(candidate, constants.X_OK); } catch { continue; }
    if (launcherWords(candidate)) { launcher ??= candidate; continue; }
    return { argv: nativeArgv(candidate), launcher };
  }
  return { launcher };
}

function portInUse(port: number): Promise<boolean> {
  return new Promise(resolve => {
    const socket = net.createConnection({ host: '127.0.0.1', port });
    const done = (used: boolean) => { socket.destroy(); resolve(used); };
    socket.setTimeout(1000, () => done(false));
    socket.once('connect', () => done(true));
    socket.once('error', () => done(false));
  });
}

/** Windows starts the bridge's owner through a per-user scheduled task: a
 * process that Codex starts cannot outlive Codex there. How the task Windows
 * holds for this config stands against this package. */
async function ownerTaskStanding(configFile: string, entry: string): Promise<Standing> {
  if (!existsSync(configFile)) return 'absent';
  const standing = await windowsOwnerTaskStanding(windowsOwnerTaskName(configFile), windowsOwnerAction(configFile, entry));
  return standing === 'other' ? 'ours_other_sdk' : standing;
}

/** Whether two command lines are the same, word by word; a path may differ the way `samePath` allows. */
function sameWords(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((word, index) => word === b[index]
    || (path.isAbsolute(word) && path.isAbsolute(b[index]) && samePath(word, b[index])));
}

/** Why a move has to wait: what the running bridge of the other package still
 * serves, asked of that bridge itself. Nothing is stopped here. */
async function bridgeInUse(configFile: string, stateDirectory: string, serverRunning: boolean, callerArgv: string[]): Promise<SetupStop> {
  const resume = 'Then run this command again, and resume the conversations afterwards. They keep their agent names.';
  let owner: Awaited<ReturnType<typeof observeCodexOwner>> | undefined;
  try { owner = await observeCodexOwner(configFile); } catch { /* It does not answer; say so. */ }
  if (!owner) {
    return new SetupStop('refused', 'Codex sessions are still open on the old bridge', [
      'The bridge that serves the open Codex sessions is still running, and it cannot be replaced while any session uses it.',
      'Close every Codex session. Wait about two minutes: Codex unloads the conversations and the bridge stops by itself.',
      resume,
      'The running bridge did not answer a status request, so the conversations that are still loaded cannot be named here.'],
    [{ why: 'Run again once every Codex session is closed', argv: callerArgv }]);
  }
  const again: SetupStep = { why: 'Run again once the old bridge has stopped', argv: callerArgv };
  if (!serverRunning) {
    // Windows has no signal the owner could end itself on, and ending its scheduled task can leave it running:
    // that ends the console host it was started under. So the command names the owner, with what it started.
    const windows = process.platform === 'win32';
    // Rows the bridge still holds are its last reading of a server that is gone.
    return new SetupStop('refused', 'The old bridge is still running without Codex\'s background server', [
      'The old bridge is still running, but Codex\'s background server is not. Without that server no conversation is loaded, and the bridge cannot confirm this by itself, so it keeps waiting.',
      owner.ownerPid === null ? 'Close every Codex session that is still open, then end the bridge process.'
        : windows ? 'Close every Codex session that is still open. Then stop the bridge with the first command under "next": Windows ends it together with the processes it started. If it reports that one of them could not be ended, that one had already ended by itself.'
          : 'Close every Codex session that is still open. Then stop the bridge with the first command under "next"; it ends cleanly.',
      resume],
    [...(owner.ownerPid === null ? [] : [{ why: `Stop the old bridge (process ${owner.ownerPid})`,
      argv: windows ? [systemExecutable('taskkill.exe'), '/PID', String(owner.ownerPid), '/T', '/F'] : ['kill', '-TERM', String(owner.ownerPid)] }]), again]);
  }
  if (!owner.agents.length) {
    return new SetupStop('refused', 'A Codex session is still open on the old bridge', [
      'The old bridge is still running, but no conversation is loaded in it. That happens while a Codex session is open without a conversation of its own.',
      'Close every Codex session. The bridge then stops by itself within a few seconds.',
      resume], [again]);
  }
  let bindings: ReturnType<typeof readBindings> | undefined;
  try { bindings = readBindings(stateDirectory); } catch { /* The names alone still help. */ }
  const loaded = owner.agents.map(agent => `${agent.actor || 'a conversation without an agent name yet'} (${bindings?.get(agent.threadId)?.workspace ?? 'folder unknown'})`);
  const one = loaded.length === 1;
  return new SetupStop('refused', `Codex still has ${one ? 'a conversation' : `${loaded.length} conversations`} loaded on the old bridge`, [
    `The old bridge is still running because Codex has ${one ? 'a conversation' : `${loaded.length} conversations`} loaded, and it cannot be replaced before ${one ? 'that one is' : 'they are'} unloaded.`,
    `Still loaded: ${loaded.join('; ')}.`,
    'A conversation stays loaded while a Codex session has it open, and after that until its running turn ends. Close those sessions, and let the turns finish or interrupt them.',
    'About two minutes later Codex unloads the conversations and the bridge stops by itself.',
    resume], [again]);
}

/** The tools of ours that Codex's config already lets it call without asking. */
function approvedTools(text: string): Set<string> {
  const approved = new Set<string>();
  let tool: string | undefined;
  for (const line of text.split(/\r?\n/)) {
    const header = /^\s*\[([^\]]+)\]\s*$/.exec(line);
    if (header) { tool = /^mcp_servers\.nexus_scode\.tools\.([A-Za-z0-9_]+)$/.exec(header[1].trim())?.[1]; continue; }
    if (tool && /^\s*approval_mode\s*=\s*"approve"\s*$/.test(line)) approved.add(tool);
  }
  return approved;
}

/** One command that attaches Codex to the agent network: grant and operator
 * record if absent, the bridge config, Codex's background server, the global
 * MCP entry and, when asked, a launcher and tool approvals. Each is read back.
 * Safe to run again at any time. */
export async function setupCodex(options: CodexSetupOptions): Promise<SetupResult> {
  const changed: string[] = [];
  let journal: string | undefined;
  try {
    const environment = attachmentEnvironment(options, 'codex', 'CODEX_HOME');
    const callerArgv = options.callerArgv ?? [process.execPath, options.entry, '--setup-codex'];
    if (!path.isAbsolute(options.entry) || !existsSync(options.entry)) throw new Error('The bridge entry must be an existing absolute path');
    if (process.platform === 'win32' && options.commandEntry !== undefined) {
      throw new SetupStop('refused', '--command-entry is not available on Windows yet', [
        'This command does not write a codex launcher on Windows.',
        'A launcher only matters if you start Codex with "-c approvals_reviewer=user": with that option Codex runs a private server the bridge cannot see. Start Codex without it.',
        'Run this command again without --command-entry.']);
    }
    const root = setupConfigRoot(options);
    journal = path.join(root, 'setup.jsonl');
    const codexDirectory = path.join(root, 'codex');
    const configFile = codexBridgeConfig(root);
    const existing = existsSync(configFile) ? JSON.parse(readFileSync(configFile, 'utf8')) as CodexMcpConfig : undefined;
    const node = process.execPath;
    const run = async (argv: string[], record = true): Promise<{ stdout: string; stderr: string }> => {
      if (record) journalLine(journal!, { frontend: 'codex', step: 'codex-cli', argv });
      return execute(argv[0], argv.slice(1), { env: environment, encoding: 'utf8', timeout: 60000, windowsHide: true, maxBuffer: 1 << 20 });
    };

    // The native command, never a launcher of ours: the launcher runs it.
    const found = findCodex(environment);
    let codex = options.codexArgv;
    if (codex === undefined && options.codexCommand !== undefined && path.isAbsolute(options.codexCommand)
        && existsSync(options.codexCommand) && !launcherWords(options.codexCommand)) {
      codex = process.platform === 'win32' ? windowsCommandArgv(options.codexCommand) : nativeArgv(options.codexCommand);
    }
    codex ??= found.argv;
    // An update may run from a shell without codex on PATH: the attachment names the command it uses.
    if (codex === undefined && options.update && existing?.native?.codexArgv?.length && existsSync(existing.native.codexArgv[0])) {
      codex = existing.native.codexArgv;
    }
    if ((!codex || !codex.length || !path.isAbsolute(codex[0])) && process.platform === 'win32') {
      throw windowsCommandStop('codex', '--codex-command', options.codexCommand ?? found.unreadable, options.codexCommand !== undefined, callerArgv,
        { install: 'Install Codex and sign in once', real: 'codex.exe, or the codex.js inside the installed @openai/codex package' });
    }
    if (!codex || !codex.length || !path.isAbsolute(codex[0])) {
      throw new SetupStop('needs_input', 'The codex command was not found', [
        'The Codex command-line program "codex" was not found on PATH.',
        'Install Codex and sign in once, or pass the absolute path of its real executable (not a launcher) with --codex-command.'],
      [{ why: 'Run again naming the codex executable', argv: [...callerArgv, '--codex-command', '/ABSOLUTE/PATH/codex'] }]);
    }
    const codexHome = environment.CODEX_HOME || path.join(os.homedir(), '.codex');
    const hint = (): string[] => attachment(setupConfigRoot(options), 'codex') === undefined
      ? ['If Codex was attached with CODEX_HOME set, run this command with the same variable.'] : [];
    if (options.update && path.isAbsolute(codexHome) && !existsSync(codexHome)) {
      return notAttached('codex', [`Codex's settings folder ${codexHome} does not exist, so there is nothing to move.`, ...hint(),
        'To attach Codex, run the setup command for it.']);
    }
    if (!path.isAbsolute(codexHome) || !existsSync(codexHome) || !statSync(codexHome).isDirectory()) {
      throw new SetupStop('needs_input', 'Codex has not been used on this machine yet', [
        `Codex keeps its settings in ${codexHome}, which does not exist.`,
        'Start Codex once and sign in, then run this command again.'],
      [{ why: 'Then run setup again', argv: callerArgv }]);
    }
    const codexConfig = path.join(codexHome, 'config.toml');
    // Codex starts an MCP server without CODEX_HOME, so the bridge would read
    // the default home. A home selected through CODEX_HOME is therefore carried
    // in the registration itself.
    const pinnedHome = environment.CODEX_HOME ? path.resolve(codexHome) : undefined;
    const bridgeEnvironment: NodeJS.ProcessEnv = { ...(pinnedHome ? { CODEX_HOME: pinnedHome } : {}) };
    for (const name of ['PATH', 'Path', 'HOME', 'USERPROFILE', 'SystemRoot', 'TMPDIR', 'TEMP', 'TMP']) {
      if (environment[name] !== undefined) bridgeEnvironment[name] = environment[name];
    }
    if (process.platform === 'win32') {
      // What a Windows program expects to find, whatever case its name was stored in.
      const basics = new Set(['PATH', 'SYSTEMROOT', 'SYSTEMDRIVE', 'WINDIR', 'COMSPEC', 'PATHEXT', 'USERPROFILE', 'USERNAME', 'USERDOMAIN',
        'HOMEDRIVE', 'HOMEPATH', 'APPDATA', 'LOCALAPPDATA', 'PROGRAMDATA', 'TEMP', 'TMP']);
      for (const [name, value] of Object.entries(environment)) {
        if (value !== undefined && basics.has(name.toUpperCase()) && !Object.keys(bridgeEnvironment).some(kept => kept.toUpperCase() === name.toUpperCase())) {
          bridgeEnvironment[name] = value;
        }
      }
    }
    // Task Scheduler starts the owner without this session's environment. A home
    // selected through CODEX_HOME is therefore kept in the bridge config for it,
    // with the same variables this command checks the bridge's reach with.
    const ownerEnvironment = process.platform === 'win32' && pinnedHome
      ? Object.fromEntries(Object.entries(bridgeEnvironment).filter((pair): pair is [string, string] => typeof pair[1] === 'string')) : undefined;

    // Look before writing anything: an attachment this command did not make is never edited.
    const registration = async (): Promise<Standing> => {
      let text: string;
      try { text = (await run([...codex!, 'mcp', 'get', SERVER, '--json'], false)).stdout; } catch (error) {
        const failed = error as { code?: unknown; stderr?: unknown };
        if (failed.code === 1 && /No MCP server named ['"]nexus_scode['"] found/.test(String(failed.stderr))) return 'absent';
        throw new Error(`Could not read Codex's MCP registration: ${String(failed.stderr || error).trim()}`, { cause: error });
      }
      const entry = JSON.parse(text) as { enabled?: unknown; transport?: { type?: unknown; command?: unknown; args?: unknown; env?: unknown; cwd?: unknown } };
      const transport = entry.transport;
      const args = Array.isArray(transport?.args) ? transport.args as unknown[] : [];
      if (transport?.type !== 'stdio' || args.length !== 4 || args[1] !== '--codex' || args[2] !== '--config'
          || typeof args[3] !== 'string' || !samePath(args[3], configFile)) return 'foreign';
      const carried = JSON.stringify(transport.env ?? {}) === JSON.stringify(pinnedHome ? { CODEX_HOME: pinnedHome } : {});
      return typeof transport.command === 'string' && samePath(transport.command, node) && typeof args[0] === 'string' && samePath(args[0], options.entry)
        && carried && transport.cwd == null && entry.enabled !== false ? 'current' : 'ours_other_sdk';
    };
    const launcherStanding = (file: string | undefined): Standing => {
      const words = file ? launcherWords(file) : undefined;
      if (!words) return 'absent';
      if (words[4] !== configFile) return 'foreign';
      return words[0] === node && words[1] === options.entry ? 'current' : 'ours_other_sdk';
    };
    const registered = await registration();
    if (options.update && (registered === 'absent' || registered === 'foreign')) {
      return notAttached('codex', registered === 'absent' ? [
        `Codex has no "${SERVER}" entry in ${codexConfig}, so there is nothing to move.`, ...hint(),
        'To attach Codex, run the setup command for it.'] : [
        `The "${SERVER}" entry in ${codexConfig} was not made by this command, so it was left as it is.`]);
    }
    const launcher = options.commandEntry ?? found.launcher;
    const launched = launcherStanding(launcher);
    if (registered === 'foreign' || launched === 'foreign') {
      throw new SetupStop('refused', 'Codex already has a different A2A attachment', [
        'Codex is already attached to the agent network by something this command did not install'
          + (registered === 'foreign' ? `: the "${SERVER}" entry in ${codexConfig}` : '')
          + (launched === 'foreign' ? `; the codex launcher at ${launcher}` : '') + '.',
        'This command never edits another attachment. To replace it, do these things in order, then run this command again:',
        '1. Close every Codex session and wait about two minutes, until the old bridge has stopped by itself.',
        '2. Remove the old entry with the first command under "next".',
        ...(launched === 'foreign' ? [`3. Put the original codex command back at ${launcher}, or delete that file if another codex is on PATH.`] : []),
        'Agents enrolled through the old attachment do not carry over: each conversation enrolls a new name the first time it starts.'],
      [{ why: 'Remove the old registration', argv: [...codex, 'mcp', 'remove', SERVER] }, { why: 'Then run setup again', argv: callerArgv }]);
    }

    // The bridge's owner serves every open session. Nothing of it is replaced while it runs.
    if (existing && (existing.mode !== 'codex-autojoin' || !samePath(existing.stateDirectory, path.join(codexDirectory, 'codex-agents')))) {
      throw new SetupStop('refused', 'The Codex bridge config in the config root is not one this command wrote', [
        `${configFile} exists but does not keep its state under ${codexDirectory}.`,
        'Move that file aside, or choose another folder with --config-root, then run again.']);
    }
    // The bridge starts nothing from a config that is not a mailbox profile, and this command rewrites none.
    const defect = existing && mailboxProfileDefect(configFile, existing);
    if (existing && defect) {
      // Step 2 below is finished once the bridge started from this file has stopped. Its port shows whether it has.
      const filePort = existing.endpoint?.port;
      const held = Number.isInteger(filePort) && filePort >= 1024 && filePort <= 65535 ? await portInUse(filePort) : undefined;
      throw new SetupStop('refused', 'The Codex bridge config in the config root is not a mailbox profile', [
        defect,
        'The bridge delivers peer messages through the mailbox only and starts nothing from this file. This command does not rewrite it.',
        'To write a current profile, do these things in order:',
        `1. ${unpresentedPeerMessageCheck(existing.stateDirectory)}`,
        '2. Close every Codex session and wait about two minutes, until a bridge that was started from this file has stopped by itself.',
        ...(held === undefined ? [] : [held
          ? `Port ${filePort} of this file is in use now: a bridge started from this file is still running, so step 2 is not finished.`
          : `Port ${filePort} of this file is free now: no bridge started from this file is running, so step 2 is finished.`]),
        `3. Move ${configFile} aside.`,
        '4. Run "scode a2a setup codex". Every conversation keeps its agent name.']);
    }
    if (existing && options.port !== undefined && options.port !== existing.endpoint.port) {
      throw new SetupStop('refused', '--port differs from the existing bridge config', [
        `${configFile} already uses port ${existing.endpoint.port}; this command does not rewrite it.`, 'Omit --port to keep it.']);
    }
    const port = existing?.endpoint.port ?? options.port ?? DEFAULT_PORT;
    if (!Number.isInteger(port) || port < 1024 || port > 65535) {
      throw new SetupStop('needs_input', '--port must be a number from 1024 to 65535', []);
    }
    const moving = registered === 'ours_other_sdk' || launched === 'ours_other_sdk';
    const task: Standing = process.platform === 'win32' ? await ownerTaskStanding(configFile, options.entry) : 'current';
    if (options.update && !moving && task === 'current') {
      return { ok: true, frontend: 'codex', state: 'already_installed', changed,
        verified: [`the "${SERVER}" MCP entry, read back through codex mcp get`], notVerified: [],
        instructions: ['Codex is already attached through this SDK; nothing was changed.'], next: [], journal };
    }
    // Codex's own background server is what the bridge reads the open conversations from.
    const serverSocket = async (env: NodeJS.ProcessEnv): Promise<string | undefined> => {
      try {
        const report = JSON.parse((await execute(codex![0], [...codex!.slice(1), 'app-server', 'daemon', 'version'],
          { env, encoding: 'utf8', timeout: 60000, windowsHide: true })).stdout) as { status?: unknown; socketPath?: unknown };
        return report.status === 'running' && typeof report.socketPath === 'string' ? report.socketPath : undefined;
      } catch { return undefined; }
    };
    // The port is checked before a move, before a first registration, and whenever the bridge config
    // is about to be created: a created file carries a new token, which a bridge already on that port does not accept.
    if ((moving || registered === 'absent' || !existing) && await portInUse(port)) {
      if (moving && existing) {
        throw await bridgeInUse(configFile, existing.stateDirectory, await serverSocket(environment) !== undefined, callerArgv);
      }
      if (!moving && registered === 'current') {
        // Codex already starts the bridge from this path and the file is absent:
        // a bridge started from a file that was moved aside may be what holds the port.
        throw new SetupStop('refused', `Port ${port} on this machine is in use and the bridge config is absent`, [
          `${configFile} does not exist, so this command would create it with a new token, and port ${port} is in use.`,
          'If a bridge started from a file that was moved aside is still running, it holds the port until it stops. '
            + 'Close every Codex session and wait about two minutes: the bridge stops by itself. Then run this command again.',
          'If another program holds the port, pass another port with --port.'],
        [{ why: 'Run again once the port is free', argv: callerArgv }]);
      }
      throw new SetupStop('needs_input', `Port ${port} on this machine is already in use`, [
        `The bridge needs a free local port and ${port} is taken by another program.`, 'Pass another port with --port.'],
      [{ why: 'Run again with a free port', argv: [...callerArgv, '--port', String(port + 1)] }]);
    }
    if (options.commandEntry !== undefined) {
      const target = options.commandEntry;
      let there: ReturnType<typeof lstatSync> | undefined;
      try { there = lstatSync(target); } catch { /* Absent. */ }
      if (!path.isAbsolute(target) || path.basename(target) !== 'codex' || !existsSync(path.dirname(target))
          || codex.some(arg => path.isAbsolute(arg) && path.resolve(arg) === path.resolve(target))
          || (there && !there.isSymbolicLink() && smallText(target) === undefined)) {
        throw new SetupStop('needs_input', '--command-entry must be a replaceable "codex" path', [
          '--command-entry names where the launcher is written. It must be an absolute path ending in "codex", in an existing folder that comes before the real codex on PATH.',
          'It may be absent, a symbolic link or a small script. A real program is never replaced.']);
      }
    }

    const shared = await prepareSharedSetup(options, 'codex');
    changed.push(...shared.changed);

    // The owner's environment is written once per home, so a PATH that differs between two shells is not a change.
    const keptEnvironment = process.platform !== 'win32' ? existing?.native.env
      : existing?.native.env?.CODEX_HOME !== undefined && pinnedHome && samePath(existing.native.env.CODEX_HOME, pinnedHome)
        ? existing.native.env : ownerEnvironment;
    // The bridge config. Its folder keeps every conversation's identity, so it is never recreated.
    if (!existing) {
      journalLine(journal, { frontend: 'codex', step: 'config', file: configFile });
      prepareCodexMcp(configFile, ownerEnvironment ? { codexArgv: codex, env: ownerEnvironment } : codex, shared.enrollmentArgv, [],
        options.entry, port, 'node-namespace');
      changed.push(`created bridge config ${configFile}`);
    } else if (!sameWords(existing.native.codexArgv, codex) || !sameWords(existing.enrollmentArgv, shared.enrollmentArgv)
        || JSON.stringify(existing.native.env) !== JSON.stringify(keptEnvironment)) {
      journalLine(journal, { frontend: 'codex', step: 'config', file: configFile, replaced: true });
      atomicWrite(configFile, JSON.stringify({ ...existing, native: { ...existing.native, codexArgv: codex, env: keptEnvironment },
        enrollmentArgv: shared.enrollmentArgv }, null, 2) + '\n', 0o600);
      changed.push(`updated bridge config ${configFile}`);
    }
    const commands = codexMcpInstallationCommands(configFile, options.entry);

    let socket = await serverSocket(environment);
    if (socket === undefined) {
      try { await run(commands.nativePreparationArgv); } catch (error) {
        // Codex's own rule on Windows: every session shares this server, so it must not hold administrator rights.
        if (!/non-elevated terminal/i.test(String((error as { stderr?: unknown }).stderr))) throw error;
        throw new SetupStop('refused', 'Codex does not start its background server from an administrator terminal', [
          'This terminal runs as administrator. Codex refuses to start its background server from one, because every Codex session shares that server and it must not hold administrator rights.',
          'Run this command again from a terminal that was not started as administrator. A remote shell (SSH) into an administrator account always runs as administrator.',
          'Or start the server from such a terminal with the first command under "next". Once it runs, this command no longer has to start it, and works from this terminal too.',
          'Nothing was registered with Codex. What is listed under "changed" is kept and used by the next run.'],
        [{ why: 'In a terminal that was not started as administrator: start Codex\'s background server', argv: commands.nativePreparationArgv },
          { why: 'Then run setup again', argv: callerArgv }]);
      }
      socket = await serverSocket(environment);
      if (socket === undefined) throw new Error('Codex reported that its background server did not start ("codex app-server daemon version" is not "running")');
      changed.push('started Codex\'s background server (codex app-server daemon start)');
    }
    // The same installation as every other call here, also when an update follows the record.
    await checkCodexNative(configFile, options.entry, environment === process.env ? undefined : environment);
    // The bridge must read the same server this command just checked. If it
    // reached another one, it would enroll agents for that server's sessions.
    const reached = await serverSocket(bridgeEnvironment);
    if (reached !== socket) {
      throw new SetupStop('refused', 'The bridge would not reach the Codex server this command set up', [
        `This command uses the Codex server at ${socket}. Started by Codex, the bridge would use ${reached ?? 'no running server'}.`,
        'Nothing was registered with Codex, so no session can attach to the wrong server.',
        'This happens when Codex is selected in a way the bridge cannot follow. Start Codex with its default home, or set CODEX_HOME to the home it uses, then run this command again.']);
    }

    // Windows: the scheduled task that starts the owner, in place before any session can ask for it.
    const taskName = process.platform === 'win32' ? windowsOwnerTaskName(configFile) : undefined;
    if (taskName !== undefined && task !== 'current') {
      const prepared = prepareWindowsOwnerTask(configFile, options.entry, true);
      journalLine(journal, { frontend: 'codex', step: 'owner-task', task: taskName, file: prepared.taskFile, replaced: task !== 'absent' });
      try { await registerWindowsOwnerTask(prepared); } catch (error) {
        const failed = error as { stderr?: unknown; message?: unknown };
        throw new Error(`Windows did not register the bridge's scheduled task ${taskName}: ${String(failed.stderr || failed.message).trim()}`, { cause: error });
      }
      if (await ownerTaskStanding(configFile, options.entry) !== 'current') {
        throw new Error(`The scheduled task ${taskName} read back from Windows is not the one this command registers`);
      }
      changed.push(`${task === 'absent' ? 'registered' : 'moved'} the bridge's scheduled task ${taskName}`);
    }

    // The global MCP entry. `codex mcp add` replaces an entry and drops its tool approvals, so those are kept by hand.
    const tomlBefore = existsSync(codexConfig) ? readFileSync(codexConfig, 'utf8') : '';
    const kept = approvedTools(tomlBefore);
    if (registered !== 'current') {
      await run([...codex, 'mcp', 'add', SERVER, ...(pinnedHome ? ['--env', 'CODEX_HOME=' + pinnedHome] : []),
        '--', node, options.entry, '--codex', '--config', configFile]);
      if (await registration() !== 'current') throw new Error(`The "${SERVER}" entry read back from Codex is not the one this command registers`);
      changed.push(`${registered === 'absent' ? 'registered' : 'moved'} the "${SERVER}" MCP entry in ${codexConfig}`);
    }
    const wanted = new Set<string>([...kept].filter(tool => (TOOLS as readonly string[]).includes(tool)));
    if (options.approveTools) for (const tool of TOOLS) wanted.add(tool);
    const toml = existsSync(codexConfig) ? readFileSync(codexConfig, 'utf8') : '';
    const missing = [...wanted].filter(tool => !new RegExp(`^\\s*\\[mcp_servers\\.nexus_scode\\.tools\\.${tool}\\]\\s*$`, 'm').test(toml)).sort();
    if (missing.length) {
      const backups = path.join(codexDirectory, 'backups');
      mkdirSync(backups, { recursive: true, mode: 0o700 });
      const backup = path.join(backups, `config-${new Date().toISOString().replace(/[:.]/g, '')}.toml`);
      writeFileSync(backup, tomlBefore, { flag: 'wx', mode: 0o600 });
      journalLine(journal, { frontend: 'codex', step: 'approvals', file: codexConfig, tools: missing, backup });
      atomicWrite(codexConfig, toml + (toml === '' || toml.endsWith('\n') ? '' : '\n')
        + missing.map(tool => `\n[mcp_servers.nexus_scode.tools.${tool}]\napproval_mode = "approve"\n`).join(''),
      existsSync(codexConfig) ? lstatSync(codexConfig).mode & 0o777 : 0o600);
      if (await registration() !== 'current') throw new Error(`Codex no longer reads its "${SERVER}" entry after the tool approvals were written; restore ${backup}`);
      const newly = missing.filter(tool => !kept.has(tool));
      if (newly.length) changed.push(`allowed Codex to call ${newly.join(', ')} without asking, in ${codexConfig} (previous copy: ${backup})`);
    }
    const approved = approvedTools(existsSync(codexConfig) ? readFileSync(codexConfig, 'utf8') : '');
    const unapproved = TOOLS.filter(tool => !approved.has(tool));

    // The launcher: only one of ours is moved, and a new one is written only where the caller named it.
    if (launcher !== undefined && launched !== 'current' && (launched === 'ours_other_sdk' || options.commandEntry !== undefined)) {
      let previous: string | null = null;
      try { previous = lstatSync(launcher).isSymbolicLink() ? 'symlink to ' + readlinkSync(launcher) : readFileSync(launcher, 'utf8'); } catch { /* Absent. */ }
      journalLine(journal, { frontend: 'codex', step: 'launcher', file: launcher, previous });
      atomicWrite(launcher, launcherScript(options.entry, configFile), 0o755);
      if (launcherStanding(launcher) !== 'current') throw new Error(`The launcher read back from ${launcher} is not the one this command writes`);
      changed.push(`${launched === 'ours_other_sdk' ? 'moved' : 'installed'} the codex launcher at ${launcher}`
        + (previous !== null && launched !== 'ours_other_sdk' ? ' (what was there is recorded in the journal)' : ''));
    }
    const hasLauncher = launcherStanding(launcher) === 'current';

    // Windows has no hook yet: only the POSIX script is tested.
    const notice = process.platform === 'win32' ? undefined : installCodexNotice({ node, entry: options.entry, configFile,
      stateDirectory: path.join(codexDirectory, 'codex-agents'), codexHome, update: !!options.update });
    if (notice?.changed.length) journalLine(journal, { frontend: 'codex', step: 'notice', changed: notice.changed });
    changed.push(...notice?.changed ?? []);

    // Which installation this is, for a later update run from another shell. The bridge config keeps the codex command.
    recordAttachment(root, 'codex', { home: pinnedHome ?? null });
    const state = !changed.length ? 'already_installed' : moving ? 'moved_to_this_sdk' : 'installed';
    journalLine(journal, { frontend: 'codex', step: 'done', state, entry: options.entry, home: pinnedHome ?? null });
    const next: SetupStep[] = [];
    const instructions: string[] = state === 'already_installed' ? ['Codex is already attached through this SDK; nothing was changed.']
      : state === 'moved_to_this_sdk' ? ['Start or resume your Codex conversations. They use this bridge now and keep their agent names.']
        : ['Close every Codex session that is open now, then start or resume them. A session opened before this setup does not have the bridge\'s tools.'];
    // An update moved an attachment that was already in use: only what changes for its sessions is worth
    // saying, and it has no flags to grant approvals or install a launcher.
    if (!options.update) instructions.push(
      'In a Codex session, call the tool scode_agent_list. A list of agents means the session has joined. An answer of "not_submitted" names what is still missing, and the bridge keeps retrying by itself.',
      'Other agents then see the session in their agent list as "Codex · <machine> · <folder>".');
    if (unapproved.length && !options.update) {
      instructions.push(`Codex asks before it calls ${unapproved.join(', ')}. Until those are allowed, a message cannot wake an idle session: choose "always allow" the first time each is asked, or run the command under "next".`);
      next.push({ why: 'Allow the bridge\'s four tools now, so messages can wake an idle session', argv: [...callerArgv.filter(arg => arg !== '--approve-tools'), '--approve-tools'] });
    }
    if (notice?.hook === 'installed') {
      instructions.push(`Codex asks once to review a new hook, which tells you in the window when a conversation could not join the agent network. Choose "Review hooks" and trust only the one that runs: ${notice.command}. Without that trust Codex skips it and everything else works.`);
    }
    if (notice?.problem) instructions.push(`The window notice for a conversation that could not join was not installed: ${notice.problem}.`);
    if (!hasLauncher && !options.update) {
      instructions.push('If you start Codex with "-c approvals_reviewer=user", Codex runs a private server the bridge cannot see. Start it without that option'
        + (process.platform === 'win32' ? '.' : ', or run this command again with --command-entry PATH to install a launcher that removes it.'));
    }
    if (state !== 'already_installed' && !options.update) instructions.push('Running this same command again is safe and reports the current state.');
    return {
      ok: true, frontend: 'codex', state, changed,
      verified: [...shared.verified, `bridge config ${configFile} (port ${port})`,
        `Codex's background server is running, and the bridge will reach the same one (${socket})`,
        ...(taskName !== undefined ? [`the bridge's scheduled task ${taskName}, read back from Windows`] : []),
        `the "${SERVER}" MCP entry, read back through codex mcp get`,
        ...(hasLauncher ? [`the codex launcher at ${launcher}`] : []),
        ...(approved.size ? [`Codex may call ${[...approved].sort().join(', ')} without asking`] : [])],
      notVerified: ['No Codex session was started and no agent name was issued by this command.'],
      instructions, next, journal,
    };
  } catch (error) {
    if (journal && changed.length) { try { journalLine(journal, { frontend: 'codex', step: 'stopped', error: String(error) }); } catch { /* Report the original error. */ } }
    return setupFailure('codex', error, changed, journal);
  }
}
