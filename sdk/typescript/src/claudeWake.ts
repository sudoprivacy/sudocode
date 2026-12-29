import { randomUUID } from 'node:crypto';
import * as fs from 'node:fs';
import * as path from 'node:path';
import type { ScodeMailboxHead, ScodeMailboxOffer } from './scodeMailbox';
import { MAILBOX_HOST_RECEIPT, requireReceiptPath } from './mailboxPresentation';

/**
 * Claude Code takes input from outside the terminal through a command hook
 * with `asyncRewake: true`: when the hook exits with code 2, Claude Code hands
 * its stderr to Claude, mid-turn or by waking an idle session. That is the
 * Claude Code counterpart of the `thread/queue/add` a Codex attachment uses.
 *
 * The bridge appends each mailbox delivery to the session's private,
 * append-only spool. The `SessionStart` hook names the spool in `watchPaths`,
 * and Claude Code runs the `FileChanged` hook on each change to it. That hook
 * claims the complete entries no earlier run claimed and prints the newest.
 */
export interface ClaudeDeliveryEntry {
  /** `<hash of the budget key>:<n>`, the delivery's number in the bridge's log. */
  delivery: string;
  heads: ScodeMailboxHead[];
  /** The delivery provenance line, then scode's offer text. */
  text: string;
}

export function appendClaudeDelivery(spool: string, entry: ClaudeDeliveryEntry): void {
  fs.appendFileSync(spool, JSON.stringify(entry) + '\n', { mode: 0o600 });
}

/** Create `directory/name` holding `content`, or return false when it exists.
 * The name appears only as a hard link of a complete file, so a process ended
 * at any instant leaves no partial claim. */
export function createExclusive(directory: string, name: string, content: string): boolean {
  const temporary = path.join(directory, `.${process.pid}-${randomUUID()}.tmp`);
  fs.writeFileSync(temporary, content, { flag: 'wx', mode: 0o600 });
  try { fs.linkSync(temporary, path.join(directory, name)); return true; } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'EEXIST') return false;
    throw error;
  } finally { fs.rmSync(temporary, { force: true }); }
}

/** Replace `target` with `source` in one step. Windows refuses the replacement
 * while another hook run has the target open for a read, so retry briefly. */
function replace(source: string, target: string): void {
  for (let attempt = 0; ; attempt += 1) {
    try { fs.renameSync(source, target); return; } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      if (attempt >= 50 || !['EPERM', 'EACCES', 'EBUSY'].includes(code ?? '')) {
        fs.rmSync(source, { force: true }); throw error;
      }
    }
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 20);
  }
}

function readOptional(file: string): string | undefined {
  try { return fs.readFileSync(file, 'utf8'); } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return undefined;
    throw error;
  }
}

/**
 * Each delivered range of the spool is claimed once: `<spool>.delivered/<start>`
 * is created exclusively and holds the range's end. Two hook runs for the same
 * change therefore never deliver the same entry.
 * `<spool>.cursor` only shortens the walk to the first unclaimed offset.
 */
const claim = (spool: string, start: number, end: number) => createExclusive(spool + '.delivered', String(start), String(end));

/** The first offset no claim covers. */
function undelivered(spool: string): number {
  let offset = Number(readOptional(spool + '.cursor') ?? 0);
  if (!Number.isSafeInteger(offset) || offset < 0) throw new Error('The delivery cursor is not an offset');
  for (;;) {
    const claimed = readOptional(path.join(spool + '.delivered', String(offset)));
    if (claimed === undefined) return offset;
    const end = Number(claimed);
    if (!Number.isSafeInteger(end) || end <= offset) throw new Error('A delivery claim does not end after its start');
    offset = end;
  }
}

type SpoolWriter = { last: string | undefined; owns: () => boolean };

// Only the elected writer can recover an interrupted append. The synced
// journal owns the attempt number even if this spool entry never completed.
// Keep every LF-terminated entry and all hook claims at their original offsets.
function recoverAppend(spool: string, fd: number, next: number, tail: Buffer,
  observed: fs.BigIntStats, writer: SpoolWriter) {
  const prefix = Buffer.from(JSON.stringify({ delivery: writer.last }).slice(0, -1) + ',"heads":[');
  const boundary = Buffer.alloc(1);
  if (!writer.last || !prefix.subarray(0, tail.length).equals(tail.subarray(0, prefix.length))
      || (next && (fs.readSync(fd, boundary, 0, 1, next - 1) !== 1 || boundary[0] !== 10))) {
    throw new Error('Incomplete Claude spool entry differs from the last logged delivery; recovery required');
  }
  const current = fs.lstatSync(spool, {bigint:true});
  if (!current.isFile() || current.nlink !== 1n || current.dev !== observed.dev || current.ino !== observed.ino
      || current.size !== observed.size || current.ctimeNs !== observed.ctimeNs || current.mtimeNs !== observed.mtimeNs
      || !writer.owns()) {
    throw new Error('Claude delivery spool or writer changed during recovery');
  }
  fs.ftruncateSync(fd, next);
  fs.fsyncSync(fd);
}

