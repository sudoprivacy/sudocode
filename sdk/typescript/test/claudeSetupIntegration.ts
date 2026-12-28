import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';

const root = path.resolve(__dirname, '../..');
const { splitShellWords, windowsCommandArgv } = require(path.join(root, 'dist/index.cjs')) as typeof import('../src/index');
const server = path.join(root, 'dist/server.cjs');
const claudeArgv = [process.execPath, path.join(root, 'test/fixtures/claude-setup-cli.mjs')];
const enrollArgv = [process.execPath, path.join(root, 'test/fixtures/nexus-enroll-initialize.mjs')];
const posix = process.platform !== 'win32';
/** What a request for the claude command ends with. */
const namedClaude = ['--claude-command', posix ? '/ABSOLUTE/PATH/claude' : 'C:\\ABSOLUTE\\PATH\\claude.exe'];
/** The files npm 10 writes on Windows for a command: one whose target is a script, and one whose target is a program. */
const npmShimHead = '@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n';
const npmScriptShim = (target: string): string => npmShimHead + '\r\nIF EXIST "%dp0%\\node.exe" (\r\n  SET "_prog=%dp0%\\node.exe"\r\n) ELSE (\r\n'
  + '  SET "_prog=node"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\n'
  + `endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & "%_prog%"  "%dp0%\\${target}" %*\r\n`;
const npmProgramShim = (target: string): string => npmShimHead + `"%dp0%\\${target}"   %*\r\n`;
const npmProgramShimPs1 = (target: string): string => '#!/usr/bin/env pwsh\n$basedir=Split-Path $MyInvocation.MyCommand.Definition -Parent\n\n$exe=""\n'
  + 'if ($PSVersionTable.PSVersion -lt "6.0" -or $IsWindows) {\n  $exe=".exe"\n}\n# Support pipeline input\nif ($MyInvocation.ExpectingInput) {\n'
  + `  $input | & "$basedir/${target}"   $args\n} else {\n  & "$basedir/${target}"   $args\n}\nexit $LASTEXITCODE\n`;
const digest = (file: string) => createHash('sha256').update(fs.readFileSync(file)).digest('hex');

interface Result {
  ok: boolean; frontend: string; state: string; changed: string[]; verified: string[]; notVerified: string[];
  instructions: string[]; next: Array<{ why: string; argv: string[] }>; changedAnything?: boolean; journal?: string; error?: string;
}

interface Home { home: string; claude: string; configRoot: string; env: Record<string, string>; global: string; settings: string; log: string }

/** A private home with its own Claude config folder. The config root has a
 * blank in its name so that every written command line must be quoted. */
function home(base: string, name: string, node = true): Home {
  const dir = path.join(base, name);
  const claude = path.join(dir, 'claude config');
  const configRoot = path.join(dir, 'a2a root');
  fs.mkdirSync(claude, { recursive: true, mode: 0o700 });
  if (node) {
    fs.mkdirSync(path.join(dir, 'node-data', 'agents'), { recursive: true });
    fs.mkdirSync(path.join(dir, '.nexus', 'run'), { recursive: true });
    fs.writeFileSync(path.join(dir, '.nexus', 'run', 'node.json'),
      JSON.stringify({ version: 1, endpoint: '127.0.0.1:2126', agents_dir: path.join(dir, 'node-data', 'agents') }));
  }
  const env: Record<string, string> = { HOME: dir, USERPROFILE: dir, CLAUDE_CONFIG_DIR: claude };
  for (const key of ['PATH', 'Path', 'SystemRoot', 'TEMP', 'TMP', 'TMPDIR']) if (process.env[key]) env[key] = process.env[key]!;
  return { home: dir, claude, configRoot, env, global: path.join(claude, '.claude.json'),
    settings: path.join(claude, 'settings.json'), log: path.join(claude, 'claude-cli.log') };
}

