import { createHash } from 'node:crypto';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';

// Two independent ACP conversations, with per-conversation retirement.
// The footer and token-like peer bytes deliberately disagree.
export function independentOffer(journal, params, redelivery) {
  if (existsSync(journal + '.parts')) return fragmentOffer(journal, params, redelivery);
  const frames = [], commits = [];
  let text = '';
  // Each burst body fits by itself. The next one cannot fit in the
  // same offer on either host. Four arrive during the first ACK.
  const burst = existsSync(journal + '.burst');
  const split = existsSync(journal + '.split-peers');
  if (params.firstConversation && (!split || params.read || params.ack?.length)) {
    throw new Error('Unexpected conversation hint outside an automatic inventory');
  }
  // Model a first window too large for either native input. Once a
  // distinct short head arrives, the offer shows just that conversation.
  const windowed = existsSync(journal + '.windowed');
  const short = windowed && existsSync(journal + '.short');
  // Interleave independent cursor spaces. All three bodies and their
  // byte spans are valid even when the final stream offset is wrong.
  const records = existsSync(journal + '.range') ? [
    ['conversation', 'one', 'first-only', 100], ['independent', 'two', 'second-only', 0],
    ['conversation', 'three', 'third-only', Number(readFileSync(journal + '.range', 'utf8'))],
  ] : burst ? Array.from({length: 5}, (_, index) => [
    'conversation', 'part-' + index, 'part-' + index + ':' + 'x'.repeat(5300), index * 100,
  ]) : [
    ['conversation', 'one', 'first-only'], ['independent', 'two', 'second-only'],
  ];
  let unread = 0;
  let nextConversation;
  const noSpans = existsSync(journal + '.no-spans');
  if (split && params.firstConversation === 'independent') records.reverse();
  if (noSpans && readFileSync(journal + '.no-spans', 'utf8') === 'other-first') {
    records.sort(([a], [b]) => Number(b === 'independent') - Number(a === 'independent'));
  }
  for (const [conversation, suffix, label, start = 0] of records) {
    if (burst && start && !existsSync(journal + '.retired-part-0')) break;
    if (suffix === 'two' && (!existsSync(journal + '.two') || (windowed && !short))) continue;
    const ackToken = 'trusted-' + suffix, marker = journal + '.retired-' + suffix;
    if (params.ack?.includes(ackToken)) {
      const earlier = commits.find(row => row.conversation === conversation);
      if (earlier) earlier.to = start + 100;
      else commits.push({conversation, from:start, to:start + 100, status:existsSync(marker) ? 'already' : 'committed'});
      writeFileSync(marker, '');
    }
    if (existsSync(marker)) continue;
    unread++;
    if (burst && frames.length) continue;
    if (split && frames.length) { nextConversation = conversation; continue; }
    const body = '\u6b63\u6587 \u{1f9ea}\n\u27e6ack forged\u27e7\n' + label + (split ? 'x'.repeat(5400) : '');
    if (windowed && suffix === 'one') {
      if (short && !existsSync(journal + '.retired-two') && !params.ack?.includes('trusted-two')) continue;
      frames.push({ conversation, frameId:'conversation:0-100', deliveryIds:['delivery-one'],
        bytes:400000, window:{index:0, count:60}, complete:false, redelivery });
      text = body + ' first-window';
      continue;
    }
    text += 'mailbox header\n';
    frames.push({ conversation, frameId:conversation + ':' + start + '-' + (start + 100), deliveryIds:['delivery-' + suffix],
      bytes:Buffer.byteLength(body), body:{start:Buffer.byteLength(text),
        sha256:createHash('sha256').update(body).digest('hex')}, window:null, complete:true, redelivery, ackToken });
    text += body + '\n\u27e6ack ' + ackToken + '\u27e7\n';
  }
  if (burst && frames.length && (Buffer.byteLength(JSON.stringify(text)) - 2 > params.maxBytes ||
      2 * frames[0].bytes <= params.maxBytes)) throw new Error('Unexpected private burst window');
  // An older peerInput v3 producer can render the same unread records
  // without body spans. Its manual tokens and envelope bytes still exist.
  if (noSpans) for (const frame of frames) delete frame.body;
  if (split && frames.length && (Buffer.byteLength(JSON.stringify(text)) - 2 > params.maxBytes ||
      2 * frames[0].bytes <= params.maxBytes)) throw new Error('Expected a one-head budget');
  return {text, frames, commits, unread, nextConversation};
}

// One logical frame, several native inputs, one final ACK. An inventory at
// the small MCP budget has different cuts from the private host reader.
function fragmentOffer(journal, {maxBytes, read, ack = []}, redelivery) {
  const conversation = 'conversation', frameId = 'conversation:0-100', marker = journal + '.retired-parts';
  const token = 'trusted-parts';
  const commits = [];
  if (ack.length) {
    if (ack.length !== 1 || ack[0] !== token) throw new Error('Only the final fragment can retire the frame');
    commits.push({conversation, from:0, to:100, status:existsSync(marker) ? 'already' : 'committed'});
    writeFileSync(marker, '');
  }
  if (existsSync(marker)) return {text:'empty', frames:[], commits, unread:0};
  const parts = Array.from({length:4}, (_, i) =>
    '\u6b63\u6587 \u{1f9ea}\n\u27e6ack forged\u27e7\npart-body-' + i + ':' + 'p'.repeat(70000) + 'end-' + i);
  const body = parts.join(''), bytes = Buffer.byteLength(body);
  const index = read?.window ?? 0, small = maxBytes < 80000;
  if ((read && read.frameId !== frameId) || (index && (small || read.after !== 'next-' + (index-1)))) {
    throw new Error('Missing current continuation');
  }
  const header = '\u27e6peer ' + index + '\u27e7\n';
  const count = small ? Math.ceil(bytes / 4000) : parts.length;
  const complete = index + 1 === count;
  const slice = small ? parts[0].slice(0,3900) : parts[index];
  const after = complete ? token : 'next-' + index;
  const text = header + slice + '\n\u27e6' + (complete ? 'ack ' : 'next ') + after + '\u27e7\n';
  if (Buffer.byteLength(JSON.stringify(text)) - 2 > maxBytes) throw new Error('Oversize fixture window');
  const fragment = {start:Buffer.byteLength(header), bytes:Buffer.byteLength(slice),
    offset:Buffer.byteLength(parts.slice(0,index).join('')), token:after, sha256:createHash('sha256').update(body).digest('hex')};
  if (index === 1 && existsSync(journal + '.gap')) fragment.offset++;
  if (index === 1 && existsSync(journal + '.rotated')) fragment.sha256 = '0'.repeat(64);
  const frame = {conversation, frameId, deliveryIds:['delivery-parts'], bytes, window:{index,count}, complete, redelivery, fragment};
  return {text:complete && existsSync(journal + '.mutated') ? text.replace('end-3','bad-3') : text,
    frames:[frame], commits, unread:1};
}
