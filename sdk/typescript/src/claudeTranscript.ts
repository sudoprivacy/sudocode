import { z } from 'zod';
import { randomUUID } from 'node:crypto';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { identifier } from './codexBindings';
import { journalHash } from './codexJournal';
import { MAILBOX_HOST_RECEIPT } from './mailboxPresentation';

/** The hook has no native queue id. Put an unpredictable submission id in the
 * delivered input itself. A journal stores its full-text hash, never a path,
 * native token, or the text. Never accept a marker by itself. */
export function claudeSubmission(body: string): string {
  return MAILBOX_HOST_RECEIPT + '\n[delivery ' + randomUUID() + ']\n' + body;
}

const BEGIN = '<system-reminder>\nStop hook blocking error from command "FileChanged": ';
const SUMMARY = '<task-notification>\n<summary>Stop hook feedback</summary>\n</task-notification>\n';
const END = '\n\n</system-reminder>';
const root = z.object({ sessionId: z.string(), isSidechain: z.literal(false), uuid: z.string().refine(identifier),
  agentId: z.undefined().optional(), agentName: z.undefined().optional(), teamName: z.undefined().optional() });
const queued = z.object({ kind: z.literal('task-notification'), producer: z.literal('session-task').optional() });
const entry = z.discriminatedUnion('type', [
  root.extend({ type: z.literal('user'), origin: queued, message: z.object({ role: z.literal('user'),
    content: z.union([z.string(), z.tuple([z.object({ type: z.literal('text'), text: z.string() })])]) }) }),
  root.extend({ type: z.literal('attachment'), attachment: z.object({ type: z.literal('queued_command'),
    commandMode: z.literal('task-notification'), origin: queued.optional(), prompt: z.string() }) }),
]);

/** Only native task inputs. Queue events and API request traces may also
 * contain all the bytes, even when the actual input did not persist. */
function storedText(record: unknown, sessionId: string): string | undefined {
  const parsed = entry.safeParse(record);
  if (!parsed.success || parsed.data.sessionId !== sessionId) return;
  const row = parsed.data;
  const content = row.type === 'user' ? row.message.content : row.attachment.prompt;
  const text = typeof content === 'string' ? content : content[0].text;
  const origin = row.type === 'user' ? row.origin : row.attachment.origin;
  const prefix = origin?.producer === 'session-task' ? SUMMARY + BEGIN : BEGIN;
  if (!text.startsWith(prefix) || !text.endsWith(END)) return;
  return text.slice(prefix.length, -END.length);
}

/** Resume can move the working directory. Locate only the specific native
 * root filename in Claude's projects directory. Refuse ambiguous copies.
 * No transcript path comes from a peer, a model, or the project itself. */
function transcript(projects: string, sessionId: string) {
  if (!identifier(sessionId) || !path.isAbsolute(projects) || !fs.lstatSync(projects).isDirectory()) return;
  let candidate: string | undefined;
  for (const dir of fs.readdirSync(projects, { withFileTypes: true })) {
    if (!dir.isDirectory()) continue;
    const file = path.join(projects, dir.name, sessionId + '.jsonl');
    const stat = fs.lstatSync(file, { throwIfNoEntry: false });
    if (!stat) continue;
    if (candidate || !stat.isFile() || stat.nlink !== 1) return;
    candidate = file;
  }
  return candidate;
}

// This is a host history hint, never the mailbox consumer position. A
// submission gets an unpredictable UUID *after* the observed complete line.
// Old journals, moved roots and rewritten files can always start at byte 0.
export const claudeBoundary = z.object({
  offset: z.number().int().positive().safe(),
  stamp: z.string().regex(/^[0-9a-f]{64}$/),
});
type Boundary = z.infer<typeof claudeBoundary>;

async function snapshot<T>(projects: string, sessionId: string,
  read: (file: fs.promises.FileHandle, stat: fs.BigIntStats) => Promise<T>): Promise<T | undefined> {
  try {
    const file = transcript(projects, sessionId);
    if (!file) return;
    const fd = await fs.promises.open(file, fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW ?? 0));
    try {
      const before = await fd.stat({ bigint: true });
      if (!before.isFile() || before.nlink !== 1n || before.size > BigInt(Number.MAX_SAFE_INTEGER)) return;
      const result = await read(fd, before);
      if (transcript(projects, sessionId) !== file) return;
      const after = fs.lstatSync(file, { bigint: true });
      if (after.dev !== before.dev || after.ino !== before.ino || after.size !== before.size
          || after.ctimeNs !== before.ctimeNs || after.mtimeNs !== before.mtimeNs
          || after.nlink !== 1n || !after.isFile()) return;
      return result;
    } finally { await fd.close(); }
  } catch {
    // Missing, malformed, rotating or inaccessible history proves nothing.
    return;
  }
}