async function setup(target: Home, extra: string[] = [], options: { entry?: string; env?: Record<string, string>; seams?: boolean } = {}):
  Promise<{ code: number | null; result: Result }> {
  const argv = [options.entry ?? server, '--setup-claude', '--config-root', target.configRoot,
    ...(options.seams === false ? [] : ['--claude-argv', JSON.stringify(claudeArgv), '--nexus-enroll-argv', JSON.stringify(enrollArgv),
      '--scode', process.execPath]), ...extra];
  const child = spawn(process.execPath, argv, { env: { ...target.env, ...options.env }, shell: false, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
  let stdout = '', stderr = '';
  child.stdout.on('data', bytes => stdout += String(bytes));
  child.stderr.on('data', bytes => stderr += String(bytes));
  const [code] = await once(child, 'close');
  let result: Result;
  try { result = JSON.parse(stdout) as Result; } catch { throw new Error(`setup did not print one JSON object (exit ${code}): ${stdout}\n${stderr}`); }
  assert.equal(code, result.ok ? 0 : 1, 'the exit code follows ok');
  for (const key of ['changed', 'verified', 'notVerified', 'instructions', 'next'] as const) assert(Array.isArray(result[key]), `${key} is always a list`);
  return { code, result };
}

interface Update { ok: boolean; state: string; frontends: Result[]; instructions: string[]; next: Array<{ why: string; argv: string[] }>; error?: string }

/** What `scode a2a update` runs: move what setup attached, attach nothing new. */
async function update(target: Home, options: { entry?: string; env?: Record<string, string>; unset?: string[]; seams?: boolean; scode?: string; codexArgv?: string[] } = {}): Promise<Update> {
  const argv = [options.entry ?? server, '--update-attachments', '--config-root', target.configRoot,
    ...(options.codexArgv ? ['--codex-argv', JSON.stringify(options.codexArgv)] : []),
    ...(options.seams === false ? [] : ['--claude-argv', JSON.stringify(claudeArgv)]), ...(options.scode ? ['--scode', options.scode] : [])];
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
  assert.equal(result.ok, result.frontends.every(frontend => frontend.ok), 'ok means every attachment is in order');
  return result;
}

const calls = (target: Home): string[][] => fs.existsSync(target.log)
  ? fs.readFileSync(target.log, 'utf8').trim().split('\n').map(line => JSON.parse(line) as string[]) : [];

interface Hook { type: string; command: string; timeout?: number; asyncRewake?: boolean }
const hooksOf = (target: Home): Record<string, Array<{ hooks: Hook[] }>> =>
  (JSON.parse(fs.readFileSync(target.settings, 'utf8')) as { hooks: Record<string, Array<{ hooks: Hook[] }>> }).hooks;

function assertInstalled(target: Home, entry: string): void {
  const configFile = path.join(target.configRoot, 'claude', 'autojoin.json');
  assert.deepEqual(JSON.parse(fs.readFileSync(configFile, 'utf8')), { version: 2, mode: 'claude-autojoin',
    stateDirectory: path.join(target.configRoot, 'claude', 'sessions'), auditLog: path.join(target.configRoot, 'claude', 'network.jsonl'),
    enrollmentArgv: [process.execPath, entry, '--enroll-codex', '--config', path.join(target.configRoot, 'operator', 'operator.json')],
    peerPolicy: 'node-namespace' });
  const registered = (JSON.parse(fs.readFileSync(target.global, 'utf8')) as { mcpServers: Record<string, unknown> }).mcpServers.nexus_scode;
  assert.deepEqual(registered, { type: 'stdio', command: process.execPath, args: [entry, '--claude', '--config', configFile], env: {} });
  const bridge: Array<{ event: string; hook: Hook }> = [];
  for (const [event, groups] of Object.entries(hooksOf(target))) {
    for (const group of groups) for (const hook of group.hooks) if (/--claude-(watch|deliver)/.test(hook.command)) bridge.push({ event, hook });
  }
  assert.deepEqual(bridge.map(item => item.event).sort(), ['CwdChanged', 'FileChanged', 'SessionStart'], 'exactly the three bridge hooks');
  for (const { event, hook } of bridge) {
    const flag = event === 'FileChanged' ? '--claude-deliver' : '--claude-watch';
    assert.deepEqual(splitShellWords(hook.command), [process.execPath, entry, flag, '--config', configFile],
      'the written command line splits back into the exact argv, blanks included');
    assert.equal(hook.type, 'command');
    assert.equal(hook.asyncRewake, event === 'FileChanged' ? true : undefined, 'only the delivery hook wakes an idle session');
    assert.equal(hook.timeout, event === 'FileChanged' ? 60 : 30);
  }
}

async function main(): Promise<void> {
  assert.deepEqual(splitShellWords(`/a/node '/b c/server.cjs' --claude-watch --config "/d e/x.json"`),
    ['/a/node', '/b c/server.cjs', '--claude-watch', '--config', '/d e/x.json']);
  assert.deepEqual(splitShellWords(`'it'\\''s' ""  tail`), ["it's", '', 'tail']);

  // Node reports a started script by its real path, which is what setup registers.
  const base = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), 'claude-setup-')));
  try {
    // A machine without a Nexus node: told what is missing, and nothing is created.
    const bare = home(base, 'bare', false);
    const noNode = await setup(bare, ['--issuer', 'https://founder.example:2126', '--caller-argv', JSON.stringify(['scode', 'a2a', 'setup', 'claude'])]);
    assert.equal(noNode.result.state, 'needs_input');
    assert.equal(noNode.result.changedAnything, false);
    assert.match(noNode.result.instructions.join(' '), /Join this machine to the Nexus cluster first/);
    assert.deepEqual(noNode.result.next[0].argv, ['scode', 'a2a', 'setup', 'claude', '--node-data-dir', '/ABSOLUTE/NODE/DATA'],
      'the next command repeats what the caller typed, plus the flag to fill');
    assert(!fs.existsSync(bare.configRoot) && !fs.existsSync(bare.global) && !fs.existsSync(bare.settings) && !calls(bare).length);

    // A new machine with a node but no grant yet: the issuer is asked for once.
    const fresh = home(base, 'fresh');
    const noIssuer = await setup(fresh);
    assert.equal(noIssuer.result.state, 'needs_input');
    assert.deepEqual(noIssuer.result.next[0].argv.slice(-2), ['--issuer', 'https://HOST:2126']);
    assert.deepEqual(noIssuer.result.next[0].argv.slice(0, 3), [process.execPath, server, '--setup-claude']);
    assert(!fs.existsSync(fresh.configRoot) && !fs.existsSync(fresh.global) && !calls(fresh).length, 'a missing input writes nothing');

    // The whole setup in one command.
    const first = await setup(fresh, ['--issuer', 'https://founder.example:2126']);
    assert.equal(first.result.state, 'installed', JSON.stringify(first.result));
    assert.equal(first.result.frontend, 'claude');
    assert(first.result.verified.includes('configured mailbox profile 2 (scode_send, scode_agent_list)'));
    assert.equal(first.result.changed.length, 5, 'grant, operator record, bridge config, MCP entry, hooks');
    assert.match(first.result.instructions[0], /Start a new Claude Code session/);
    assert.match(first.result.notVerified.join(' '), /No Claude Code session was started/);
    assertInstalled(fresh, server);
    const grant = JSON.parse(fs.readFileSync(path.join(fresh.configRoot, 'operator', 'node-grant.json'), 'utf8')) as Record<string, unknown>;
    assert.equal(grant.endpoint, 'https://founder.example:2126');
    assert.equal(grant.nodeDataDirectory, path.join(fresh.home, 'node-data'), 'the node data folder comes from the node record');
    const operator = JSON.parse(fs.readFileSync(path.join(fresh.configRoot, 'operator', 'operator.json'), 'utf8')) as { nexusArgv: string[]; scode: { scodeArgv: string[] } };
    assert.deepEqual(operator.nexusArgv, [...enrollArgv, '--grant', path.join(fresh.configRoot, 'operator', 'node-grant.json')]);
    assert.deepEqual(operator.scode.scodeArgv, [process.execPath, '--allowedTools', 'agent_list', '--allowedTools', 'send', 'acp']);
    assert.deepEqual(calls(fresh).map(call => call.slice(0, 2)), [['mcp', 'add-json']], 'one registration, and never `mcp get`');
    if (posix) assert.equal(fs.statSync(fresh.settings).mode & 0o777, 0o600);
    const journal = fs.readFileSync(first.result.journal!, 'utf8').trim().split('\n').map(line => JSON.parse(line) as { step: string });
    assert.deepEqual(journal.map(line => line.step), ['grant', 'operator', 'config', 'claude-cli', 'hooks', 'done']);

    // Running it again is the check: nothing changes, nothing is called.
    const before = [fresh.global, fresh.settings, path.join(fresh.configRoot, 'claude', 'autojoin.json')].map(digest);
    const again = await setup(fresh);
    assert.equal(again.result.state, 'already_installed');
    assert.deepEqual(again.result.changed, []);
    assert.deepEqual([fresh.global, fresh.settings, path.join(fresh.configRoot, 'claude', 'autojoin.json')].map(digest), before);
    assert.equal(calls(fresh).length, 1);

    // Updating a recovery installation retains the original tool and tokens.
    const profilePath = path.join(fresh.configRoot, 'claude', 'autojoin.json');
    const freshBytes = fs.readFileSync(profilePath);
    const recovery = { ...JSON.parse(freshBytes.toString()), version: 1 };
    fs.writeFileSync(profilePath, JSON.stringify(recovery));
    assert.equal((await setup(fresh)).result.state, 'already_installed');
    assert.deepEqual(JSON.parse(fs.readFileSync(profilePath, 'utf8')), recovery);
    fs.writeFileSync(profilePath, freshBytes);

    // A different issuer for the same config root is refused, not rewritten.
    const otherIssuer = await setup(fresh, ['--issuer', 'https://elsewhere.example:2126']);
    assert.equal(otherIssuer.result.state, 'refused');
    assert.equal(otherIssuer.result.changedAnything, false);
    assert.deepEqual([fresh.global, fresh.settings].map(digest), before.slice(0, 2));

    // The same command from a newer SDK moves its own install and keeps the identities folder.
    const newer = path.join(base, 'newer sdk', 'dist');
    fs.mkdirSync(newer, { recursive: true });
    for (const name of ['server.cjs', 'index.cjs']) fs.copyFileSync(path.join(root, 'dist', name), path.join(newer, name));
    const newerServer = path.join(newer, 'server.cjs');
    // A matching registration alone cannot identify the mailbox. Exercise
    // both setup and a package move with a different binding or issuer.
    const guarded = home(base, 'guarded');
    assert.equal((await setup(guarded, ['--issuer', 'https://founder.example:2126'])).result.state, 'installed');
    const guardedFile = path.join(guarded.configRoot, 'claude', 'autojoin.json');
    const guardedProfile = JSON.parse(fs.readFileSync(guardedFile, 'utf8'));
    const elsewhere = path.join(guarded.home, 'original sessions');
    fs.mkdirSync(path.join(elsewhere, 'bindings'), { recursive: true });
    const bindingFile = path.join(elsewhere, 'bindings', 'kept.json');
    fs.writeFileSync(bindingFile, '{"actor":"claude-original"}');
    const guardedFiles = [guardedFile, guarded.global, guarded.settings, bindingFile,
      path.join(guarded.configRoot, 'setup.jsonl'), path.join(guarded.configRoot, 'claude', 'attachment.json')];
    for (const drift of [
      { stateDirectory: elsewhere, version: 1 }, { stateDirectory: elsewhere },
      { enrollmentArgv: [...guardedProfile.enrollmentArgv.slice(0, -1), path.join(guarded.home, 'different operator.json')] },
      { mode: 'codex-autojoin' }, { peerPolicy: 'allowlist' },
    ]) {
      fs.writeFileSync(guardedFile, JSON.stringify({ ...guardedProfile, ...drift }));
      const untouched = guardedFiles.map(digest);
      const attempted = await setup(guarded);
      assert.equal(attempted.result.state, 'refused', 'setup must preserve a different mailbox binding: ' + JSON.stringify(attempted.result));
      assert.equal(attempted.result.changedAnything, false);
      assert.deepEqual(guardedFiles.map(digest), untouched);
      const moving = await update(guarded, { entry: newerServer });
      assert.equal(moving.state, 'needs_action');
      assert.equal(moving.frontends[0].state, 'refused');
      assert.equal(moving.frontends[0].changedAnything, false);
      assert.deepEqual(guardedFiles.map(digest), untouched);
      assert.equal(calls(guarded).length, 1);
    }
    console.log('PASS Claude setup and update preserve foreign mailbox bindings, operator and policy');
    // A valid move replaces the launching programs only. In particular an
    // existing v1 recovery profile must not silently turn into a v2 profile.
    const retainedProfile = { ...guardedProfile, version: 1, auditLog: path.join(guarded.home, 'private-audit.jsonl') };
    fs.writeFileSync(guardedFile, JSON.stringify(retainedProfile));
    const migrated = await update(guarded, { entry: newerServer });
    assert.equal(migrated.state, 'moved');
    assert(migrated.frontends[0].verified.includes('configured mailbox profile 1 (scode_inbox, scode_send, scode_agent_list)'));
    assert.deepEqual(JSON.parse(fs.readFileSync(guardedFile, 'utf8')),
      { ...retainedProfile, enrollmentArgv: [process.execPath, newerServer, ...retainedProfile.enrollmentArgv.slice(2)] });

    // Recreating a missing grant awaits a child. A concurrent change of
    // mailbox profile in that interval wins over setup's initial snapshot.
    const concurrent = JSON.stringify({ ...retainedProfile, version: 2 });
    const grantWriter = path.join(guarded.home, 'during-enrollment.mjs');
    fs.writeFileSync(grantWriter, "import fs from 'node:fs';\n"
      + "fs.writeFileSync(" + JSON.stringify(guardedFile) + ", " + JSON.stringify(concurrent) + ");\n"
      + "fs.writeFileSync(process.argv[process.argv.indexOf('--grant') + 1], '{}', { flag: 'wx' });\n");
    fs.renameSync(path.join(guarded.configRoot, 'operator', 'node-grant.json'), path.join(guarded.home, 'saved-grant'));
    const racing = await setup(guarded, ['--issuer', 'https://founder.example:2126',
      '--nexus-enroll-argv', JSON.stringify([process.execPath, grantWriter]), '--scode', process.execPath,
      '--claude-argv', JSON.stringify(claudeArgv)], { seams: false });
    assert.equal(racing.result.state, 'refused');
    assert.match(racing.result.error!, /profile changed during setup/);
    assert.equal(fs.readFileSync(guardedFile, 'utf8'), concurrent);
    assert.equal(racing.result.changed.length, 1);
    assert.match(racing.result.changed[0], /created enrollment grant/);
    assert.equal(calls(guarded).length, 3);
    console.log('PASS package move preserves the recovery profile and concurrent profile changes stop the next setup');

    // Both attachments use the same operator check. A hand-made Codex
    // profile under a setup path must not be adopted by a package update.
    // No grant or running owner is needed for this preflight.
    const foreignCodex = home(base, 'foreign-codex');
    const codexFile = path.join(foreignCodex.configRoot, 'codex', 'runtime.json');
    const codexArgv = [process.execPath, path.join(root, 'test/fixtures/codex-a2a-setup-cli.mjs')];
    const codexHome = path.join(foreignCodex.home, 'codex-home');
    fs.mkdirSync(codexHome);
    const env = { ...foreignCodex.env, CODEX_HOME: codexHome };
    execFileSync(process.execPath, [server, '--init-codex', '--config', codexFile, '--native-argv', JSON.stringify(codexArgv),
      '--enrollment', JSON.stringify(retainedProfile.enrollmentArgv), '--peers', '[]'], { env, windowsHide: true });
    execFileSync(process.execPath, [...codexArgv.slice(1), 'mcp', 'add', 'nexus_scode', '--env', 'CODEX_HOME=' + codexHome,
      '--', process.execPath, server, '--codex', '--config', codexFile], { env, windowsHide: true });
    const codexFiles = [codexFile, path.join(codexHome, 'config.toml'), path.join(codexHome, 'codex-cli.log')];
    const ownedElsewhere = codexFiles.map(digest);
    const wrongOwner = await update(foreignCodex, { env, entry: newerServer, codexArgv });
    assert.equal(wrongOwner.state, 'needs_action');
    assert.equal(wrongOwner.frontends[0].state, 'refused');
    assert.match(wrongOwner.frontends[0].error!, /different attachment/);
    assert.deepEqual(codexFiles.map(digest), ownedElsewhere);
    assert(!fs.existsSync(path.join(foreignCodex.configRoot, 'setup.jsonl')));
    console.log('PASS Codex update refused a different enrollment operator before changing the attachment');
    const moved = await setup(fresh, [], { entry: newerServer });
    assert.equal(moved.result.state, 'moved_to_this_sdk', JSON.stringify(moved.result));
    assert.match(moved.result.changed.join('\n'), /moved the "nexus_scode" MCP entry[^\n]*\nmoved the three A2A hooks in /, 'a move is not reported as an addition');
    assertInstalled(fresh, newerServer);
    assert.deepEqual(calls(fresh).slice(1).map(call => call.slice(0, 2)), [['mcp', 'remove'], ['mcp', 'add-json']]);
    assert.equal((await setup(fresh, [], { entry: newerServer })).result.state, 'already_installed');

    // An update moves what setup attached, and nothing else. On a machine where
    // nothing was set up it creates nothing.
    const clean = home(base, 'never-set-up');
    const nothing = await update(clean);
    assert.equal(nothing.state, 'up_to_date');
    assert.deepEqual(nothing.frontends, []);
    assert.match(nothing.instructions.join(' '), /Nothing is attached/);
    assert(!fs.existsSync(clean.configRoot) && !fs.existsSync(clean.global) && !fs.existsSync(clean.settings) && !calls(clean).length);

    // After an scode update: the attachment an older package made is moved, and its identities stay.
    const updating = home(base, 'updating');
    assert.equal((await setup(updating, ['--issuer', 'https://founder.example:2126'])).result.state, 'installed');
    const identity = path.join(updating.configRoot, 'claude', 'sessions', 'bindings', 'session.json');
    fs.mkdirSync(path.dirname(identity), { recursive: true });
    fs.writeFileSync(identity, '{"actor":"claude-kept"}');
    // Setup recorded which Claude folder it attached and through which command, so the update
    // finds both from a shell that selects neither.
    const record = path.join(updating.configRoot, 'claude', 'attachment.json');
    assert.deepEqual(JSON.parse(fs.readFileSync(record, 'utf8')), { version: 1, home: updating.claude, command: claudeArgv });
    const updated = await update(updating, { entry: newerServer, unset: ['CLAUDE_CONFIG_DIR'] });
    assert.equal(updated.state, 'moved', JSON.stringify(updated));
    assert(!fs.existsSync(path.join(updating.home, '.claude.json')) && !fs.existsSync(path.join(updating.home, '.claude')),
      'the default Claude folder of the caller\'s shell is not touched');
    assert.equal(updated.frontends.length, 1);
    assert.equal(updated.frontends[0].state, 'moved_to_this_sdk');
    assert.deepEqual(updated.instructions, ['Claude Code: Restart the Claude Code sessions that are open: until then they keep the bridge they started with. '
      + 'New sessions use this one, and every session keeps its agent name.'], 'one line, naming the program: this attachment was already in use');
    assertInstalled(updating, newerServer);
    assert.equal(fs.readFileSync(identity, 'utf8'), '{"actor":"claude-kept"}');
    assert.deepEqual(calls(updating).slice(1).map(call => call.slice(0, 2)), [['mcp', 'remove'], ['mcp', 'add-json']]);
    const settled = await update(updating, { entry: newerServer });
    assert.equal(settled.state, 'up_to_date');
    assert.equal(settled.frontends[0].state, 'already_installed');
    assert.equal(calls(updating).length, 3, 'an update with nothing to move calls nothing');

    // An attachment made before that record existed is found through the caller's shell, and recorded then.
    fs.rmSync(record);
    const newest = path.join(base, 'newest sdk', 'dist');
    fs.mkdirSync(newest, { recursive: true });
    for (const name of ['server.cjs', 'index.cjs']) fs.copyFileSync(path.join(root, 'dist', name), path.join(newest, name));
    const newestServer = path.join(newest, 'server.cjs');
    const backfilled = await update(updating, { entry: newestServer });
    assert.equal(backfilled.state, 'moved', JSON.stringify(backfilled));
    assertInstalled(updating, newestServer);
    assert.deepEqual(JSON.parse(fs.readFileSync(record, 'utf8')), { version: 1, home: updating.claude, command: claudeArgv });

    // An update from a shell without claude on PATH uses the command the attachment was made through.
    const offPath = { seams: false, env: { PATH: updating.home, Path: updating.home } };
    const remembered = await update(updating, { ...offPath, entry: server });
    assert.equal(remembered.state, 'moved', JSON.stringify(remembered));
    assertInstalled(updating, server);
    // Setup itself still asks for it: only an update works from what was recorded.
    assert.equal((await setup(updating, [], offPath)).result.state, 'needs_input');
    // An attachment made before the command was recorded asks for it, by the update command's own flag.
    fs.writeFileSync(record, JSON.stringify({ version: 1, home: updating.claude }));
    const unreachable = await update(updating, { ...offPath, entry: newestServer });
    assert.equal(unreachable.state, 'needs_action');
    assert.equal(unreachable.frontends[0].state, 'needs_input');
    assert.deepEqual(unreachable.next[0].argv.slice(-2), namedClaude);
    assert.deepEqual(unreachable.next[0].argv.slice(0, 3), [process.execPath, newestServer, '--update-attachments']);
    assertInstalled(updating, server);

    // The bridge has to match the scode the attached agents run. Another scode on
    // the machine leaves the attachment alone and names the one to update.
    const twoScodes = home(base, 'update-other-scode');
    assert.equal((await setup(twoScodes, ['--issuer', 'https://founder.example:2126'])).result.state, 'installed');
    const attachedBefore = [twoScodes.global, twoScodes.settings, path.join(twoScodes.configRoot, 'claude', 'autojoin.json')].map(digest);
    const foreignScode = await update(twoScodes, { entry: newerServer, scode: claudeArgv[1] });
    assert.equal(foreignScode.ok, true);
    assert.equal(foreignScode.state, 'other_scode', JSON.stringify(foreignScode));
    assert.deepEqual(foreignScode.frontends, []);
    assert.deepEqual(foreignScode.next, [{ why: 'Update the scode the attached agents run', argv: [process.execPath, 'update'] }]);
    assert.deepEqual([twoScodes.global, twoScodes.settings, path.join(twoScodes.configRoot, 'claude', 'autojoin.json')].map(digest), attachedBefore);
    assert.equal(calls(twoScodes).length, 1);
    // The same scode under another name is the same scode.
    const alias = path.join(twoScodes.home, posix ? 'scode-alias' : 'scode-alias.exe');
    if (posix) fs.symlinkSync(process.execPath, alias);
    const sameScode = await update(twoScodes, { entry: newerServer, scode: posix ? alias : process.execPath });
    assert.equal(sameScode.state, 'moved', JSON.stringify(sameScode));
    assertInstalled(twoScodes, newerServer);

    // A scode that is gone is named, with the way to choose another.
    const agentRecordFile = path.join(twoScodes.configRoot, 'operator', 'operator.json');
    const agentRecord = JSON.parse(fs.readFileSync(agentRecordFile, 'utf8')) as { scode: { scodeArgv: string[] } };
    agentRecord.scode.scodeArgv[0] = path.join(twoScodes.home, 'removed-scode');
    fs.writeFileSync(agentRecordFile, JSON.stringify(agentRecord));
    const missingScode = await update(twoScodes, { entry: server, scode: process.execPath });
    assert.equal(missingScode.state, 'other_scode');
    assert.deepEqual(missingScode.next, []);
    assert.match(missingScode.instructions.join(' '), /That file does not exist\. To choose another scode, move .*operator\.json aside and run the setup command again/);
    assertInstalled(twoScodes, newerServer);

    // An attachment the user removed is not put back, and one replaced by hand is left alone.
    for (const kind of ['removed', 'replaced'] as const) {
      const gone = home(base, 'update-' + kind);
      assert.equal((await setup(gone, ['--issuer', 'https://founder.example:2126'])).result.state, 'installed');
      fs.writeFileSync(gone.global, JSON.stringify(kind === 'removed' ? { mcpServers: {} } : { mcpServers: { nexus_scode: { type: 'stdio',
        command: '/usr/bin/node', args: ['/old/server.cjs', '--claude', '--config', '/hand/made/autojoin.json'], env: {} } } }));
      fs.writeFileSync(gone.settings, JSON.stringify({ theme: 'dark' }));
      const kept = [gone.global, gone.settings, path.join(gone.configRoot, 'claude', 'autojoin.json')].map(digest);
      const left = await update(gone, { entry: newerServer });
      assert.equal(left.ok, true);
      assert.equal(left.state, 'up_to_date', JSON.stringify(left));
      assert.equal(left.frontends[0].state, 'not_attached');
      assert.match(left.instructions.join(' '), kind === 'removed' ? /nothing to move/ : /was not made by this command, so it was left as it is/);
      assert.deepEqual([gone.global, gone.settings, path.join(gone.configRoot, 'claude', 'autojoin.json')].map(digest), kept);
      assert.equal(calls(gone).length, 1, 'only the original registration ever called claude');
    }

    // An update recreates nothing: a missing grant is reported with the command that restores it.
    const damaged = home(base, 'update-no-grant');
    assert.equal((await setup(damaged, ['--issuer', 'https://founder.example:2126'])).result.state, 'installed');
    const grantFile = path.join(damaged.configRoot, 'operator', 'node-grant.json');
    fs.rmSync(grantFile);
    const untouched = [damaged.global, damaged.settings].map(digest);
    const stopped = await update(damaged, { entry: newerServer });
    assert.equal(stopped.state, 'needs_action');
    assert.equal(stopped.frontends[0].state, 'needs_input');
    assert.match(stopped.frontends[0].error!, /enrollment grant or operator record of this attachment is missing/);
    assert.match(stopped.instructions.join(' '), /Run the setup command for Claude Code again/);
    assert(!fs.existsSync(grantFile), 'no grant was requested');
    assert.deepEqual([damaged.global, damaged.settings].map(digest), untouched);

    // The user's own settings and hooks are kept, with their indentation and mode.
    const lived = home(base, 'lived-in');
    const own = { theme: 'dark', env: { A: '1' }, hooks: {
      SessionStart: [{ hooks: [{ type: 'command', command: 'echo started' }] }],
      PreToolUse: [{ matcher: 'Bash', hooks: [{ type: 'command', command: 'echo before' }] }] } };
    const original = JSON.stringify(own, null, 4);
    fs.writeFileSync(lived.settings, original, { mode: 0o640 });
    fs.writeFileSync(lived.global, JSON.stringify({ numStartups: 7, mcpServers: { other: { type: 'stdio', command: '/bin/other', args: [] } } }));
    const merged = await setup(lived, ['--issuer', 'https://founder.example:2126']);
    assert.equal(merged.result.state, 'installed', JSON.stringify(merged.result));
    assertInstalled(lived, server);
    const text = fs.readFileSync(lived.settings, 'utf8');
    const kept = JSON.parse(text) as typeof own;
    assert.equal(kept.theme, 'dark');
    assert.deepEqual(kept.env, { A: '1' });
    assert.deepEqual(kept.hooks.PreToolUse, own.hooks.PreToolUse);
    assert.deepEqual(kept.hooks.SessionStart[0], own.hooks.SessionStart[0], 'the user\'s own hook stays first');
    assert.match(text, /^\{\n {4}"theme"/, 'four-space indentation kept');
    assert(!text.endsWith('\n'), 'no trailing newline was added to a file that had none');
    if (posix) assert.equal(fs.statSync(lived.settings).mode & 0o777, 0o640);
    const backups = fs.readdirSync(path.join(lived.configRoot, 'claude', 'backups'));
    assert.equal(backups.length, 1);
    assert.equal(fs.readFileSync(path.join(lived.configRoot, 'claude', 'backups', backups[0]), 'utf8'), original);
    const globalAfter = JSON.parse(fs.readFileSync(lived.global, 'utf8')) as { numStartups: number; mcpServers: Record<string, unknown> };
    assert.equal(globalAfter.numStartups, 7);
    assert(globalAfter.mcpServers.other, 'other MCP servers are untouched');

    // An attachment this command did not make is refused with the way out, and nothing is written.
    for (const kind of ['entry', 'hook'] as const) {
      const foreign = home(base, 'foreign-' + kind);
      if (kind === 'entry') {
        fs.writeFileSync(foreign.global, JSON.stringify({ mcpServers: { nexus_scode: { type: 'stdio', command: '/usr/bin/node',
          args: ['/old/server.cjs', '--claude', '--config', '/hand/made/autojoin.json'], env: {} } } }));
      } else {
        fs.writeFileSync(foreign.settings, JSON.stringify({ hooks: { FileChanged: [{ hooks: [{ type: 'command', asyncRewake: true,
          command: '/usr/bin/node /old/server.cjs --claude-deliver --config /hand/made/autojoin.json' }] }] } }));
      }
      const file = kind === 'entry' ? foreign.global : foreign.settings;
      const bytes = digest(file);
      const refused = await setup(foreign, ['--issuer', 'https://founder.example:2126']);
      assert.equal(refused.result.state, 'refused', JSON.stringify(refused.result));
      assert.equal(refused.result.changedAnything, false);
      assert.match(refused.result.instructions.join(' '), /delete every hook entry whose command contains --claude-watch or --claude-deliver/);
      assert.deepEqual(refused.result.next[0].argv, [...claudeArgv, 'mcp', 'remove', 'nexus_scode', '-s', 'user']);
      assert.equal(digest(file), bytes);
      assert(!fs.existsSync(foreign.configRoot) && !calls(foreign).length, 'refused before the grant, the config or any claude call');
    }

    // Failures say what happened and whether anything was changed.
    const noTool = home(base, 'enroll-fails');
    const failed = await setup(noTool, ['--issuer', 'https://founder.example:2126'], { env: { NEXUS_FIXTURE_FAIL: '1' } });
    assert.equal(failed.result.state, 'failed');
    assert.match(failed.result.error!, /node certificate names another Node/);
    assert.equal(failed.result.changedAnything, false);
    assert(!fs.existsSync(noTool.global) && !fs.existsSync(noTool.settings));

    const silent = home(base, 'claude-ignores-add');
    const unregistered = await setup(silent, ['--issuer', 'https://founder.example:2126'], { env: { CLAUDE_FIXTURE_DROP_ADD: '1' } });
    assert.equal(unregistered.result.state, 'failed', 'an exit code of 0 is not taken as proof: the entry is read back');
    assert.match(unregistered.result.error!, /read back/);
    assert.equal(unregistered.result.changedAnything, true);
    assert(!fs.existsSync(silent.settings), 'hooks are not installed for an entry that is not there');
    // Running the same command again finishes the job.
    const resumed = await setup(silent);
    assert.equal(resumed.result.state, 'installed', JSON.stringify(resumed.result));
    assertInstalled(silent, server);

    // Without the test seams: no `claude` on PATH is a clear request, not a crash.
    const noClaude = home(base, 'no-claude');
    const missing = await setup(noClaude, ['--issuer', 'https://founder.example:2126'], { seams: false, env: { PATH: noClaude.home, Path: noClaude.home } });
    assert.equal(missing.result.state, 'needs_input');
    assert.deepEqual(missing.result.next[0].argv.slice(-2), namedClaude);

    if (!posix) {
      const seams = ['--issuer', 'https://founder.example:2126', '--nexus-enroll-argv', JSON.stringify(enrollArgv), '--scode', process.execPath];
      // Claude Code as npm installs it: found through its shim on PATH, and started through the script the shim names.
      const viaShim = home(base, 'npm-shim');
      const npm = path.join(viaShim.home, 'npm');
      const packaged = path.join(npm, 'node_modules', '@anthropic-ai', 'claude-code');
      fs.mkdirSync(packaged, { recursive: true });
      fs.writeFileSync(path.join(packaged, 'package.json'), '{"type":"module"}');
      fs.copyFileSync(claudeArgv[1], path.join(packaged, 'cli.js'));
      fs.writeFileSync(path.join(npm, 'claude.cmd'), npmScriptShim('node_modules\\@anthropic-ai\\claude-code\\cli.js'));
      const followed = await setup(viaShim, seams, { seams: false, env: { PATH: npm, Path: npm } });
      assert.equal(followed.result.state, 'installed', JSON.stringify(followed.result));
      assertInstalled(viaShim, server);
      assert.deepEqual(calls(viaShim).map(call => call.slice(0, 2).join(' ')), ['mcp add-json']);
      assert.deepEqual(JSON.parse(fs.readFileSync(path.join(viaShim.configRoot, 'claude', 'attachment.json'), 'utf8')),
        { version: 1, home: viaShim.claude, command: [process.execPath, path.join(packaged, 'cli.js')] });
      // A script that is not such a shim is named, and no claude later on PATH is used in its place.
      const viaWrapper = home(base, 'wrapper');
      const wrapped = path.join(viaWrapper.home, 'bin');
      fs.mkdirSync(wrapped);
      fs.writeFileSync(path.join(wrapped, 'claude.cmd'), '@echo off\r\ncall "%~dp0..\\tools\\claude.cmd" %*\r\n');
      const both = [wrapped, npm].join(';');
      const unfollowed = await setup(viaWrapper, seams, { seams: false, env: { PATH: both, Path: both } });
      assert.equal(unfollowed.result.state, 'needs_input', JSON.stringify(unfollowed.result));
      assert.equal(unfollowed.result.error, `The claude command at ${path.join(wrapped, 'claude.cmd')} is a script this command cannot follow`);
      assert.deepEqual(unfollowed.result.next[0].argv.slice(-2), namedClaude);
      assert(!fs.existsSync(viaWrapper.configRoot) && !fs.existsSync(viaWrapper.log), 'nothing was written and nothing was started');
      // Naming the shim, or the script itself, is the way out.
      for (const named of [path.join(npm, 'claude.cmd'), path.join(packaged, 'cli.js')]) {
        const target = home(base, 'named-' + path.extname(named).slice(1));
        const attached = await setup(target, [...seams, '--claude-command', named], { seams: false, env: { PATH: wrapped, Path: wrapped } });
        assert.equal(attached.result.state, 'installed', JSON.stringify(attached.result));
        assertInstalled(target, server);
      }
    }

    // A shim npm wrote for a program, as opposed to a script, starts that program: the same rule on every system.
    const programs = path.join(base, 'npm programs');
    const program = path.join(programs, 'node_modules', '@anthropic-ai', 'claude-code', 'bin', 'claude.exe');
    fs.mkdirSync(path.dirname(program), { recursive: true });
    fs.writeFileSync(program, 'MZ');
    fs.writeFileSync(path.join(programs, 'claude.cmd'), npmProgramShim('node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe'));
    fs.writeFileSync(path.join(programs, 'claude.ps1'), npmProgramShimPs1('node_modules/@anthropic-ai/claude-code/bin/claude.exe'));
    assert.deepEqual(windowsCommandArgv(path.join(programs, 'claude.cmd')), [program]);
    assert.deepEqual(windowsCommandArgv(path.join(programs, 'claude.ps1')), [program]);
    // One that passes arguments of its own is not such a shim: following it would drop them.
    fs.writeFileSync(path.join(programs, 'own.cmd'), npmShimHead + '"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe" --profile work %*\r\n');
    fs.writeFileSync(path.join(programs, 'own.ps1'), '& "$basedir/node_modules/@anthropic-ai/claude-code/bin/claude.exe" --profile work $args\n');
    for (const own of ['own.cmd', 'own.ps1']) assert.equal(windowsCommandArgv(path.join(programs, own)), undefined, own + ': a script with arguments of its own is not followed');
    // And a shim whose program is gone is not used.
    fs.rmSync(program);
    assert.equal(windowsCommandArgv(path.join(programs, 'claude.cmd')), undefined);
  } finally {
    fs.rmSync(base, { recursive: true, force: true });
  }
  console.log(JSON.stringify({ claudeSetupIntegration: true }));
}

main().catch(error => { console.error(error); process.exitCode = 1; });