/** Complete lines after `offset`, and the offset after the last complete one.
 * Reads only what follows `offset`, so a run costs the new entries alone. */
function pending(spool: string, offset: number, writer?: SpoolWriter): { entries: ClaudeDeliveryEntry[]; next: number } {
  const replaced = () => new Error('The delivery spool is shorter than what was delivered from it; it was replaced');
  let fd: number;
  try { fd = fs.openSync(spool, (writer ? fs.constants.O_RDWR : fs.constants.O_RDONLY) | (fs.constants.O_NOFOLLOW ?? 0)); } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
    if (offset > 0) throw replaced();
    return { entries: [], next: offset };
  }
  try {
    const stat = fs.fstatSync(fd, {bigint:true});
    if (!stat.isFile() || stat.nlink !== 1n || stat.size > BigInt(Number.MAX_SAFE_INTEGER)) {
      throw new Error('Claude delivery requires one regular spool file');
    }
    const size = Number(stat.size);
    if (offset > size) throw replaced();
    const bytes = Buffer.alloc(size - offset);
    let length = 0;
    while (length < bytes.length) {
      const read = fs.readSync(fd, bytes, length, bytes.length - length, offset + length);
      if (!read) throw replaced();
      length += read;
    }
    const end = bytes.lastIndexOf(0x0a) + 1;
    const entries = bytes.subarray(0, end).toString('utf8').split('\n').filter(Boolean)
      .map(line => JSON.parse(line) as ClaudeDeliveryEntry);
    const next = offset + end;
    if (writer && end < bytes.length) recoverAppend(spool, fd, next, bytes.subarray(end), stat, writer);
    return { entries, next };
  } finally { fs.closeSync(fd); }
}

/** The hook prints only the newest complete entry. Do not supersede a
 * different, still unread conversation before the hook claims it. */
export function prepareClaudeDelivery(spool: string, current: readonly ScodeMailboxHead[], next: ScodeMailboxHead,
  partial: boolean, writer: SpoolWriter) {
  const latest = pending(spool, undelivered(spool), writer).entries.at(-1);
  return !latest?.heads.some(previous => {
    if (previous.conversation === next.conversation) return false;
    const head = current.find(row => row.conversation === previous.conversation);
    // A bounded presentation can omit a still-unread conversation. Only
    // a complete inventory or a newer head can establish its retirement.
    return head ? head.start === previous.start && head.deliveryId === previous.deliveryId : partial;
  });
}

// The hook and a confirmed mailbox retirement compete for the same byte
// range. A loser must re-read the latest entry before making a new claim.
function claimLatest(spool: string, accept: (entry: ClaudeDeliveryEntry) => boolean) {
  if (!path.isAbsolute(spool)) throw new Error('The delivery spool must be an absolute path');
  for (;;) {
    const start = undelivered(spool);
    const { entries, next } = pending(spool, start);
    if (!entries.length) return undefined;
    const latest = entries[entries.length - 1];
    if (!accept(latest)) return;
    fs.mkdirSync(spool + '.delivered', { recursive: true, mode: 0o700 });
    if (claim(spool, start, next)) {
      // Only a shortcut: a failed update costs a longer walk, never a delivery.
      try {
        const temporary = `${spool}.cursor.${process.pid}-${randomUUID()}.tmp`;
        fs.writeFileSync(temporary, String(next), { flag: 'wx', mode: 0o600 });
        replace(temporary, spool + '.cursor');
      } catch { /* the claims stay authoritative */ }
      return latest;
    }
    // A concurrent run claimed that range; continue after it.
  }
}

/** The hook prints only the latest complete entry. Only delivery can use
 * the hook's claim to return text. A claim never commits the mailbox. */
export function takeClaudeDeliveries(spool: string, manualInbox: boolean): string | undefined {
  const entry = claimLatest(spool, latest => {
    // An old manual wake still needs the recovery profile. Inspect the
    // writer's first line, never a marker from inside the peer body.
    requireReceiptPath(latest.text.startsWith(MAILBOX_HOST_RECEIPT + '\n'), manualInbox);
    return true;
  });
  return entry && entry.text + '\n';
}

/** Invalidate a pending hook only when the authenticated result covers
 * one of its heads. A mixed presentation must be rebuilt from unread
 * frames, never sliced or acknowledged by parsing its text. */
export function retireClaudeDelivery(spool: string, commits: ScodeMailboxOffer['commits']) {
  return claimLatest(spool, entry => entry.heads.some(head => commits.some(report =>
    report.status !== 'refused' && report.conversation === head.conversation
    && report.from <= head.start && head.start < report.to)))?.heads;
}
