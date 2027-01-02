import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawn, spawnSync, type ChildProcess } from 'node:child_process';
import { once } from 'node:events';
import { WebSocketServer } from 'ws';
import { readBindings } from '../src/codexBindings';

const root = path.resolve(__dirname, '../..');
const server = path.join(root, 'dist/server.cjs');
const { splitShellWords, findWindowsCommand, windowsCommandArgv } = require(path.join(root, 'dist/index.cjs')) as typeof import('../src/index');
const windows = process.platform === 'win32';
const system = (name: string): string => path.join(process.env.SystemRoot!, 'System32', name);
const codexArgv = [process.execPath, path.join(root, 'test/fixtures/codex-a2a-setup-cli.mjs')];
const enrollArgv = [process.execPath, path.join(root, 'test/fixtures/nexus-enroll-initialize.mjs')];
const TOOLS = ['scode_agent_list', 'scode_send'];

interface Result {
  ok: boolean; frontend: string; state: string; changed: string[]; verified: string[]; notVerified: string[];
  instructions: string[]; next: Array<{ why: string; argv: string[] }>; changedAnything?: boolean; journal?: string; error?: string;
}

interface Update { ok: boolean; state: string; frontends: Result[]; instructions: string[]; next: Array<{ why: string; argv: string[] }>; error?: string }

interface Home { home: string; codexHome: string; configRoot: string; bin: string; port: number; env: Record<string, string>; toml: string; config: string }

async function freePort(): Promise<number> {
  const listener = net.createServer();
  listener.listen(0, '127.0.0.1');
  await once(listener, 'listening');
  const { port } = listener.address() as net.AddressInfo;
  listener.close();
  await once(listener, 'close');
  return port;
}