async function boundary(fd: fs.promises.FileHandle, stat: fs.BigIntStats, offset: number): Promise<Boundary | undefined> {
  if (!offset || offset > Number(stat.size)) return;
  const bytes = Buffer.alloc(Math.min(offset, 4096));
  const { bytesRead } = await fd.read(bytes, 0, bytes.length, offset - bytes.length);
  if (bytesRead !== bytes.length || bytes.at(-1) !== 10) return;
  return { offset, stamp: journalHash([String(stat.dev), String(stat.ino), offset, bytes.toString('base64')]) };
}

export function beforeClaudeSubmission(projects: string, sessionId: string) {
  return snapshot(projects, sessionId, (fd, stat) => boundary(fd, stat, Number(stat.size)));
}

const PAGE_BYTES = 256 * 1024;
const MAX_RECORD_BYTES = 2 * 1024 * 1024;
// Every character of the ASCII header can also be a six-byte JSON escape.
// On an oversized line, a control escape from a tool (e.g. ANSI colour)
// alone must not block all later receipts. Match either spelling per byte.
// Case folding can only withhold a line. Only storedText can prove input.
const marker = Buffer.from(MAILBOX_HOST_RECEIPT);
const markerOverlap = 6 * marker.length - 1;
const encodedMarker = new RegExp(Array.from(marker, byte => {
  const hex = byte.toString(16).padStart(2, '0');
  return '(?:\\x' + hex + '|\\\\u00' + hex + ')';
}).join(''), 'i');

function possibleInput(line: Buffer, oversized: boolean) {
  if (line.includes(marker)) return true;
  if (!line.includes('\\u')) return false;
  // Keep the full UTF-8/JSON check for bounded records. A byte-preserving
  // projection suffices for scanning a page we cannot parse as a whole.
  return !oversized || encodedMarker.test(line.toString('latin1'));
}

/** Read the complete candidate interval with bounded memory. A newer match
 * cannot hide an earlier duplicate. Never return partial scan results. */
export async function claudeStoredInputs(projects: string, sessionId: string,
  candidates: ReadonlySet<{textHash: string; before?: Boundary}>, current: () => boolean) {
  if (!candidates.size) return;
  const expected = new Set([...candidates].map(row => row.textHash));
  const earliest = [...candidates].map(row => row.before).reduce((a, b) =>
    !a || !b ? undefined : a.offset <= b.offset ? a : b);
  return snapshot(projects, sessionId, async (fd, stat) => {
    const size = Number(stat.size);
    const matches = new Set<string>(), duplicates = new Set<string>();
    const utf8 = new TextDecoder('utf-8', { fatal: true });
    let cursor = earliest && (await boundary(fd, stat, earliest.offset))?.stamp === earliest.stamp ? earliest.offset : 0;
    let carry: Buffer = Buffer.alloc(0), oversized = false;
    while (cursor < size) {
      if (!current()) return;
      const page = Buffer.alloc(Math.min(size - cursor, PAGE_BYTES));
      const { bytesRead } = await fd.read(page, 0, page.length, cursor);
      if (bytesRead !== page.length) return;
      cursor += bytesRead;
      const bytes = carry.length ? Buffer.concat([carry, page]) : page;
      let start = 0;
      for (let end; (end = bytes.indexOf(10, start)) >= 0; start = end + 1) {
        const line = bytes.subarray(start, end);
        const tooLarge = oversized || line.length > MAX_RECORD_BYTES;
        oversized = false;
        if (!possibleInput(line, tooLarge)) continue;
        if (tooLarge) return;
        const text = storedText(JSON.parse(utf8.decode(line)), sessionId);
        if (text === undefined) continue;
        const hash = journalHash(text);
        if (!expected.has(hash)) continue;
        if (matches.has(hash)) duplicates.add(hash);
        matches.add(hash);
      }
      carry = bytes.subarray(start);
      if (oversized || carry.length > MAX_RECORD_BYTES) {
        // A single large tool trace may span many pages. Discard only
        // unrelated bytes and retain enough overlap to find a split marker.
        if (possibleInput(carry, true)) return;
        oversized = true;
        carry = carry.subarray(-markerOverlap);
      }
    }
    if (oversized || carry.length || !current()) return;
    for (const hash of duplicates) matches.delete(hash);
    return { matches, duplicates };
  });
}
