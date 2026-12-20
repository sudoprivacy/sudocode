import { existsSync, readFileSync, realpathSync } from 'node:fs';
import * as path from 'node:path';
import { operatorRecord, setupConfigRoot, SetupStop, type SetupOptions, type SetupResult, type SetupStep } from './a2aSetup';
import { claudeBridgeConfig, setupClaude } from './claudeSetup';
import { codexBridgeConfig, setupCodex } from './codexA2aSetup';

export interface UpdateOptions extends Pick<SetupOptions, 'entry' | 'callerArgv' | 'configRoot' | 'environment'> {
  claudeCommand?: string;
  /** Test seam and advanced use: the `claude` command as a full argv. */
  claudeArgv?: string[];
  codexCommand?: string;
  /** Test seam and advanced use: the native `codex` command as a full argv. */
  codexArgv?: string[];
  /** The scode this package came with. The bridge has to match the scode the
   * attached agents run, so attachments of another scode are left alone. */
  scode?: string;
}

/** What an update prints: one entry per frontend that setup attached in this
 * config root, plus everything the caller has to do, in one list. */
export interface UpdateResult {
  ok: boolean;
  state: 'up_to_date' | 'moved' | 'other_scode' | 'needs_action';
  frontends: SetupResult[];
  instructions: string[];
  next: SetupStep[];
  error?: string;
}

const LABEL = { claude: 'Claude Code', codex: 'Codex' } as const;

const real = (file: string): string => { try { return realpathSync.native(file); } catch { return path.resolve(file); } };

/** The scode the attached agents run, from the operator record setup wrote. */
function agentScode(root: string): string | undefined {
  try {
    const argv = (JSON.parse(readFileSync(operatorRecord(root), 'utf8')) as { scode?: { scodeArgv?: unknown } }).scode?.scodeArgv;
    return Array.isArray(argv) && typeof argv[0] === 'string' ? argv[0] : undefined;
  } catch { return undefined; }
}

/** Move every attachment that setup made in this config root to this SDK.
 * Attaches nothing new: a frontend without a bridge config here is skipped,
 * and each setup runs in its move-only mode. Safe to run again at any time. */
export async function updateAttachments(options: UpdateOptions): Promise<UpdateResult> {
  const callerArgv = options.callerArgv ?? [process.execPath, options.entry, '--update-attachments'];
  const shared = { entry: options.entry, callerArgv, configRoot: options.configRoot, environment: options.environment, update: true };
  let root: string;
  try { root = setupConfigRoot(options); } catch (error) {
    return { ok: false, state: 'needs_action', frontends: [], next: [], error: error instanceof Error ? error.message : String(error),
      instructions: error instanceof SetupStop ? error.instructions : ['The config root could not be used; nothing was changed.'] };
  }
  const attached = { claude: existsSync(claudeBridgeConfig(root)), codex: existsSync(codexBridgeConfig(root)) };
  const agents = agentScode(root);
  if ((attached.claude || attached.codex) && options.scode !== undefined && agents !== undefined && real(agents) !== real(options.scode)) {
    return { ok: true, state: 'other_scode', frontends: [], instructions: [
      `The attached agents run ${agents}, which is not this scode (${options.scode}). Nothing was moved: the bridge has to match the scode the agents run.`,
      existsSync(agents) ? 'Update that scode instead. Its own update moves the attachments.'
        : `That file does not exist. To choose another scode, move ${operatorRecord(root)} aside and run the setup command again. Agents that are already enrolled keep their saved profiles.`],
    next: existsSync(agents) ? [{ why: 'Update the scode the attached agents run', argv: [agents, 'update'] }] : [] };
  }
  // Each setup reports its own stops, so one frontend that has to wait does not hide the other.
  const frontends: SetupResult[] = [];
  if (attached.claude) frontends.push(await setupClaude({ ...shared, claudeCommand: options.claudeCommand, claudeArgv: options.claudeArgv }));
  if (attached.codex) frontends.push(await setupCodex({ ...shared, codexCommand: options.codexCommand, codexArgv: options.codexArgv }));
  const ok = frontends.every(result => result.ok);
  const moved = frontends.some(result => result.changed.length > 0);
  return {
    ok, state: !ok ? 'needs_action' : moved ? 'moved' : 'up_to_date', frontends,
    instructions: frontends.length
      ? frontends.flatMap(result => result.instructions.map(line => `${LABEL[result.frontend]}: ${line}`))
      : ['Nothing is attached through "scode a2a setup" in this config root, so there was nothing to move.'],
    next: frontends.flatMap(result => result.next),
  };
}
