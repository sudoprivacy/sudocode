import { execFile, execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync, realpathSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import * as path from 'node:path';
import { promisify } from 'node:util';

const execute = promisify(execFile);

export function systemExecutable(name: string): string {
  const root = process.env.SystemRoot;
  if (process.platform !== 'win32' || !root || !path.isAbsolute(root)) {
    throw new Error('Windows owner preparation requires the current Windows user environment');
  }
  const executable = path.join(root, 'System32', name);
  if (!statSync(executable).isFile()) throw new Error(`Missing Windows system executable: ${name}`);
  return executable;
}

/** The same canonical private config selects one task for preparation and use. */
export function windowsOwnerTaskName(file: string): string {
  return 'SudocodeCodexOwner_' + createHash('sha256').update(realpathSync.native(file)).digest('hex').slice(0, 24);
}

/** What the task runs: the one place its command line is spelled. */
export interface WindowsOwnerAction { execute: string; arguments: string; directory: string }

/** The owner is a console program. Started as it is, Windows gives it a
 * terminal window on the user's desktop for as long as it runs. The console
 * host's headless mode gives it a console without a window. */
export function windowsOwnerAction(file: string, entry: string): WindowsOwnerAction {
  return { execute: systemExecutable('conhost.exe'),
    arguments: ['--headless', ...[process.execPath, entry, '--config', file, '--codex-owner'].map(windowsArgument)].join(' '),
    directory: path.dirname(file) };
}

function xml(value: string): string {
  return value.replace(/[&<>"']/g, character => ({'&':'&amp;', '<':'&lt;', '>':'&gt;', '"':'&quot;', "'":'&apos;'}[character]!));
}

function windowsArgument(value: string): string {
  // Task Scheduler expands environment placeholders in Exec fields. A literal
  // percent must not silently resolve a selected path to another command.
  if (/[\0\r\n%]/.test(value)) throw new Error('Owner action paths cannot contain control characters or percent placeholders');
  return '"' + value.replace(/(\\*)"/g, (_match, slashes: string) => slashes + slashes + '\\"')
    .replace(/\\+$/, slashes => slashes + slashes) + '"';
}

export interface WindowsCodexOwnerPreparation {
  prepared: true;
  registered: false;
  started: false;
  taskName: string;
  taskFile: string;
  taskSha256: string;
  installationArgv: string[];
  removalArgv: string[];
}

/** Prepare an on-demand, current-user action. Registration is an explicit
 * operator step; this never installs a task or starts an owner/native server.
 * Task Scheduler, rather than the first MCP's kill-on-close Job, launches the
 * SAME canonical owner. No password, elevation, trigger or Job escape is used.
 */
export function prepareWindowsOwnerTask(file: string, entry: string, replace = false): WindowsCodexOwnerPreparation {
  const scheduler = systemExecutable('schtasks.exe');
  if (![file, entry, process.execPath].every(value => path.isAbsolute(value) && statSync(value).isFile())) {
    throw new Error('Existing absolute private config, canonical entry and Node executable are required');
  }
  const identity = execFileSync(systemExecutable('whoami.exe'), ['/user', '/fo', 'csv', '/nh'],
    {encoding:'utf8', windowsHide:true, timeout:3000, maxBuffer:16384});
  const sids = identity.match(/S-1-\d+(?:-\d+)+/g);
  if (sids?.length !== 1) throw new Error('Could not identify the current Windows user SID');
  const name = windowsOwnerTaskName(file);
  const taskFile = file + '.windows-owner.xml';
  const action = windowsOwnerAction(file, entry);
  // The task grants its user full control by name. Windows otherwise gives that
  // to whoever registers it, which from an administrator terminal is the
  // administrators group: the user's own later update could then start the task
  // but neither replace nor remove it.
  // InteractiveToken uses the already signed-in user's token without storing a
  // password. IgnoreNew plus the existing exclusive endpoint prevents duplicate
  // owners. The existing root inventory and idle timer still decide retirement.
  const definition = `<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Sudocode Codex A2A owner for one private configuration</Description><SecurityDescriptor>D:(A;;FA;;;${xml(sids[0])})</SecurityDescriptor></RegistrationInfo>
  <Principals><Principal id="Owner"><UserId>${xml(sids[0])}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><AllowStartOnDemand>true</AllowStartOnDemand><Enabled>true</Enabled><ExecutionTimeLimit>PT0S</ExecutionTimeLimit></Settings>
  <Actions Context="Owner"><Exec><Command>${xml(action.execute)}</Command><Arguments>${xml(action.arguments)}</Arguments><WorkingDirectory>${xml(action.directory)}</WorkingDirectory></Exec></Actions>
</Task>
`;
  const bytes = Buffer.concat([Buffer.from([0xff, 0xfe]), Buffer.from(definition, 'utf16le')]);
  try {writeFileSync(taskFile, bytes, {flag:'wx', mode:0o600});}
  catch(error){
    if((error as NodeJS.ErrnoException).code!=='EEXIST')throw error;
    if(!statSync(taskFile).isFile() || (!replace && !readFileSync(taskFile).equals(bytes))){
      throw new Error('Existing Windows owner task plan differs; prepare a new versioned private configuration');
    }
    if(!readFileSync(taskFile).equals(bytes)){
      // One-command setup moves its own attachment to another package: the plan follows it.
      const temporary = taskFile + '.' + process.pid + '.new';
      writeFileSync(temporary, bytes, {flag:'wx', mode:0o600});
      try {renameSync(temporary, taskFile);} catch(error){try{unlinkSync(temporary);}catch{/* Best effort. */} throw error;}
    }
  }
  return {prepared:true, registered:false, started:false, taskName:name, taskFile,
    taskSha256:createHash('sha256').update(bytes).digest('hex'),
    installationArgv:[scheduler, '/Create', '/TN', name, '/XML', taskFile],
    removalArgv:[scheduler, '/Delete', '/TN', name, '/F']};
}

/** Read the one named root task through the scheduler, in Unicode. Only
 * GetTask's file-not-found result proves absence. A failed lookup must never
 * authorize a replacement, even when the expected command is all ASCII. */
export async function readWindowsOwnerTask(name: string): Promise<WindowsOwnerAction | undefined> {
  if (!/^SudocodeCodexOwner_[0-9a-f]{24}$/.test(name)) throw new Error('Not the name of an owner task');
  const script = `
$ErrorActionPreference = 'Stop'
$service = New-Object -ComObject Schedule.Service
$service.Connect()
$folder = $service.GetFolder('\\')
try { $task = $folder.GetTask('${name}') }
catch {
  if ($_.Exception.GetBaseException().HResult -ne 0x80070002) { throw }
  [Console]::Out.Write('absent')
  exit 0
}
$actions = $task.Definition.Actions
if ($actions.Count -ne 1) { [Console]::Out.Write('unsupported'); exit 0 }
$a = $actions.Item(1)
if ($a.Type -ne 0 -or !$a.Path) { [Console]::Out.Write('unsupported'); exit 0 }
$j = ConvertTo-Json -Compress @{execute=[string]$a.Path; arguments=[string]$a.Arguments; directory=[string]$a.WorkingDirectory}
[Console]::Out.Write([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($j)))
`;
  const { stdout } = await execute(systemExecutable(path.join('WindowsPowerShell', 'v1.0', 'powershell.exe')),
    ['-NoLogo', '-NoProfile', '-NonInteractive', '-EncodedCommand', Buffer.from(script, 'utf16le').toString('base64')],
    {windowsHide:true, timeout:60000, maxBuffer:65536, encoding:'utf8'}).catch((cause: unknown) => {
      const failure = cause as { code?: string | number; signal?: string; killed?: boolean };
      const detail = failure.killed ? 'process terminated' : failure.code ?? failure.signal ?? 'unknown error';
      throw new Error(`Cannot read Windows owner task ${name} (${detail}). Check Task Scheduler access.`, { cause });
    });
  const text = stdout.trim();
  if (text === 'absent') return undefined;
  if (text === 'unsupported') throw new Error(`Windows owner task ${name} must have one executable action`);
  if (!text) throw new Error(`No response reading Windows owner task ${name}`);
  return JSON.parse(Buffer.from(text, 'base64').toString('utf8')) as WindowsOwnerAction;
}

/** How the task Windows holds under `name` stands against the action this
 * package wants. Letter case does not tell two Windows paths apart. */
export async function windowsOwnerTaskStanding(name: string, wanted: WindowsOwnerAction): Promise<'absent' | 'current' | 'other'> {
  const held = await readWindowsOwnerTask(name);
  if (!held) return 'absent';
  return (['execute', 'arguments', 'directory'] as const)
    .every(part => held[part].toLowerCase() === wanted[part].toLowerCase()) ? 'current' : 'other';
}

/** Register the prepared action, replacing a task of the same name. The name
 * is derived from one private config, so the task it replaces is its own. */
export async function registerWindowsOwnerTask(prepared: WindowsCodexOwnerPreparation): Promise<void> {
  await execute(prepared.installationArgv[0], [...prepared.installationArgv.slice(1), '/F'],
    {windowsHide:true, timeout:60000, maxBuffer:65536});
}

/** Request the previously registered action once. A scheduler reply is never
 * an owner-ready receipt; callers still authenticate the real exclusive socket.
 */
export async function startWindowsOwnerTask(file: string, deadline: number): Promise<void> {
  try {
    await execute(systemExecutable('schtasks.exe'), ['/Run', '/TN', windowsOwnerTaskName(file)],
      {windowsHide:true, timeout:Math.max(1, deadline - Date.now()), maxBuffer:65536});
  } catch (error) {
    throw new Error('Windows Codex A2A owner did not start through its prepared task; use --prepare-codex-owner and register the reviewed action', {cause:error});
  }
}
