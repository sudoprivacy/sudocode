import { existsSync, lstatSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import * as path from 'node:path';
import { atomicWrite, shellWord, splitShellWords } from './a2aSetup';
import { identifier, readBinding } from './codexBindings';

/** Codex runs this hook at every prompt, before the model call. Its
 * `systemMessage` shows in the window without a turn and without entering the
 * model's history. */
const EVENT = 'UserPromptSubmit';
const SCRIPT = 'stuck-notice.sh';

/** What the hook prints for a conversation whose enrollment outcome is
 * unknown, once per enrollment operation. Anything unreadable prints nothing:
 * a notice must never hold up a prompt. */
export function codexNotice(configFile: string, input: string): string | undefined {
  try {
    const { session_id: threadId } = JSON.parse(input) as { session_id?: unknown };
    const { stateDirectory } = JSON.parse(readFileSync(configFile, 'utf8')) as { stateDirectory?: unknown };
    if (!identifier(threadId) || typeof stateDirectory !== 'string' || !path.isAbsolute(stateDirectory)) return undefined;
    const binding = readBinding(stateDirectory, `${threadId}.json`);
    if (binding.state !== 'recovery_required') return undefined;
    const shown = path.join(stateDirectory, `${threadId}.notice`);
    try { if (readFileSync(shown, 'utf8') === binding.operationId) return undefined; } catch { /* Not shown yet. */ }
    // Without the mark the notice repeats, which is better than losing it.
    try { writeFileSync(shown, binding.operationId, { mode: 0o600 }); } catch { /* Shown again next time. */ }
    return JSON.stringify({ systemMessage: 'This conversation is not on the agent network: joining it did not finish, so other agents\' messages do not arrive here. '
      + 'Everything else works. To exchange messages with other agents, start a new conversation.' });
  } catch { return undefined; }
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

export interface NoticeInstallation { changed: string[]; hook: 'installed' | 'present' | 'absent'; problem?: string }

/** Install the hook, or move it to this package. Codex trusts a hook by its
 * command text and its position in the file, so the command names a script at a
 * fixed path and a new hook goes last: an update asks the user nothing again.
 * An update adds the hook once; one the user removed stays removed. */
export function installCodexNotice(options: { node: string; entry: string; configFile: string; stateDirectory: string; codexHome: string; update: boolean }): NoticeInstallation {
  const changed: string[] = [];
  const file = path.join(path.dirname(options.configFile), SCRIPT);
  const hooksFile = path.join(options.codexHome, 'hooks.json');
  const command = `/bin/sh ${shellWord(file)}`;
  const earlier = existsSync(file);
  let settings: { hooks?: Record<string, unknown> } = {};
  try {
    if (existsSync(hooksFile)) settings = JSON.parse(readFileSync(hooksFile, 'utf8')) as typeof settings;
    if (!settings || typeof settings !== 'object' || Array.isArray(settings)
        || (settings.hooks !== undefined && (!settings.hooks || typeof settings.hooks !== 'object' || Array.isArray(settings.hooks)))
        || (settings.hooks?.[EVENT] !== undefined && !Array.isArray(settings.hooks[EVENT]))) throw new Error('unexpected shape');
  } catch { return { changed, hook: 'absent', problem: `${hooksFile} could not be read as Codex hooks, so it was left as it is` }; }
  const groups = (settings.hooks?.[EVENT] ?? []) as Array<{ hooks?: Array<{ command?: unknown }> }>;
  const present = groups.some(group => Array.isArray(group?.hooks) && group.hooks.some(hook => typeof hook?.command === 'string'
    && splitShellWords(hook.command)[1] === file));
  const wanted = script(options.node, options.entry, options.configFile, options.stateDirectory);
  if (!present && options.update && earlier) return { changed, hook: 'absent' };
  if (!earlier || readFileSync(file, 'utf8') !== wanted) {
    mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
    atomicWrite(file, wanted, 0o700);
    changed.push(`${earlier ? 'updated' : 'wrote'} the notice script ${file}`);
  }
  if (present) return { changed, hook: 'present' };
  const next = { ...settings, hooks: { ...settings.hooks, [EVENT]: [...groups, { hooks: [{ type: 'command', command, timeout: 5 }] }] } };
  atomicWrite(hooksFile, JSON.stringify(next, null, 2) + '\n', existsSync(hooksFile) ? lstatSync(hooksFile).mode & 0o777 : 0o600);
  changed.push(`added a ${EVENT} hook to ${hooksFile}`);
  return { changed, hook: 'installed' };
}