async function main(): Promise<void> {
  const [, , group, ...extra] = process.argv;
  if (extra.length || (group !== undefined && group !== 'attachments' && group !== 'owners')) {
    throw new Error('Expected no argument (all cases), attachments, or owners');
  }
  // Node reports a started script by its real path, which is what setup registers.
  const base = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), 'codex-a2a-setup-')));
  // Stands in for Codex's background server behind `codex app-server proxy`.
  const native = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await once(native, 'listening');
  const nativePort = (native.address() as net.AddressInfo).port;
  // Every listener a case opens, so a failed assertion cannot leave the process waiting on one.
  const listeners: net.Server[] = [];
  const occupy = async (port: number): Promise<net.Server> => {
    const listener = net.createServer(socket => socket.destroy());
    listeners.push(listener);
    listener.listen(port, '127.0.0.1');
    await once(listener, 'listening');
    return listener;
  };
  const release = async (listener: net.Server): Promise<void> => { listener.close(); await once(listener, 'close'); };
  // Every process and Codex stand-in a case starts, for the same reason.
  const children: ChildProcess[] = [];
  const servers: WebSocketServer[] = [];
  /** Stands in for a Codex server that has `threads` loaded. The list may change while it runs. */
  const codexServer = async (threads: Array<{ id: string; cwd: string }>): Promise<WebSocketServer> => {
    const fake = new WebSocketServer({ host: '127.0.0.1', port: 0 });
    servers.push(fake);
    await once(fake, 'listening');
    fake.on('connection', socket => socket.on('message', bytes => {
      const call = JSON.parse(bytes.toString()) as { id?: number; method: string; params?: { threadId?: string } };
      if (call.id === undefined) return;
      const thread = threads.find(candidate => candidate.id === call.params?.threadId);
      const result = call.method === 'initialize' ? { userAgent: 'codex-a2a-setup-fixture' }
        : call.method === 'thread/loaded/list' ? { data: threads.map(loaded => loaded.id), nextCursor: null }
          : call.method === 'thread/read' && thread ? { thread: { ...thread, parentThreadId: null, threadSource: 'user', ephemeral: false,
            canAcceptDirectInput: true, status: { type: 'idle' } } } : undefined;
      socket.send(JSON.stringify(result ? { id: call.id, result } : { id: call.id, error: { code: -32601, message: 'not in this fixture' } }));
    }));
    return fake;
  };
  /** A process of the installed package, as Codex would start it, reading the Codex stand-in at `codexPort`. */
  const bridge = (target: Home, mode: '--codex-owner' | '--codex', codexPort: number): ChildProcess => {
    if (windows) standIn(target, codexPort);
    const child = spawn(process.execPath, [server, mode, '--config', target.config],
      { env: { ...target.env, SCODE_SETUP_PROXY_PORT: String(codexPort) }, shell: false, windowsHide: true, stdio: ['pipe', 'ignore', 'ignore'] });
    children.push(child);
    return child;
  };
  const exited = async (child: ChildProcess, what: string): Promise<number | null> => {
    if (child.exitCode !== null || child.signalCode !== null) return child.exitCode;
    const timer = setTimeout(() => child.emit('error', new Error(`${what} did not exit in time`)), 30000);
    try { return ((await once(child, 'exit')) as [number | null])[0]; } finally { clearTimeout(timer); }
  };
  native.on('connection', socket => socket.on('message', bytes => {
    const call = JSON.parse(bytes.toString()) as { id?: number; method: string };
    if (call.method === 'initialize') socket.send(JSON.stringify({ id: call.id, result: { userAgent: 'codex-a2a-setup-fixture' } }));
    else assert.equal(call.method, 'initialized', 'setup must not read threads or submit input');
  }));

  /** A private home. PATH holds only `bin`, so no real codex or launcher on this machine is found. */
  const home = async (name: string, codexHomeExists = true): Promise<Home> => {
    const dir = path.join(base, name);
    const codexHome = path.join(dir, 'codex home');
    const bin = path.join(dir, 'bin');
    fs.mkdirSync(bin, { recursive: true });
    if (codexHomeExists) fs.mkdirSync(codexHome, { recursive: true });
    fs.mkdirSync(path.join(dir, 'node-data', 'agents'), { recursive: true });
    fs.mkdirSync(path.join(dir, '.nexus', 'run'), { recursive: true });
    fs.writeFileSync(path.join(dir, '.nexus', 'run', 'node.json'), JSON.stringify({ version: 1, agents_dir: path.join(dir, 'node-data', 'agents') }));
    const env: Record<string, string> = { HOME: dir, USERPROFILE: dir, CODEX_HOME: codexHome, PATH: bin, SCODE_SETUP_PROXY_PORT: String(nativePort) };
    for (const key of ['SystemRoot', 'TEMP', 'TMP', 'TMPDIR']) if (process.env[key]) env[key] = process.env[key]!;
    const configRoot = path.join(dir, 'a2a root');
    const made = { home: dir, codexHome, configRoot, bin, port: await freePort(), env, toml: path.join(codexHome, 'config.toml'),
      config: path.join(configRoot, 'codex', 'runtime.json') };
    if (windows && codexHomeExists) standIn(made, nativePort);
    return made;
  };
  /** Windows: which Codex stand-in a bridge of this home reaches. The owner's environment is pinned there, so it cannot be a variable. */
  const standIn = (target: Pick<Home, 'codexHome'>, port: number): void => fs.writeFileSync(path.join(target.codexHome, 'fixture-proxy-port'), String(port));
  const schtasks = (...args: string[]): string => {
    const bytes = execFileSync(system('schtasks.exe'), args, { windowsHide: true, timeout: 60000 });
    return bytes.toString(bytes[0] === 0xff ? 'utf16le' : 'utf8');
  };
  /** The scheduled task a successful setup names, and what Windows holds for it. */
  const taskOf = (result: Result): string => /scheduled task (SudocodeCodexOwner_[0-9a-f]{24}), read back from Windows/.exec(result.verified.join(' '))![1];
  const assertTask = (name: string, target: Home, entry: string): void => {
    const xml = schtasks('/Query', '/TN', name, '/XML');
    // The owner is started through the console host's headless mode, so no terminal window opens for it.
    const quoted = '--headless ' + [process.execPath, entry, '--config', target.config, '--codex-owner'].map(word => `"${word}"`).join(' ');
    const action = /<Exec>[\s\S]*<\/Exec>/.exec(xml)?.[0].replace(/\s*\r?\n\s*/g, '') ?? xml;
    assert(action.includes(`<Command>${system('conhost.exe')}</Command>`) && (action.includes(`<Arguments>${quoted}</Arguments>`)
      || action.includes(`<Arguments>${quoted.replace(/"/g, '&quot;')}</Arguments>`)), action);
    // Windows leaves the default run level out of what it prints: least privilege.
    assert(xml.includes('<LogonType>InteractiveToken</LogonType>') && !xml.includes('HighestAvailable'), 'the signed-in user, without elevation');
    assert(!/<(?:\w+Trigger)\b/.test(xml), 'the task has no trigger: only a session of Codex asks for it');
  };
  /** Windows: every scheduled task a case registered names a config under `base`. Only those are ended and removed. */
  const sweep = (): void => {
    if (!windows) return;
    for (const name of new Set(schtasks('/Query', '/FO', 'CSV', '/NH').match(/SudocodeCodexOwner_[0-9a-f]{24}/g) ?? [])) {
      let xml: string;
      try { xml = schtasks('/Query', '/TN', name, '/XML'); } catch { continue; }
      if (!xml.toLowerCase().includes(path.basename(base).toLowerCase())) continue;
      try { schtasks('/Delete', '/TN', name, '/F'); } catch { /* Gone meanwhile. */ }
    }
    // An owner outlives its task. The ones a case left running are named by the folder their config is in.
    powershell(`Get-CimInstance Win32_Process -Filter "Name='node.exe'" | Where-Object { $_.CommandLine -like '*${path.basename(base)}*--codex-owner*' } | `
      + `ForEach-Object { & "$env:SystemRoot\\System32\\taskkill.exe" /PID $_.ProcessId /T /F | Out-Null }`);
  };
  // Also when an assertion in a stand-in's handler ends the process without reaching `finally`.
  process.on('exit', sweep);
  const alive = (pid: number): boolean => { try { process.kill(pid, 0); return true; } catch { return false; } };
  const listening = (port: number): Promise<boolean> => new Promise(resolve => {
    const probe = net.createConnection({ host: '127.0.0.1', port });
    probe.once('connect', () => { probe.destroy(); resolve(true); });
    probe.once('error', () => resolve(false));
  });
  const until = async (what: string, done: () => boolean | Promise<boolean>, budget = 30000): Promise<void> => {
    for (const deadline = Date.now() + budget; !await done();) {
      assert(Date.now() < deadline, what);
      await new Promise(resolve => setTimeout(resolve, 100));
    }
  };
  const powershell = (script: string): string => execFileSync(system('WindowsPowerShell/v1.0/powershell.exe'), ['-NoLogo', '-NoProfile', '-NonInteractive',
    '-EncodedCommand', Buffer.from('$ProgressPreference=\'SilentlyContinue\';' + script, 'utf16le').toString('base64')],
  { encoding: 'utf8', windowsHide: true, timeout: 60000 }).trim();
  /** Windows: a process and everything it started, as the system reports them now. */
  const family = (pid: number): number[] => powershell('$all=Get-CimInstance Win32_Process|Select-Object ProcessId,ParentProcessId;'
    + 'function kids($p){$all|Where-Object{$_.ParentProcessId -eq $p}|ForEach-Object{$_.ProcessId;kids $_.ProcessId}};'
    + `(@(${pid})+@(kids ${pid})) -join ','`).split(',').map(Number);
  /** Windows: the console host a process was started under, when that host runs without a window; 0 otherwise. */
  const headlessHost = (pid: number): number => Number(powershell(`$p=Get-CimInstance Win32_Process -Filter "ProcessId=${pid}";`
    + '$h=Get-CimInstance Win32_Process -Filter "ProcessId=$($p.ParentProcessId)";'
    + 'if($h.Name -eq \'conhost.exe\' -and $h.CommandLine -like \'*--headless*\'){$h.ProcessId}else{0}'));
  /** Windows: end an owner the way the command under "next" does. Its exit code is not the result: it also reports
   * a failure for each process that ended by itself while the others were being ended. Each caller checks what is left. */
  const stopOwner = (pid: number): void => { spawnSync(system('taskkill.exe'), ['/PID', String(pid), '/T', '/F'], { windowsHide: true, timeout: 60000 }); };
  const observedOwner = (target: Home): number => (JSON.parse(execFileSync(process.execPath, [server, '--observe-codex-owner', '--config', target.config],
    { encoding: 'utf8', timeout: 15000 })) as { ownerPid: number }).ownerPid;
  const setup = async (target: Home, extra: string[] = [], options: { entry?: string; env?: Record<string, string>; port?: boolean; codex?: boolean } = {}): Promise<Result> => {
    const argv = [options.entry ?? server, '--setup-codex', '--config-root', target.configRoot,
      ...(options.codex === false ? [] : ['--codex-argv', JSON.stringify(codexArgv)]),
      '--nexus-enroll-argv', JSON.stringify(enrollArgv), '--scode', process.execPath,
      ...(options.port === false ? [] : ['--port', String(target.port)]), ...extra];
    const child = spawn(process.execPath, argv, { env: { ...target.env, ...options.env }, shell: false, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '', stderr = '';
    child.stdout.on('data', bytes => stdout += String(bytes));
    child.stderr.on('data', bytes => stderr += String(bytes));
    const [code] = await once(child, 'close');
    let result: Result;
    try { result = JSON.parse(stdout) as Result; } catch { throw new Error(`setup did not print one JSON object (exit ${code}): ${stdout}\n${stderr}`); }
    assert.equal(code, result.ok ? 0 : 1, 'the exit code follows ok');
    assert.equal(result.frontend, 'codex');
    return result;
  };
  /** What `scode a2a update` runs: move what setup attached, attach nothing new. */
  const update = async (target: Home, options: { entry?: string; env?: Record<string, string>; unset?: string[]; seams?: boolean } = {}): Promise<Update> => {
    const argv = [options.entry ?? server, '--update-attachments', '--config-root', target.configRoot,
      ...(options.seams === false ? [] : ['--codex-argv', JSON.stringify(codexArgv)])];
    const env: Record<string, string> = { ...target.env, ...options.env };
    for (const name of options.unset ?? []) delete env[name];
    const child = spawn(process.execPath, argv, { env, shell: false, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '', stderr = '';
    child.stdout.on('data', bytes => stdout += String(bytes));
    child.stderr.on('data', bytes => stderr += String(bytes));
    const [code] = await once(child, 'close');
    let result: Update;
    try { result = JSON.parse(stdout) as Update; } catch { throw new Error(`update did not print one JSON object (exit ${code}): ${stdout}\n${stderr}`); }
    assert.equal(code, result.ok ? 0 : 1, 'the exit code follows ok');
    return result;
  };
  /** The window notice: what the installed hook prints, as Codex runs it, and what setup does to the user's hooks. */
  const noticeCase = async (target: Home, entry = server): Promise<void> => {
    type Hooks = { hooks: Record<string, Array<{ hooks: Array<{ command: string }> }>> };
    const hooksFile = path.join(target.codexHome, 'hooks.json');
    const event = windows ? 'Stop' : 'UserPromptSubmit';
    const installed = JSON.parse(fs.readFileSync(hooksFile, 'utf8')) as Hooks;
    const { command } = installed.hooks[event][0].hooks[0];
    // Part of what Codex trusts: another value would ask every user again.
    assert.equal((installed.hooks[event][0].hooks[0] as { timeout?: number }).timeout, windows ? 60 : 5);
    assert(!command.includes(entry), 'the trusted command does not change with the package');
    const agents = path.join(target.configRoot, 'codex', 'codex-agents');
    const id = '01a2d481-5f34-7732-b127-b9262bc7eedc', file = path.join(agents, `${id}.json`);
    const binding = { version: 2, threadId: id, actor: 'codex-notice', operationId: '11111111-1111-4111-8111-111111111111', origin: 'enrollment',
      workspace: target.home, canonicalWorkspace: target.home, state: 'recovery_required' };
    // Codex on Windows runs the command in the session's shell, in exactly these two forms.
    let shell = 'cmd';
    const prompt = (input = JSON.stringify({ session_id: id, prompt: 'say "session_id":"x" twice' })): string => {
      const ran = !windows ? spawnSync('/bin/sh', ['-c', command], { input, encoding: 'utf8', env: { PATH: '/usr/bin:/bin' }, timeout: 15000 })
        : shell === 'cmd' ? spawnSync(system('cmd.exe'), ['/C', `"${command}"`], { input, encoding: 'utf8', windowsVerbatimArguments: true, windowsHide: true, timeout: 30000 })
          : spawnSync(system('WindowsPowerShell/v1.0/powershell.exe'), ['-NoProfile', '-Command',
            `${command}\nif ($?) { exit 0 }\nif ($LASTEXITCODE) { exit $LASTEXITCODE }\nexit 1`], { input, encoding: 'utf8', windowsHide: true, timeout: 30000 });
      assert.equal(ran.status, 0, `${shell}: ${ran.stderr}`);
      assert.equal(ran.stderr, '', shell);
      return ran.stdout;
    };
    fs.mkdirSync(agents, { recursive: true });
    assert.equal(prompt(), '', 'a conversation without a binding');
    for (const state of ['pending', 'provisioning']) {
      fs.writeFileSync(file, JSON.stringify({ ...binding, state }));
      assert.equal(prompt(), '', `${state} can still finish by itself`);
    }
    fs.writeFileSync(file, '{"state": "recovery_required"');
    assert.equal(prompt(), '', 'a damaged record');
    fs.writeFileSync(file, JSON.stringify(binding, null, 2));
    for (const input of ['', 'not json', '{"session_id":"../../x"}']) assert.equal(prompt(input), '');
    if (windows) {
      shell = 'powershell';
      assert.match(prompt(), /systemMessage/);
      assert.equal(prompt(), '', 'once, in PowerShell');
      fs.rmSync(path.join(agents, `${id}.notice`));
      shell = 'cmd';
    }
    const other = { ...binding, threadId: '01a2d481-0000-7732-b127-b9262bc7eedc' };
    fs.writeFileSync(path.join(agents, `${other.threadId}.json`), JSON.stringify(other));
    assert.equal(prompt(JSON.stringify({ session_id: '01a2d481-1111-7732-b127-b9262bc7eedc' })), '', 'another conversation is stuck, not this one');
    fs.rmSync(path.join(agents, `${other.threadId}.json`));
    const shown = JSON.parse(prompt()) as { systemMessage: string };
    assert.deepEqual(Object.keys(shown), ['systemMessage'], 'nothing for the model');
    assert.match(shown.systemMessage, /start a new conversation/);
    assert(!shown.systemMessage.includes(id) && !shown.systemMessage.includes(target.home));
    assert.equal(prompt(), '', 'once per failure');
    fs.writeFileSync(file, JSON.stringify({ ...binding, operationId: '22222222-2222-4222-8222-222222222222' }));
    // A binding keeps its operation, so the batch file goes by the mark alone.
    if (!windows) assert.notEqual(prompt(), '', 'another failure is news');
    fs.rmSync(file); fs.rmSync(path.join(agents, `${id}.notice`));

    // The user's own hooks stay where they are: Codex trusts each by its position.
    const own = { description: 'mine', hooks: { Stop: [{ hooks: [{ type: 'command', command: 'true' }] }], UserPromptSubmit: [{ hooks: [{ type: 'command', command: 'echo mine' }] }] } };
    fs.writeFileSync(hooksFile, JSON.stringify(own));
    assert((await setup(target, [], { entry })).instructions.some(line => line.includes('trust only the one that runs: ' + command)));
    const merged = JSON.parse(fs.readFileSync(hooksFile, 'utf8')) as Hooks & { description: string };
    assert.deepEqual({ ...merged, hooks: { ...merged.hooks, [event]: merged.hooks[event].slice(0, 1) } }, own);
    assert.equal(merged.hooks[event][1].hooks[0].command, command);
    if (windows) {
      const lower = { hooks: { [event]: [{ hooks: [{ type: 'command', command: command.toLowerCase() }] }] } };
      fs.writeFileSync(hooksFile, JSON.stringify(lower));
      assert.deepEqual((await setup(target, [], { entry })).changed, [], 'the same file in another letter case is the same hook');
    }
    fs.writeFileSync(hooksFile, '{ broken');
    const left = await setup(target, [], { entry });
    assert(left.ok && left.instructions.some(line => line.includes('left as it is')), JSON.stringify(left));
    assert.equal(fs.readFileSync(hooksFile, 'utf8'), '{ broken');
    const backups = path.join(target.configRoot, 'codex', 'backups');
    assert(fs.readdirSync(backups).some(name => name.startsWith('hooks-') && fs.readFileSync(path.join(backups, name), 'utf8') === JSON.stringify(own)));

    // Windows links need rights a test does not have, and a read-only folder there still takes files.
    if (!windows) {
      // Kept in a dotfiles folder that cannot be written: setup still completes, and a later run is not told that the user removed the hook.
      const dotfiles = path.join(target.home, 'dotfiles'), kept = path.join(dotfiles, 'hooks.json');
      const script = path.join(target.configRoot, 'codex', windows ? 'stuck-notice.cmd' : 'stuck-notice.sh'), record = path.join(target.configRoot, 'codex', 'attachment.json');
      fs.mkdirSync(dotfiles, { recursive: true });
      fs.writeFileSync(kept, JSON.stringify(own), { mode: 0o640 });
      fs.rmSync(hooksFile); fs.symlinkSync(kept, hooksFile);
      fs.rmSync(script); fs.rmSync(record);
      fs.chmodSync(dotfiles, 0o500);
      try {
        const unwritable = await setup(target, [], { entry });
        assert(unwritable.ok && unwritable.instructions.some(line => line.includes('left as it is')), JSON.stringify(unwritable));
        assert(fs.existsSync(record), 'the attachment is recorded all the same');
        assert(!fs.existsSync(script), 'no script without its hook');
      } finally { fs.chmodSync(dotfiles, 0o700); }
      assert((await setup(target, [], { entry })).changed.some(line => line.includes('hook to ' + kept)));
      assert(fs.lstatSync(hooksFile).isSymbolicLink() && fs.statSync(kept).mode % 0o1000 === 0o640);
      assert.equal((JSON.parse(fs.readFileSync(kept, 'utf8')) as Hooks).hooks[event].length, 2);
    }
    fs.rmSync(hooksFile);
    fs.writeFileSync(hooksFile, JSON.stringify(installed, null, 2) + '\n');
    assert.deepEqual((await setup(target, [], { entry })).changed, []);
  };
  const toml = (target: Home): string => fs.existsSync(target.toml) ? fs.readFileSync(target.toml, 'utf8') : '';
  const calls = (target: Home): string[] => fs.existsSync(path.join(target.codexHome, 'codex-cli.log'))
    ? fs.readFileSync(path.join(target.codexHome, 'codex-cli.log'), 'utf8').trim().split('\n').map(line => (JSON.parse(line) as string[]).slice(0, 3).join(' ')) : [];
  const approved = (target: Home): string[] => [...toml(target).matchAll(/^\[mcp_servers\.nexus_scode\.tools\.(\w+)\]\napproval_mode = "approve"$/gm)].map(match => match[1]).sort();
  /** The entry, and the Codex home it carries for the bridge (none for the default home). */
  const assertRegistered = (target: Home, entry: string, carriesHome = true): void => {
    const args = JSON.stringify([entry, '--codex', '--config', target.config]);
    assert(toml(target).includes(`[mcp_servers.nexus_scode]\ncommand = ${JSON.stringify(process.execPath)}\nargs = ${args}\n`), toml(target));
    const carried = `[mcp_servers.nexus_scode.env]\nCODEX_HOME = ${JSON.stringify(target.codexHome)}\n`;
    assert.equal(toml(target).includes(carried), carriesHome, toml(target));
    if (!carriesHome) assert(!toml(target).includes('[mcp_servers.nexus_scode.env]'), toml(target));
  };

  function commandFixtures() {
    // How the real Codex program is found on Windows: the same rules on every system, against folders laid out like a Windows PATH.
    const npm = path.join(base, 'npm folder');
    const shimmed = path.join(npm, 'node_modules', '@openai', 'codex', 'bin', 'codex.js');
    fs.mkdirSync(path.dirname(shimmed), { recursive: true });
    fs.writeFileSync(shimmed, '// codex\n');
    fs.writeFileSync(path.join(npm, 'codex.cmd'), '@ECHO off\r\nIF EXIST "%dp0%\\node.exe" (\r\n  SET "_prog=%dp0%\\node.exe"\r\n) ELSE (\r\n  SET "_prog=node"\r\n)\r\n'
      + 'endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & "%_prog%"  "%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js" %*\r\n');
    fs.writeFileSync(path.join(npm, 'codex.ps1'), '$basedir=Split-Path $MyInvocation.MyCommand.Definition -Parent\n'
      + 'if (Test-Path "$basedir/node$exe") {\n  & "$basedir/node$exe"  "$basedir/node_modules/@openai/codex/bin/codex.js" $args\n}\n');
    const wrapped = path.join(base, 'wrapper folder');
    fs.mkdirSync(wrapped);
    fs.writeFileSync(path.join(wrapped, 'codex.cmd'), '@echo off\r\ncall "%~dp0..\\share\\codex-cli\\node_modules\\.bin\\codex.cmd" %*\r\n');
    assert.deepEqual(windowsCommandArgv(path.join(npm, 'codex.cmd')), [process.execPath, shimmed], 'a shim npm wrote is followed to its script');
    assert.deepEqual(windowsCommandArgv(path.join(npm, 'codex.ps1')), [process.execPath, shimmed]);
    assert.equal(windowsCommandArgv(path.join(wrapped, 'codex.cmd')), undefined, 'another script is not guessed at');
    // A shim in a package folder's own `.bin`, as a local install has it, names its script one folder up.
    const local = path.join(base, 'local install', 'node_modules');
    fs.mkdirSync(path.join(local, '.bin'), { recursive: true });
    fs.mkdirSync(path.join(local, '@openai', 'codex', 'bin'), { recursive: true });
    fs.writeFileSync(path.join(local, '@openai', 'codex', 'bin', 'codex.js'), '// codex\n');
    fs.writeFileSync(path.join(local, '.bin', 'codex.cmd'), '@IF EXIST "%~dp0\\node.exe" (\r\n  "%~dp0\\node.exe"  "%~dp0\\..\\@openai\\codex\\bin\\codex.js" %*\r\n) ELSE (\r\n'
      + '  @SETLOCAL\r\n  @SET PATHEXT=%PATHEXT:;.JS;=;%\r\n  node  "%~dp0\\..\\@openai\\codex\\bin\\codex.js" %*\r\n)\r\n');
    fs.writeFileSync(path.join(local, '.bin', 'codex.ps1'), '$basedir=Split-Path $MyInvocation.MyCommand.Definition -Parent\n'
      + '& "node$exe"  "$basedir/../@openai/codex/bin/codex.js" $args\n');
    for (const shim of ['codex.cmd', 'codex.ps1']) {
      assert.deepEqual(windowsCommandArgv(path.join(local, '.bin', shim)), [process.execPath, path.join(local, '@openai', 'codex', 'bin', 'codex.js')], shim);
    }
    // A script that passes arguments of its own is not such a shim: following it would drop them.
    fs.writeFileSync(path.join(wrapped, 'tool.js'), '// a tool\n');
    fs.writeFileSync(path.join(wrapped, 'codex.ps1'), '& "node$exe"  "$basedir/tool.js" --profile work $args\n');
    fs.writeFileSync(path.join(wrapped, 'own.cmd'), '@"%~dp0\\node.exe"  "%~dp0\\tool.js" --profile work %*\r\n');
    assert.equal(windowsCommandArgv(path.join(wrapped, 'codex.ps1')), undefined);
    assert.equal(windowsCommandArgv(path.join(wrapped, 'own.cmd')), undefined, 'a script with arguments of its own is not followed');
    assert.deepEqual(windowsCommandArgv(shimmed), [process.execPath, shimmed]);
    assert.equal(findWindowsCommand('codex', ['', 'relative', path.join(base, 'absent'), `"${wrapped}"`, npm].join(';')), path.join(wrapped, 'codex.cmd'),
      'the first codex on PATH decides, also when it cannot be followed');
    assert.equal(findWindowsCommand('codex', [npm, wrapped].join(';')), path.join(npm, 'codex.cmd'));
    fs.writeFileSync(path.join(npm, 'codex.exe'), 'MZ');
    assert.equal(findWindowsCommand('codex', npm), path.join(npm, 'codex.exe'), 'a program comes before a script of the same folder');
    assert.deepEqual(windowsCommandArgv(path.join(npm, 'codex.exe')), [path.join(npm, 'codex.exe')]);
    // A batch file is a codex too: it is named, and nothing later on PATH is used in its place.
    const batch = path.join(base, 'batch folder');
    fs.mkdirSync(batch);
    fs.writeFileSync(path.join(batch, 'codex.bat'), '@echo off\r\n');
    assert.equal(findWindowsCommand('codex', [batch, npm].join(';')), path.join(batch, 'codex.bat'));
    assert.equal(windowsCommandArgv(path.join(batch, 'codex.bat')), undefined);
    fs.rmSync(shimmed);
    assert.equal(windowsCommandArgv(path.join(npm, 'codex.cmd')), undefined, 'a shim whose script is gone is not used');
    assert.equal(findWindowsCommand('codex', path.join(base, 'absent')), undefined);

    // Both independent groups move attachments to a second package.
    const newer = path.join(base, 'newer sdk (x86)', 'dist');
    fs.mkdirSync(newer, { recursive: true });
    for (const name of ['server.cjs', 'index.cjs']) fs.copyFileSync(path.join(root, 'dist', name), path.join(newer, name));
    const newerServer = path.join(newer, 'server.cjs');
    return { npm, wrapped, newerServer };
  }

  async function attachments(newerServer: string) {
    // Codex was never started on this machine: nothing to attach to yet.
    const unused = await home('unused', false);
    const never = await setup(unused, ['--issuer', 'https://founder.example:2126']);
    assert.equal(never.state, 'needs_input');
    assert.match(never.instructions.join(' '), /Start Codex once and sign in/);
    assert(!fs.existsSync(unused.configRoot));

    // The issuer is asked for once, and a missing input writes nothing.
    const fresh = await home('fresh');
    const noIssuer = await setup(fresh);
    assert.equal(noIssuer.state, 'needs_input');
    assert.deepEqual(noIssuer.next[0].argv.slice(-2), ['--issuer', 'https://HOST:2126']);
    assert(!fs.existsSync(fresh.configRoot) && toml(fresh) === '' && !calls(fresh).length);

    // The whole setup in one command.
    const first = await setup(fresh, ['--issuer', 'https://founder.example:2126']);
    assert.equal(first.state, 'installed', JSON.stringify(first));
    assert.equal(first.changed.length, windows ? 8 : 7, 'grant, operator record, bridge config, background server, on Windows the scheduled task, MCP entry, notice script and hook');
    assertRegistered(fresh, server);
    const runtime = JSON.parse(fs.readFileSync(fresh.config, 'utf8')) as Record<string, unknown> & { endpoint: { port: number; token: string };
      native: { codexArgv: string[]; env?: Record<string, string> } };
    if (windows) {
      // Task Scheduler starts the owner without this shell's variables: the selected home is kept for it, and nothing else of the caller's.
      assert.equal(runtime.native.env?.CODEX_HOME, fresh.codexHome);
      assert.deepEqual(Object.keys(runtime.native.env!).filter(name => !['CODEX_HOME', 'HOME', 'TMPDIR', 'PATH', 'SYSTEMROOT', 'SYSTEMDRIVE', 'WINDIR',
        'COMSPEC', 'PATHEXT', 'USERPROFILE', 'USERNAME', 'USERDOMAIN', 'HOMEDRIVE', 'HOMEPATH', 'APPDATA', 'LOCALAPPDATA', 'PROGRAMDATA', 'TEMP', 'TMP']
        .includes(name.toUpperCase())), [], 'what a Windows program needs to start, and no other variable of the caller\'s');
      assert(!('SCODE_SETUP_PROXY_PORT' in runtime.native.env!), 'such as this test\'s own');
      delete runtime.native.env;
      assert.match(first.changed[4], /^registered the bridge's scheduled task SudocodeCodexOwner_[0-9a-f]{24}$/);
      assertTask(taskOf(first), fresh, server);
      // The task is the signed-in user's own to replace and remove, whichever terminal registered it: one started as
      // administrator would otherwise leave it to administrators, and a later update from a normal terminal is refused.
      const user = /S-1-5-21(?:-\d+)+/.exec(execFileSync(system('whoami.exe'), ['/user', '/fo', 'csv', '/nh'], { encoding: 'utf8', windowsHide: true }))![0];
      // Read as entries (account, rights, flags) and not as text: Windows prints a well-known account, such as the
      // built-in administrator of a hosted runner, by a two-letter name instead of its identifier.
      const access = powershell(`$s=New-Object -ComObject Schedule.Service;$s.Connect();$d=New-Object Security.AccessControl.RawSecurityDescriptor(`
        + `$s.GetFolder('\\').GetTask('${taskOf(first)}').GetSecurityDescriptor(4));`
        + `($d.DiscretionaryAcl|ForEach-Object{$_.SecurityIdentifier.Value+' '+$_.AccessMask+' '+[int]$_.AceFlags}) -join ';'`);
      // 2032127 is full control (0x1F01FF); flags 0 means the entry is the task's own and not inherited from its folder.
      assert(access.split(';').includes(`${user} 2032127 0`), 'the task grants its user full control: ' + access);
      // And by doing it: a process without administrator rights registers the task again, as an update from a normal
      // terminal does. Task Scheduler starts that process, since this test may itself run as administrator.
      const asUser = 'SudocodeCodexOwner_' + randomBytes(12).toString('hex');
      const answer = path.join(fresh.home, 'as-user.txt');
      const escaped = (text: string): string => text.replace(/[&<>"]/g, mark => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[mark]!));
      fs.writeFileSync(path.join(fresh.home, 'as-user.cmd'),
        `@"${system('schtasks.exe')}" /Create /TN ${taskOf(first)} /XML "${fresh.config}.windows-owner.xml" /F > nul 2>&1\r\n@echo %ERRORLEVEL% > "${answer}"\r\n`);
      fs.writeFileSync(path.join(fresh.home, 'as-user.xml'), Buffer.concat([Buffer.from([0xff, 0xfe]), Buffer.from(`<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Principals><Principal id="Owner"><UserId>${user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings><AllowStartOnDemand>true</AllowStartOnDemand><Enabled>true</Enabled><ExecutionTimeLimit>PT1M</ExecutionTimeLimit></Settings>
  <Actions Context="Owner"><Exec><Command>${escaped(system('conhost.exe'))}</Command><Arguments>${escaped(`--headless "${system('cmd.exe')}" /d /c "${path.join(fresh.home, 'as-user.cmd')}"`)}</Arguments></Exec></Actions>
</Task>
`, 'utf16le')]));
      schtasks('/Create', '/TN', asUser, '/XML', path.join(fresh.home, 'as-user.xml'), '/F');
      schtasks('/Run', '/TN', asUser);
      await until('a process without administrator rights did not finish registering the task again', () => fs.existsSync(answer));
      assert.equal(fs.readFileSync(answer, 'utf8').trim(), '0', 'the task\'s user replaces it without administrator rights');
      schtasks('/Delete', '/TN', asUser, '/F');
      assertTask(taskOf(first), fresh, server);
    }
    assert.deepEqual({ ...runtime, endpoint: undefined }, { version: 2, mode: 'codex-autojoin', native: { codexArgv },
      stateDirectory: path.join(fresh.configRoot, 'codex', 'codex-agents'), auditLog: path.join(fresh.configRoot, 'codex', 'codex-network.jsonl'),
      peers: [], peerPolicy: 'node-namespace', peerInputVersion: 3,
      enrollmentArgv: [process.execPath, server, '--enroll-codex', '--config', path.join(fresh.configRoot, 'operator', 'operator.json')], endpoint: undefined });
    assert.equal(runtime.endpoint.port, fresh.port);
    assert.match(runtime.endpoint.token, /^[0-9a-f]{64}$/);
    assert.deepEqual(calls(fresh), ['app-server daemon start', 'app-server proxy', 'mcp add nexus_scode'],
      'the background server is started, asked once through the proxy, then the entry is registered');
    assert.deepEqual(approved(fresh), [], 'no permission is granted unless asked for');
    assert.match(first.instructions.join(' '), /Codex asks before it calls scode_send, scode_agent_list\./);
    assert.match(first.instructions.join(' '), /Native wake is independent of tool approval/);
    assert.equal(first.next[0].argv.at(-1), '--approve-tools');
    assert.match(first.instructions.join(' '), /approvals_reviewer=user/);
    assert.match(first.notVerified.join(' '), /No Codex session was started/);
    assert(first.verified.some(line => line.includes(path.join(fresh.codexHome, 'app-server-control'))), 'the server the bridge will reach is named');

    // Running it again is the check.
    const before = toml(fresh);
    const again = await setup(fresh);
    assert.equal(again.state, 'already_installed');
    assert.deepEqual(again.changed, []);
    assert.equal(toml(fresh), before);
    assert.deepEqual(calls(fresh).slice(3), ['app-server proxy'], 'only the read-only server check ran');
    if (windows) {
      // A task that was deleted, or changed by hand, is put back by the same command.
      const name = taskOf(first);
      // A matching first action must not hide a second one. Reuse the same
      // triggerless fixture action twice and never run the malformed task.
      const original = fresh.config + '.windows-owner.xml';
      const plan = fs.readFileSync(original, 'utf16le');
      const action = /<Exec>[\s\S]*?<\/Exec>/.exec(plan)![0];
      const extra = path.join(fresh.home, 'extra-action.xml');
      fs.writeFileSync(extra, plan.replace('</Actions>', () => action + '</Actions>'), 'utf16le');
      schtasks('/Create', '/TN', name, '/XML', extra, '/F');
      try {
        const refused = await setup(fresh);
        assert.equal(refused.state, 'failed', JSON.stringify(refused));
        assert.match(refused.error ?? '', /must have one executable action/);
        assert.deepEqual(refused.changed, []);
        assert.equal(schtasks('/Query', '/TN', name, '/XML').match(/<Exec>/g)?.length, 2);
        assert.equal(toml(fresh), before);
      } finally {
        schtasks('/Create', '/TN', name, '/XML', original, '/F');
      }
      schtasks('/Delete', '/TN', name, '/F');
      const repaired = await setup(fresh);
      assert.equal(repaired.state, 'installed', JSON.stringify(repaired));
      assert.deepEqual(repaired.changed, [`registered the bridge's scheduled task ${name}`]);
      assertTask(name, fresh, server);
      assert.equal(toml(fresh), before, 'the entry Codex reads is not touched for it');
      assert.equal((await setup(fresh)).state, 'already_installed');
      // The same package under another spelling of its drive letter is not another package.
      const respelled = (/^[a-z]/.test(server) ? server[0].toUpperCase() : server[0].toLowerCase()) + server.slice(1);
      const same = await setup(fresh, [], { entry: respelled });
      assert.equal(same.state, 'already_installed', JSON.stringify(same));
      assert.equal(toml(fresh), before);
    }

    // Only an existing profile continues to offer the recovery tool.
    const profileBytes = fs.readFileSync(fresh.config);
    const recovery = { ...JSON.parse(profileBytes.toString()), version: 1 };
    fs.writeFileSync(fresh.config, JSON.stringify(recovery));
    const kept = await setup(fresh);
    assert.equal(kept.state, 'already_installed');
    assert.deepEqual(JSON.parse(fs.readFileSync(fresh.config, 'utf8')), recovery);
    assert.match(kept.instructions.join(' '), /Codex asks before it calls scode_inbox, scode_send, scode_agent_list\./);
    assert.deepEqual(approved(fresh), []);
    fs.writeFileSync(fresh.config, profileBytes);

    // Tool approvals are written only on request, appended to whatever the user has.
    fs.appendFileSync(fresh.toml, '\n[mcp_servers.other]\ncommand = "/bin/other"\n');
    const allowed = await setup(fresh, ['--approve-tools']);
    assert.equal(allowed.state, 'installed', JSON.stringify(allowed));
    assert.equal(allowed.changed.length, 1);
    assert.match(allowed.changed[0], /allowed Codex to call scode_agent_list, scode_send without asking/);
    assert.deepEqual(approved(fresh), TOOLS);
    assert(toml(fresh).includes('[mcp_servers.other]\ncommand = "/bin/other"\n'), 'the user\'s other servers stay');
    assertRegistered(fresh, server);
    assert.deepEqual(allowed.next, [], 'nothing is left to allow');
    assert.equal((await setup(fresh, ['--approve-tools'])).state, 'already_installed');

    // A newer package cannot take over while the old bridge serves open sessions.
    const owner = await occupy(fresh.port);
    const busy = await setup(fresh, [], { entry: newerServer, port: false });
    assert.equal(busy.state, 'refused');
    assert.equal(busy.changedAnything, false);
    assert.equal(busy.error, 'Cannot verify the process on the Codex bridge port');
    assert.match(busy.instructions.join(' '), /same package and configuration.*scode a2a update/);
    assert.match(busy.instructions.join(' '), /Close every Codex session\. Wait about two minutes/);
    assert.match(busy.instructions.join(' '), /did not answer a status request, so the conversations that are still loaded cannot be named/);
    assertRegistered(fresh, server);
    await release(owner);

    // With the sessions closed it moves, and keeps the port, the token and the approvals `codex mcp add` drops.
    const moved = await setup(fresh, [], { entry: newerServer, port: false });
    assert.equal(moved.state, 'moved_to_this_sdk', JSON.stringify(moved));
    assertRegistered(fresh, newerServer);
    if (windows) {
      assert(moved.changed.includes(`moved the bridge's scheduled task ${taskOf(first)}`), JSON.stringify(moved.changed));
      assertTask(taskOf(first), fresh, newerServer);
    }
    assert.deepEqual(approved(fresh), TOOLS, 'approvals survive the move');
    assert(!moved.changed.some(line => line.includes('allowed Codex')), 'restoring what the user had is not reported as a new permission');
    const after = JSON.parse(fs.readFileSync(fresh.config, 'utf8')) as { endpoint: unknown; enrollmentArgv: string[] };
    assert.deepEqual(after.endpoint, runtime.endpoint);
    assert.equal(after.enrollmentArgv[1], newerServer);
    assert.equal((await setup(fresh, [], { entry: newerServer, port: false })).state, 'already_installed');

    {
      const notice = await home('notice ü 通知');
      assert.equal((await setup(notice, ['--issuer', 'https://founder.example:2126'])).state, 'installed');
      await noticeCase(notice);
      // An update moves the script and leaves the trusted hook alone. It does not put back a hook the user removed,
      // and it adds one to an attachment made before there was a notice.
      const hooksFile = path.join(notice.codexHome, 'hooks.json'), script = path.join(notice.configRoot, 'codex', windows ? 'stuck-notice.cmd' : 'stuck-notice.sh');
      const hooks = fs.readFileSync(hooksFile, 'utf8');
      assert.equal((await update(notice, { entry: newerServer })).state, 'moved');
      assert.equal(fs.readFileSync(hooksFile, 'utf8'), hooks);
      assert(fs.readFileSync(script, 'utf8').includes(newerServer) && !fs.readFileSync(script, 'utf8').includes(server));
      await noticeCase(notice, newerServer);
      fs.rmSync(hooksFile);
      assert.equal((await update(notice)).state, 'moved');
      assert(!fs.existsSync(hooksFile), 'a removed hook stays removed');
      fs.rmSync(script);
      const added = await update(notice, { entry: newerServer });
      assert(added.instructions.some(line => line.includes('trust only the one')), JSON.stringify(added));
      assert.equal(fs.readFileSync(hooksFile, 'utf8'), hooks);
    }

    // After an scode update: the attachment an older package made is moved, with its
    // approvals and identities, and without the flags only setup has.
    const updating = await home('updating');
    assert.equal((await setup(updating, ['--issuer', 'https://founder.example:2126', '--approve-tools'])).state, 'installed');
    const identity = path.join(updating.configRoot, 'codex', 'codex-agents', 'thread.json');
    fs.mkdirSync(path.dirname(identity), { recursive: true });
    fs.writeFileSync(identity, '{"actor":"codex-kept"}');
    // Setup recorded which Codex home it attached, so the update finds it from a shell that selects none.
    const record = path.join(updating.configRoot, 'codex', 'attachment.json');
    assert.deepEqual(JSON.parse(fs.readFileSync(record, 'utf8')), { version: 1, home: updating.codexHome });
    const updated = await update(updating, { entry: newerServer, unset: ['CODEX_HOME'] });
    assert.equal(updated.state, 'moved', JSON.stringify(updated));
    assert.equal(updated.frontends.length, 1);
    assert.equal(updated.frontends[0].state, 'moved_to_this_sdk');
    assertRegistered(updating, newerServer);
    assert(!fs.existsSync(path.join(updating.home, '.codex')), 'the default Codex home of the caller\'s shell is not touched');
    assert.deepEqual(approved(updating), TOOLS, 'approvals survive the update');
    assert.equal(fs.readFileSync(identity, 'utf8'), '{"actor":"codex-kept"}');
    assert.match(updated.instructions[0], /^Codex: Start or resume your Codex conversations/);
    assert.deepEqual(updated.next, []);
    assert(!updated.instructions.join(' ').includes('approvals_reviewer'), 'an update offers no flag it does not have');
    const quiet = calls(updating).length;
    const settled = await update(updating, { entry: newerServer });
    assert.equal(settled.state, 'up_to_date');
    assert.equal(settled.frontends[0].state, 'already_installed');
    assert.equal(calls(updating).length, quiet, 'an update with nothing to move starts nothing and asks the server nothing');
    if (windows) {
      // An update also puts back a scheduled task that is gone: without it no session could start the bridge.
      const gone = /scheduled task (SudocodeCodexOwner_[0-9a-f]{24})/.exec(updated.frontends[0].changed.join(' '))![1];
      schtasks('/Delete', '/TN', gone, '/F');
      const restored = await update(updating, { entry: newerServer });
      assert.equal(restored.state, 'moved', JSON.stringify(restored));
      assert.deepEqual(restored.frontends[0].changed, [`registered the bridge's scheduled task ${gone}`]);
      assertTask(gone, updating, newerServer);
      assert.equal((await update(updating, { entry: newerServer })).state, 'up_to_date');
    }

    // An attachment made before that record existed is found through the caller's shell, and recorded then.
    fs.rmSync(record);
    const newest = path.join(base, 'newest sdk', 'dist');
    fs.mkdirSync(newest, { recursive: true });
    for (const name of ['server.cjs', 'index.cjs']) fs.copyFileSync(path.join(root, 'dist', name), path.join(newest, name));
    const newestServer = path.join(newest, 'server.cjs');
    const backfilled = await update(updating, { entry: newestServer });
    assert.equal(backfilled.state, 'moved', JSON.stringify(backfilled));
    assertRegistered(updating, newestServer);
    assert.deepEqual(JSON.parse(fs.readFileSync(record, 'utf8')), { version: 1, home: updating.codexHome });

    // An update from a shell without codex on PATH uses the command the attachment names.
    const unnamed = await update(updating, { entry: newerServer, seams: false, unset: ['CODEX_HOME'] });
    assert.equal(unnamed.state, 'moved', JSON.stringify(unnamed));
    assertRegistered(updating, newerServer);
    // Setup itself still asks for it: only an update works from what the attachment names.
    const asked = await setup(updating, [], { entry: newerServer, codex: false });
    assert.equal(asked.state, 'needs_input');
    assert.deepEqual(asked.next[0].argv.slice(-2), ['--codex-command', windows ? 'C:\\ABSOLUTE\\PATH\\codex.exe' : '/ABSOLUTE/PATH/codex']);

    // An update has no flags, so it offers none: no approval and no launcher is suggested.
    const bare = await home('update-bare');
    assert.equal((await setup(bare, ['--issuer', 'https://founder.example:2126'])).state, 'installed');
    const unasked = await update(bare, { entry: newerServer });
    assert.equal(unasked.state, 'moved', JSON.stringify(unasked));
    assert.deepEqual(unasked.instructions, ['Codex: Start or resume your Codex conversations. They use this bridge now and keep their agent names.'],
      'one line: no approval or launcher is suggested, and no first-time guidance is repeated');
    assert.deepEqual(unasked.next, []);
    assert.deepEqual(approved(bare), [], 'and it grants none');

    // An attachment the user removed is not put back, one replaced by hand is left alone,
    // and a Codex that is gone from the machine is not asked for.
    for (const kind of ['removed', 'replaced', 'uninstalled'] as const) {
      const gone = await home('update-' + kind);
      assert.equal((await setup(gone, ['--issuer', 'https://founder.example:2126'])).state, 'installed');
      if (kind === 'uninstalled') fs.rmSync(gone.codexHome, { recursive: true });
      else fs.writeFileSync(gone.toml, kind === 'removed' ? '' :
        '[mcp_servers.nexus_scode]\ncommand = "/usr/bin/node"\nargs = ["/old/server.cjs","--codex","--config","/hand/made/runtime.json"]\n');
      const text = toml(gone);
      const before = calls(gone).length;
      const left = await update(gone, { entry: newerServer });
      assert.equal(left.ok, true);
      assert.equal(left.state, 'up_to_date', JSON.stringify(left));
      assert.equal(left.frontends[0].state, 'not_attached');
      assert.match(left.instructions.join(' '), kind === 'removed' ? /has no "nexus_scode" entry .* nothing to move/
        : kind === 'replaced' ? /was not made by this command, so it was left as it is/ : /does not exist, so there is nothing to move/);
      assert.equal(toml(gone), text);
      assert.equal(calls(gone).length, before);
      assert.equal(fs.existsSync(gone.codexHome), kind !== 'uninstalled');
    }
  }

  async function owners({ npm, wrapped, newerServer }: ReturnType<typeof commandFixtures>) {
    // A bridge config that is not a mailbox profile: an update and setup refuse it before anything
    // moves and name the way to a current one, and the bridge starts nothing from it.
    const stale = await home('stale-profile');
    assert.equal((await setup(stale, ['--issuer', 'https://founder.example:2126'])).state, 'installed');
    // One conversation with a ready binding, prepared by the bridge's own command and read back through the SDK.
    const keptThread = '6f1d2c3b-4a59-4e68-8f70-123456789abc';
    const keptWorkspace = path.join(stale.home, 'kept project');
    fs.mkdirSync(keptWorkspace);
    const keptProfile = path.join(stale.home, 'kept-acp-profile.json');
    fs.writeFileSync(keptProfile, JSON.stringify({ scodeArgv: [process.execPath], workspace: keptWorkspace, acpSessionId: 'kept-session' }), { mode: 0o600 });
    const keptMapping = path.join(stale.home, 'kept-mapping.json');
    fs.writeFileSync(keptMapping, JSON.stringify({ threadId: keptThread, workspace: keptWorkspace, actor: 'codex-kept',
      configFile: keptProfile, acpSessionId: 'kept-session' }), { mode: 0o600 });
    assert.deepEqual(JSON.parse(execFileSync(process.execPath, [server, '--bind-codex', '--config', stale.config, '--binding', keptMapping],
      { env: stale.env, encoding: 'utf8', windowsHide: true, timeout: 30000 })),
    { prepared: true, startedAgent: false, threadId: keptThread, actor: 'codex-kept', acpSessionId: 'kept-session' });
    const keptBinding = readBindings(path.join(stale.configRoot, 'codex', 'codex-agents')).get(keptThread);
    assert(keptBinding?.state === 'ready' && keptBinding.actor === 'codex-kept', JSON.stringify(keptBinding));
    const mailboxProfile = JSON.parse(fs.readFileSync(stale.config, 'utf8')) as Record<string, unknown>;
    assert.equal(mailboxProfile.peerInputVersion, 3);
    for (const [found, marker] of [['absent', undefined], ['2', 2]] as const) {
      fs.writeFileSync(stale.config, JSON.stringify({ ...mailboxProfile, peerInputVersion: marker }));
      const bytes = fs.readFileSync(stale.config), entryText = toml(stale), callCount = calls(stale).length;
      const defect = `Codex bridge config ${stale.config} is not a mailbox profile: "peerInputVersion" must be 3 and is ${found}.`;
      // The refusal says whether the port of the file is held, so the first step can be checked.
      const portFree = `Port ${stale.port} of this file is free now: no bridge started from this file is running, so step 2 is finished.`;
      const portHeld = `Port ${stale.port} of this file is in use now: a bridge started from this file is still running, so step 2 is not finished.`;
      const notMoved = await update(stale, { entry: newerServer });
      assert.equal(notMoved.state, 'needs_action', JSON.stringify(notMoved));
      assert.equal(notMoved.instructions[0], 'Codex: ' + defect, 'an update says what is wrong first');
      for (const refused of [notMoved.frontends[0], await setup(stale, [], { entry: newerServer, port: false }), await setup(stale)]) {
        assert.equal(refused.state, 'refused', JSON.stringify(refused));
        assert.equal(refused.error, 'The Codex bridge config in the config root is not a mailbox profile');
        assert.equal(refused.changedAnything, false);
        assert.equal(refused.instructions[0], defect);
        // The first step names the state directory of the file, where an accepted message that was not presented would be.
        assert(refused.instructions.includes(`1. Before the file is replaced, look in ${String(mailboxProfile.stateDirectory)} for folders named `
          + '<thread id>.callback.jsonl.inbox. An entry in one of them that contains "state":"pending" is a peer message that was accepted and has '
          + 'not been presented. This package does not present it; the bridge of the package that ran before does, when that thread is resumed '
          + 'in Codex. So resume that thread first and wait until the entry contains "state":"done". '
          + 'Once the file is replaced nothing presents it.'), JSON.stringify(refused.instructions));
        assert(refused.instructions.includes(`3. Move ${stale.config} aside.`)
          && refused.instructions.includes('4. Run "scode a2a setup codex". Every conversation keeps its agent name.'), JSON.stringify(refused.instructions));
        assert(refused.instructions.includes(portFree) && !refused.instructions.includes(portHeld), JSON.stringify(refused.instructions));
      }
      const running = await occupy(stale.port);
      const whileRunning = await setup(stale);
      await release(running);
      assert.equal(whileRunning.state, 'refused', JSON.stringify(whileRunning));
      assert(whileRunning.instructions.includes(portHeld) && !whileRunning.instructions.includes(portFree), JSON.stringify(whileRunning.instructions));
      assert(fs.readFileSync(stale.config).equals(bytes), 'the file is left as it is');
      assert.equal(toml(stale), entryText, 'the entry Codex reads is not moved');
      assert.equal(calls(stale).length, callCount, 'nothing is started and the server is asked nothing');
      // What Codex starts for a session refuses the same file in the same words.
      const startedBridge = spawnSync(process.execPath, [server, '--codex', '--config', stale.config],
        { env: stale.env, encoding: 'utf8', windowsHide: true, timeout: 30000 });
      assert.equal(startedBridge.status, 1, startedBridge.stderr);
      assert(startedBridge.stderr.includes(`${defect} Nothing is started from this file. Before the file is replaced, look in ${String(mailboxProfile.stateDirectory)} for folders named`)
        && startedBridge.stderr.includes('Once the file is replaced nothing presents it. To replace the file, close every Codex session')
        && startedBridge.stderr.includes('or "scode a2a setup codex" for a file in its config root. '
          + 'The codex-agents folder beside the file is kept, so every conversation keeps its agent name.'), startedBridge.stderr);
    }
    // The way out it names: with the file moved aside, setup writes a current profile and every identity stays.
    fs.renameSync(stale.config, stale.config + '.aside');
    // While the port of the moved file is held, setup creates no file: a new file carries a new token.
    const portHolder = await occupy(stale.port);
    const notCreated = await setup(stale);
    await release(portHolder);
    assert.equal(notCreated.state, 'refused', JSON.stringify(notCreated));
    assert.equal(notCreated.error, `Port ${stale.port} on this machine is in use and the bridge config is absent`);
    assert.equal(notCreated.changedAnything, false);
    assert.match(notCreated.instructions.join(' '), /Close every Codex session and wait about two minutes: the bridge stops by itself\. Then run this command again\./);
    // What it offers is the same command again, on the same port.
    assert.equal(notCreated.next.length, 1, JSON.stringify(notCreated.next));
    assert.equal(notCreated.next[0].why, 'Run again once the port is free');
    assert.deepEqual(notCreated.next[0].argv.slice(-2), ['--port', String(stale.port)]);
    assert(!fs.existsSync(stale.config), 'no bridge config is created while the port is held');
    const rewritten = await setup(stale);
    assert.equal(rewritten.state, 'installed', JSON.stringify(rewritten));
    const writtenProfile = JSON.parse(fs.readFileSync(stale.config, 'utf8')) as { peerInputVersion?: unknown; stateDirectory: string };
    assert.equal(writtenProfile.peerInputVersion, 3);
    // The written profile names the state directory, and the binding the SDK reads from it is the one prepared above.
    assert.deepEqual(readBindings(writtenProfile.stateDirectory).get(keptThread), keptBinding);
    assertRegistered(stale, server);
    assert.equal((await setup(stale)).state, 'already_installed');

    if (!windows) {
      // A launcher is written only where the caller names it, and moves with the package.
      const launching = await home('launcher');
      const real = path.join(launching.home, 'real-codex.js');
      fs.writeFileSync(real, '// the real program\n');
      fs.symlinkSync(real, path.join(launching.bin, 'codex'));
      const launched = await setup(launching, ['--issuer', 'https://founder.example:2126', '--command-entry', path.join(launching.bin, 'codex')]);
      assert.equal(launched.state, 'installed', JSON.stringify(launched));
      const script = fs.readFileSync(path.join(launching.bin, 'codex'), 'utf8');
      assert(!fs.lstatSync(path.join(launching.bin, 'codex')).isSymbolicLink(), 'the link itself is replaced');
      assert.equal(fs.readFileSync(real, 'utf8'), '// the real program\n', 'what the link pointed to is untouched');
      assert.deepEqual(splitShellWords(script.split('\n')[1].slice(5)), [process.execPath, server, '--launch-codex', '--config', launching.config, '--', '$@']);
      assert.equal(fs.statSync(path.join(launching.bin, 'codex')).mode & 0o777, 0o755);
      assert(!launched.instructions.join(' ').includes('approvals_reviewer'), 'no launcher advice once one is installed');
      const journal = fs.readFileSync(launched.journal!, 'utf8');
      assert(journal.includes('"previous":"symlink to ' + real), 'what was replaced is recorded');
      const relaunched = await setup(launching, [], { entry: newerServer, port: false });
      assert.equal(relaunched.state, 'moved_to_this_sdk', JSON.stringify(relaunched));
      assert.equal(splitShellWords(fs.readFileSync(path.join(launching.bin, 'codex'), 'utf8').split('\n')[1].slice(5))[1], newerServer,
        'a launcher found on PATH moves without being named again');
    }

    // The default Codex home needs nothing carried: a bridge started by Codex reads it anyway.
    const plain = await home('default-home');
    plain.codexHome = path.join(plain.home, '.codex');
    plain.toml = path.join(plain.codexHome, 'config.toml');
    fs.mkdirSync(plain.codexHome);
    delete plain.env.CODEX_HOME;
    const defaulted = await setup(plain, ['--issuer', 'https://founder.example:2126']);
    assert.equal(defaulted.state, 'installed', JSON.stringify(defaulted));
    assertRegistered(plain, server, false);
    assert.equal((await setup(plain)).state, 'already_installed');
    // An update moves the default home also from a shell that selects another one.
    const unselected = path.join(plain.home, 'another codex home');
    fs.mkdirSync(unselected);
    const defaultMoved = await update(plain, { entry: newerServer, env: { CODEX_HOME: unselected } });
    assert.equal(defaultMoved.state, 'moved', JSON.stringify(defaultMoved));
    assertRegistered(plain, newerServer, false);
    assert.deepEqual(fs.readdirSync(unselected), [], 'the home the caller\'s shell selects is not touched');

    // Codex selected in a way a bridge started by Codex cannot follow: the bridge would read
    // another server, and enroll agents for that server's sessions. Refused before registering.
    const elsewhere = await home('unreachable-home');
    const otherHome = path.join(elsewhere.home, 'other codex home');
    fs.mkdirSync(otherHome);
    elsewhere.toml = path.join(otherHome, 'config.toml');
    const stray = await setup(elsewhere, ['--issuer', 'https://founder.example:2126'], { env: { CODEX_FIXTURE_OTHER_HOME: otherHome } });
    assert.equal(stray.state, 'refused', JSON.stringify(stray));
    assert.match(stray.error!, /would not reach the Codex server this command set up/);
    assert.match(stray.instructions.join(' '), /Nothing was registered with Codex/);
    assert.equal(toml(elsewhere), '', 'no entry in the home the command used');
    assert(!fs.existsSync(path.join(elsewhere.codexHome, 'config.toml')), 'and none in the home the bridge would have read');

    if (!windows) {
      // A real program is never replaced by a launcher.
      const program = await home('program');
      fs.writeFileSync(path.join(program.bin, 'codex'), Buffer.from([0x7f, 0x45, 0x4c, 0x46, 0, 0, 0]), { mode: 0o755 });
      const kept = await setup(program, ['--issuer', 'https://founder.example:2126', '--command-entry', path.join(program.bin, 'codex')]);
      assert.equal(kept.state, 'needs_input');
      assert(!fs.existsSync(program.configRoot));
    }

    // An attachment this command did not make is refused with the way out.
    for (const kind of (windows ? ['entry'] : ['entry', 'launcher']) as Array<'entry' | 'launcher'>) {
      const foreign = await home('foreign-' + kind);
      if (kind === 'entry') {
        fs.writeFileSync(foreign.toml, '[mcp_servers.nexus_scode]\ncommand = "/usr/bin/node"\nargs = ["/old/server.cjs","--codex","--config","/hand/made/runtime.json"]\n');
      } else {
        fs.writeFileSync(path.join(foreign.bin, 'codex'), "#!/bin/sh\nexec /usr/bin/node /old/server.cjs --launch-codex --config /hand/made/runtime.json -- \"$@\"\n", { mode: 0o755 });
      }
      const text = toml(foreign);
      const refused = await setup(foreign, ['--issuer', 'https://founder.example:2126']);
      assert.equal(refused.state, 'refused', JSON.stringify(refused));
      assert.equal(refused.changedAnything, false);
      assert.deepEqual(refused.next[0].argv, [...codexArgv, 'mcp', 'remove', 'nexus_scode']);
      assert.match(refused.instructions.join(' '), /Close every Codex session and wait about two minutes/);
      assert.equal(toml(foreign), text);
      assert(!fs.existsSync(foreign.configRoot) && !calls(foreign).length);
    }

    // The default port taken by another program on a new machine: asked for another one.
    const crowded = await home('crowded');
    const other = await occupy(crowded.port);
    const taken = await setup(crowded, ['--issuer', 'https://founder.example:2126']);
    await release(other);
    assert.equal(taken.state, 'needs_input');
    assert.deepEqual(taken.next[0].argv.slice(-2), ['--port', String(crowded.port + 1)]);
    assert(!fs.existsSync(crowded.configRoot));

    // A move that has to wait says what holds the old bridge. Asked of the bridge
    // itself: here the installed package's own process, serving one conversation.
    const held = await home('held');
    const attached = await setup(held, ['--issuer', 'https://founder.example:2126']);
    assert.equal(attached.state, 'installed', JSON.stringify(attached));
    const project = path.join(held.home, 'project folder');
    fs.mkdirSync(project);
    const conversations = [{ id: '6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d', cwd: project }];
    const codexWithOne = await codexServer(conversations);
    // On Windows the owner is the one its scheduled task starts, as a session of Codex would ask for it.
    const oldBridge = windows ? undefined : bridge(held, '--codex-owner', (codexWithOne.address() as net.AddressInfo).port);
    if (windows) {
      standIn(held, (codexWithOne.address() as net.AddressInfo).port);
      schtasks('/Run', '/TN', taskOf(attached));
      await until('the scheduled task did not start the owner', () => listening(held.port));
    }
    let waiting: Update | undefined;
    for (const deadline = Date.now() + 30000; ;) {
      waiting = await update(held, { entry: newerServer });
      if (waiting.instructions.join(' ').includes(project)) break;
      if (oldBridge) assert.equal(oldBridge.exitCode, null, 'the old bridge keeps running while a conversation is loaded');
      assert(Date.now() < deadline, 'the old bridge never reported its conversation: ' + JSON.stringify(waiting));
      await new Promise(resolve => setTimeout(resolve, 250));
    }
    assert.equal(waiting.state, 'needs_action');
    assert.equal(waiting.frontends[0].state, 'refused');
    assert.equal(waiting.frontends[0].error, 'Codex still has a conversation loaded on the old bridge');
    const observed = JSON.parse(execFileSync(process.execPath, [server, '--observe-codex-owner', '--config', held.config],
      { encoding: 'utf8', timeout: 15000 })) as { ownerPid: number; agents: Array<{ actor: string }> };
    if (oldBridge) assert.equal(observed.ownerPid, oldBridge.pid); else assert(alive(observed.ownerPid));
    assert(waiting.instructions.includes(`Codex: Still loaded: ${observed.agents[0].actor} (${project}).`), waiting.instructions.join(' '));
    assert.match(waiting.instructions.join(' '), /stays loaded while a Codex session has it open, and after that until its running turn ends/);
    assert.deepEqual(waiting.next.map(step => step.argv[0]), [process.execPath], 'nothing is offered to stop while a conversation is loaded');
    assertRegistered(held, server);

    // Codex's own server is gone: no conversation is loaded any more, but the bridge cannot
    // confirm that and waits. The refusal says so and holds the command that ends it.
    for (const client of codexWithOne.clients) client.terminate();
    codexWithOne.close();
    fs.rmSync(path.join(held.codexHome, 'fixture-daemon-running'));
    const orphaned = await update(held, { entry: newerServer });
    assert.equal(orphaned.frontends[0].state, 'refused');
    assert.equal(orphaned.frontends[0].error, 'The old bridge is still running without Codex\'s background server');
    assert(!orphaned.instructions.join(' ').includes('Still loaded'), 'what the bridge last read from a server that is gone is not reported as loaded');
    assert.deepEqual(orphaned.next[0], oldBridge ? { why: `Stop the old bridge (process ${oldBridge.pid})`, argv: ['kill', '-TERM', String(oldBridge.pid)] }
      : { why: `Stop the old bridge (process ${observed.ownerPid})`, argv: [system('taskkill.exe'), '/PID', String(observed.ownerPid), '/T', '/F'] });
    assert.equal(orphaned.next.length, 2);
    assertRegistered(held, server);
    assert(oldBridge ? oldBridge.exitCode === null : alive(observed.ownerPid), 'the command itself stops nothing');
    const stopped = spawnSync(orphaned.next[0].argv[0], orphaned.next[0].argv.slice(1), { windowsHide: true, timeout: 60000 });
    if (oldBridge) assert.equal(stopped.status, 0);
    if (oldBridge) assert.equal(await exited(oldBridge, 'the old bridge'), 143, 'the bridge ends through its own shutdown');
    else {
      await until('the command under "next" did not end the bridge', async () => !alive(observed.ownerPid) && !await listening(held.port));
      standIn(held, nativePort);
    }
    const freed = await update(held, { entry: newerServer });
    assert.equal(freed.state, 'moved', JSON.stringify(freed));
    assertRegistered(held, newerServer);

    if (windows) {
      // What that command does to a bridge at work: Windows ends the owner together with every process it started.
      const ended = await home('ended');
      const working = await setup(ended, ['--issuer', 'https://founder.example:2126']);
      assert.equal(working.state, 'installed', JSON.stringify(working));
      const busyCodex = await codexServer([{ id: '7a2c3d4e-5f60-4b7c-9d8e-0f1a2b3c4d5e', cwd: project }]);
      standIn(ended, (busyCodex.address() as net.AddressInfo).port);
      schtasks('/Run', '/TN', taskOf(working));
      await until('the scheduled task did not start the owner', () => listening(ended.port));
      const owner = observedOwner(ended);
      const host = headlessHost(owner);
      assert(host > 0, 'the owner runs under a console host without a window');
      let started: number[] = [];
      await until('the owner never started a process of its own', () => (started = family(owner)).length > 1, 60000);
      stopOwner(owner);
      await until('the command left the owner, its console host or a process it started: ' + [host, ...started].join(','),
        async () => ![host, ...started].some(alive) && !await listening(ended.port));
      for (const client of busyCodex.clients) client.terminate();
      busyCodex.close();
      standIn(ended, nativePort);

      // An owner nobody uses retires by itself, takes its console host with it, and its task can start it again.
      const lone = await home('unused-owner');
      const alone = await setup(lone, ['--issuer', 'https://founder.example:2126']);
      assert.equal(alone.state, 'installed', JSON.stringify(alone));
      standIn(lone, ((await codexServer([])).address() as net.AddressInfo).port);
      schtasks('/Run', '/TN', taskOf(alone));
      await until('the scheduled task did not start the owner', () => listening(lone.port));
      // Observe task exit independently of port probes or authenticated frontends.
      const unused = observedOwner(lone);
      const unusedHost = headlessHost(unused);
      assert(unusedHost > 0);
      await until('an owner without sessions or conversations did not retire by itself', () => !alive(unused) && !alive(unusedHost), 60000);
      schtasks('/Run', '/TN', taskOf(alone));
      await until('the task did not start the owner a second time', () => listening(lone.port));
      stopOwner(observedOwner(lone));
      await until('the owner did not end', async () => !await listening(lone.port));

      // A home outside every code page the console may use: Windows is asked for the task in a way that keeps
      // such a path, and the task it holds starts the owner from there.
      const farHome = await home('\uc9d1 \u65e5\u672c caf\u00e9');
      const far = await setup(farHome, ['--issuer', 'https://founder.example:2126']);
      assert.equal(far.state, 'installed', JSON.stringify(far));
      assert.equal((await setup(farHome)).state, 'already_installed');
      standIn(farHome, ((await codexServer([])).address() as net.AddressInfo).port);
      schtasks('/Run', '/TN', taskOf(far));
      await until('the scheduled task did not start the owner from a folder outside the code page', () => listening(farHome.port));
      stopOwner(observedOwner(farHome));
      await until('the owner did not end', async () => !await listening(farHome.port));
      // That Windows has no such task is an answer there too, and the command puts it back.
      schtasks('/Delete', '/TN', taskOf(far), '/F');
      const farAgain = await setup(farHome);
      assert.equal(farAgain.state, 'installed', JSON.stringify(farAgain));
      assert.deepEqual(farAgain.changed, [`registered the bridge's scheduled task ${taskOf(far)}`]);

      // The codex that npm installs is found through its shim.
      const viaShim = await home('npm-shim');
      const packaged = path.join(viaShim.bin, 'node_modules', '@openai', 'codex');
      fs.mkdirSync(path.join(packaged, 'bin'), { recursive: true });
      fs.writeFileSync(path.join(packaged, 'package.json'), '{"type":"module"}');
      fs.copyFileSync(codexArgv[1], path.join(packaged, 'bin', 'codex.js'));
      fs.copyFileSync(path.join(npm, 'codex.cmd'), path.join(viaShim.bin, 'codex.cmd'));
      const followed = await setup(viaShim, ['--issuer', 'https://founder.example:2126'], { codex: false });
      assert.equal(followed.state, 'installed', JSON.stringify(followed));
      assert.deepEqual((JSON.parse(fs.readFileSync(viaShim.config, 'utf8')) as { native: { codexArgv: string[] } }).native.codexArgv,
        [process.execPath, path.join(packaged, 'bin', 'codex.js')]);
      // A script that cannot be followed is named, and nothing later on PATH is used in its place.
      const viaWrapper = await home('wrapper');
      fs.copyFileSync(path.join(wrapped, 'codex.cmd'), path.join(viaWrapper.bin, 'codex.cmd'));
      const unfollowed = await setup(viaWrapper, ['--issuer', 'https://founder.example:2126'], { codex: false, env: { PATH: [viaWrapper.bin, viaShim.bin].join(';') } });
      assert.equal(unfollowed.state, 'needs_input', JSON.stringify(unfollowed));
      assert.equal(unfollowed.error, `The codex command at ${path.join(viaWrapper.bin, 'codex.cmd')} is a script this command cannot follow`);
      assert.deepEqual(unfollowed.next[0].argv.slice(-2), ['--codex-command', 'C:\\ABSOLUTE\\PATH\\codex.exe']);
      assert(!fs.existsSync(viaWrapper.configRoot));
      // Naming the real program is the way out.
      const named = await setup(viaWrapper, ['--issuer', 'https://founder.example:2126', '--codex-command', path.join(packaged, 'bin', 'codex.js')], { codex: false });
      assert.equal(named.state, 'installed', JSON.stringify(named));
      // So is naming the shim npm wrote: it is followed the same way as one found on PATH.
      const viaNamedShim = await home('named-shim');
      const shimNamed = await setup(viaNamedShim, ['--issuer', 'https://founder.example:2126', '--codex-command', path.join(viaShim.bin, 'codex.cmd')], { codex: false });
      assert.equal(shimNamed.state, 'installed', JSON.stringify(shimNamed));
      assert.deepEqual((JSON.parse(fs.readFileSync(viaNamedShim.config, 'utf8')) as { native: { codexArgv: string[] } }).native.codexArgv,
        [process.execPath, path.join(packaged, 'bin', 'codex.js')]);
      // No launcher is written on Windows.
      const unlaunched = await home('no-launcher');
      const declined = await setup(unlaunched, ['--issuer', 'https://founder.example:2126', '--command-entry', path.join(unlaunched.bin, 'codex.ps1')]);
      assert.equal(declined.state, 'refused', JSON.stringify(declined));
      assert.equal(declined.error, '--command-entry is not available on Windows yet');
      assert(!fs.existsSync(unlaunched.configRoot) && !fs.existsSync(path.join(unlaunched.bin, 'codex.ps1')));
    }

    // A Codex session that is open without a conversation of its own also keeps the bridge.
    const idle = await home('idle-session');
    assert.equal((await setup(idle, ['--issuer', 'https://founder.example:2126'])).state, 'installed');
    const emptyCodex = (await codexServer([])).address() as net.AddressInfo;
    const idleBridge = bridge(idle, '--codex-owner', emptyCodex.port);
    for (const deadline = Date.now() + 15000; !await new Promise<boolean>(resolve => {
      const probe = net.createConnection({ host: '127.0.0.1', port: idle.port });
      probe.once('connect', () => { probe.destroy(); resolve(true); });
      probe.once('error', () => resolve(false));
    });) {
      assert(Date.now() < deadline && idleBridge.exitCode === null, 'the bridge did not start listening');
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    const session = bridge(idle, '--codex', emptyCodex.port);
    let open: Update | undefined;
    for (const deadline = Date.now() + 30000; ;) {
      open = await update(idle, { entry: newerServer });
      if (open.frontends[0].error === 'A Codex session is still open on the old bridge') break;
      assert(Date.now() < deadline, 'the old bridge never reported an empty inventory: ' + JSON.stringify(open));
      await new Promise(resolve => setTimeout(resolve, 250));
    }
    assert.equal(open.frontends[0].state, 'refused');
    assert.match(open.instructions.join(' '), /no conversation is loaded in it.*Close every Codex session\. The bridge then stops by itself within a few seconds/);
    assert.deepEqual(open.next.map(step => step.argv[0]), [process.execPath]);
    assertRegistered(idle, server);
    // The session closes, the bridge retires by itself, and the same command moves the attachment.
    session.kill();
    await exited(session, 'the session\'s bridge process');
    assert.equal(await exited(idleBridge, 'the idle bridge'), 0);
    if (windows) standIn(idle, nativePort);
    const afterClose = await update(idle, { entry: newerServer });
    assert.equal(afterClose.state, 'moved', JSON.stringify(afterClose));
    assertRegistered(idle, newerServer);

    // Codex's background server does not come up: stopped before anything is registered.
    const broken = await home('daemon-broken');
    const failed = await setup(broken, ['--issuer', 'https://founder.example:2126'], { env: { CODEX_FIXTURE_DAEMON_BROKEN: '1' } });
    assert.equal(failed.state, 'failed');
    assert.match(failed.error!, /background server did not start/);
    assert.equal(failed.changedAnything, true, 'the grant and config were already written, and say so');
    assert.equal(toml(broken), '', 'nothing was registered with Codex');
    // The same command finishes the job once the cause is gone.
    const resumed = await setup(broken);
    assert.equal(resumed.state, 'installed', JSON.stringify(resumed));
    assertRegistered(broken, server);

    // Windows, a terminal that runs as administrator: Codex refuses to start its server from one.
    // Said in plain words with the way out, instead of as an unexpected error.
    const elevated = await home('administrator');
    const admin = await setup(elevated, ['--issuer', 'https://founder.example:2126'], { env: { CODEX_FIXTURE_DAEMON_ELEVATED: '1' } });
    assert.equal(admin.state, 'refused', JSON.stringify(admin));
    assert.equal(admin.error, 'Codex does not start its background server from an administrator terminal');
    assert.match(admin.instructions.join(' '), /from a terminal that was not started as administrator/);
    assert.deepEqual(admin.next[0].argv, [...codexArgv, 'app-server', 'daemon', 'start']);
    assert.equal(admin.next.length, 2);
    assert.equal(toml(elevated), '', 'nothing was registered with Codex');
    // Once the server runs, the same command finishes.
    const afterwards = await setup(elevated);
    assert.equal(afterwards.state, 'installed', JSON.stringify(afterwards));
    assertRegistered(elevated, server);
  }

  let failed = false;
  try {
    const fixtures = commandFixtures();
    if (!group || group === 'attachments') await attachments(fixtures.newerServer);
    if (!group || group === 'owners') await owners(fixtures);
  } catch (error) {
    failed = true;
    throw error;
  } finally {
    for (const child of children) if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
    for (const fake of servers) { for (const client of fake.clients) client.terminate(); fake.close(); }
    for (const listener of listeners) if (listener.listening) listener.close();
    for (const client of native.clients) client.terminate();
    native.close();
    sweep();
    // Windows keeps the folder of an owner it has just ended busy for a while.
    for (const deadline = Date.now() + 60000; ;) {
      try { fs.rmSync(base, { recursive: true, force: true }); break; } catch (error) {
        if (Date.now() < deadline) { await new Promise(resolve => setTimeout(resolve, 500)); continue; }
        // A case that already failed is what the run reports, not its leftovers.
        if (!failed) throw error;
        console.error(`could not remove ${base}: ${String(error)}`);
        break;
      }
    }
  }
  console.log(JSON.stringify({ codexA2aSetupIntegration: true, ...(group && { group }) }));
}

main().catch(error => { console.error(error); process.exitCode = 1; });
