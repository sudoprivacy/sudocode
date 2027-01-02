import { existsSync, lstatSync, mkdirSync, readFileSync, realpathSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import * as path from 'node:path';
import { atomicWrite, shellWord } from './a2aSetup';
import { identifier, readBinding } from './codexBindings';

const windows = process.platform === 'win32';
/** Codex waits for this hook in every turn. Its `systemMessage` shows in the
 * window without a turn and without entering the model's history. Windows needs
 * about 0.3 s to start the shell, so there it runs after the reply. */
const EVENT = windows ? 'Stop' : 'UserPromptSubmit';
/** Seconds. Codex shows an error when a hook runs out of time, and a first
 * PowerShell start on a busy Windows machine has taken 30 s. */
const TIMEOUT = windows ? 60 : 5;
const SCRIPT = windows ? 'stuck-notice.cmd' : 'stuck-notice.sh';

/** Print the notice for a conversation whose enrollment outcome is unknown,
 * once per enrollment operation. Anything unreadable prints nothing: a notice
 * must never hold up a prompt. */
export function codexNotice(configFile: string, input: string, print: (output: string) => void): void {
  try {
    const { session_id: threadId } = JSON.parse(input) as { session_id?: unknown };
    const { stateDirectory } = JSON.parse(readFileSync(configFile, 'utf8')) as { stateDirectory?: unknown };
    if (!identifier(threadId) || typeof stateDirectory !== 'string' || !path.isAbsolute(stateDirectory)) return;
    const binding = readBinding(stateDirectory, `${threadId}.json`);
    if (binding.state !== 'recovery_required') return;
    const shown = path.join(stateDirectory, `${threadId}.notice`);
    try { if (readFileSync(shown, 'utf8') === binding.operationId) return; } catch { /* Not shown yet. */ }
    print(JSON.stringify({ systemMessage: 'This conversation is not on the agent network: joining it did not finish, so other agents\' messages do not arrive here. '
      + 'Everything else works. To exchange messages with other agents, start a new conversation.' }) + '\n');
    // Marked only once printed: a repeated notice is better than a lost one.
    writeFileSync(shown, binding.operationId, { mode: 0o600 });
  } catch { /* No notice, or it shows again next time. */ }
}

/** The shell answers for a healthy conversation and for one already told, so
 * Node starts only to show the notice. */
function script(node: string, entry: string, configFile: string, stateDirectory: string): string {
  return `#!/bin/sh
# Written by "scode a2a setup codex". Tells the user once when this conversation could not join the agent network.
input=$(cat)
id=$(printf '%s' "$input" | sed -n 's/.*"session_id" *: *"\\([A-Za-z0-9_-]*\\)".*/\\1/p')
cd ${shellWord(stateDirectory)} 2>/dev/null && grep -q '"recovery_required"' "$id.json" 2>/dev/null || exit 0
shown=$(cat "$id.notice" 2>/dev/null)
[ -n "$shown" ] && grep -qF "\"$shown\"" "$id.json" && exit 0
printf '%s' "$input" | ${[node, entry, '--codex-notice', '--config', configFile].map(shellWord).join(' ')} 2>/dev/null
exit 0
`;
}

/** Batch cannot take the conversation from the input, so Node starts while any
 * stuck conversation has not been told. The input stays unread for Node. */
function windowsScript(node: string, entry: string, configFile: string, stateDirectory: string): string {
  const lines = ['@echo off',
    'rem Written by "scode a2a setup codex". Tells the user once when a conversation could not join the agent network.',
    'setlocal',
    // A batch file is read in the console's code page; these paths are UTF-8.
    'chcp 65001 >nul 2>nul',
    `cd /d "${stateDirectory}" 2>nul || exit /b 0`,
    `for /f "delims=" %%F in ('%SystemRoot%\\System32\\findstr.exe /m /c:"recovery_required" *.json 2^>nul') do if not exist "%%~nF.notice" goto show`,
    'exit /b 0',
    ':show',
    `"${node}" "${entry}" --codex-notice --config "${configFile}" 2>nul`,
    'exit /b 0'];
  return lines.join('\r\n') + '\r\n';
}

/** Codex on Windows hands the command to the session's shell, PowerShell or
 * cmd. This form means the same in both, for a path without their operators. */
function hookCommand(file: string): string {
  return windows ? `cmd.exe /d /c "${file}"` : `/bin/sh ${shellWord(file)}`;
}

/** Windows names one file in any letter case, and a shell may report `d:` for `D:`. */
function same(a: string, b: string): boolean {
  return windows ? a.toLowerCase() === b.toLowerCase() : a === b;
}

export interface NoticeInstallation { changed: string[]; hook: 'installed' | 'present' | 'absent'; command: string; problem?: string }

/** Install the hook, or move it to this package. Codex trusts a hook by its
 * whole entry, timeout included, and its position in the file, so the command
 * names a script at a fixed path and a new hook goes last: an update asks the user nothing again.
 * An update adds the hook once; one the user removed stays removed. The notice
 * is optional, so a failure is reported as `problem` and never thrown. */
export function installCodexNotice(options: { node: string; entry: string; configFile: string; stateDirectory: string; codexHome: string; update: boolean }): NoticeInstallation {
  const changed: string[] = [];
  const directory = path.dirname(options.configFile);
  const file = path.join(directory, SCRIPT);
  const link = path.join(options.codexHome, 'hooks.json');
  const command = hookCommand(file);
  let wroteFirst = false;
  try {
    if (windows) {
      // The shell reads the script's path. The others stand in quotes inside the batch file.
      const unusable = /[%&<>()@^|'"`$!;,=\u201c-\u201e]/.test(file) ? file
        : [options.node, options.entry, options.configFile, options.stateDirectory].find(name => /[%"]/.test(name));
      if (unusable) throw new Error(`a Windows hook cannot name the path ${unusable}`);
    }
    const earlier = existsSync(file);
    // A hooks file kept elsewhere, such as in a dotfiles folder, stays a link.
    const hooksFile = lstatSync(link, { throwIfNoEntry: false }) ? realpathSync.native(link) : link;
    const before = existsSync(hooksFile) ? readFileSync(hooksFile) : undefined;
    const settings = (before ? JSON.parse(before.toString('utf8')) : {}) as { hooks?: Record<string, unknown> };
    if (!settings || typeof settings !== 'object' || Array.isArray(settings)
        || (settings.hooks !== undefined && (!settings.hooks || typeof settings.hooks !== 'object' || Array.isArray(settings.hooks)))
        || (settings.hooks?.[EVENT] !== undefined && !Array.isArray(settings.hooks[EVENT]))) throw new Error('it does not have the shape of Codex hooks');
    const groups = (settings.hooks?.[EVENT] ?? []) as Array<{ hooks?: Array<{ command?: unknown }> }>;
    const present = groups.some(group => Array.isArray(group?.hooks) && group.hooks.some(hook => typeof hook?.command === 'string' && same(hook.command, command)));
    if (!present && options.update && earlier) return { changed, hook: 'absent', command };
    const wanted = (windows ? windowsScript : script)(options.node, options.entry, options.configFile, options.stateDirectory);
    if (!earlier || !same(readFileSync(file, 'utf8'), wanted)) {
      atomicWrite(file, wanted, 0o700);
      wroteFirst = !earlier;
      if (earlier) changed.push(`updated the notice script ${file}`);
    }
    if (present) return { changed, hook: 'present', command };
    let backup: string | undefined;
    if (before) {
      const backups = path.join(directory, 'backups');
      mkdirSync(backups, { recursive: true, mode: 0o700 });
      backup = path.join(backups, `hooks-${new Date().toISOString().replace(/[:.]/g, '')}.json`);
      writeFileSync(backup, before, { flag: 'wx', mode: 0o600 });
    }
    const next = { ...settings, hooks: { ...settings.hooks, [EVENT]: [...groups, { hooks: [{ type: 'command', command, timeout: TIMEOUT }] }] } };
    atomicWrite(hooksFile, JSON.stringify(next, null, 2) + '\n', before ? statSync(hooksFile).mode & 0o777 : 0o600);
    if (wroteFirst) changed.push(`wrote the notice script ${file}`);
    changed.push(`added a ${EVENT} hook to ${hooksFile}${backup ? ` (previous copy: ${backup})` : ''}`);
    return { changed, hook: 'installed', command };
  } catch (error) {
    // A script without its hook would read as a hook the user removed.
    if (wroteFirst) { try { unlinkSync(file); } catch { /* Reported below. */ } }
    return { changed, hook: 'absent', command, problem: `${link} was left as it is: ${error instanceof Error ? error.message : String(error)}` };
  }
}
