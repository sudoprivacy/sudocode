// Scenario assertions share the same PTY, terminal model and trace lifecycle.
const path = require('node:path');
const fs = require('node:fs');
const assert = require('node:assert/strict');
const { createHost, countRows } = require('./host.cjs');
const config = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
if (config.scenario === 'browser-links') {
  // CommonJS module return leaves the headless observer uninitialized.
  return require('./gui.cjs').run(config).then(() => process.exit(0)).catch(error => { console.error(error); process.exit(1); });
}
const initial = config.scenario === 'budget' ? { cols: 80, rows: 18 }
  : config.scenario === 'parallel' ? { cols: 100, rows: 80 }
  : config.scenario === 'a2a' ? { cols: 100, rows: 50 }
  : config.scenario === 'graphemes' ? { cols: 60, rows: 30 }
  : config.scenario === 'edge' ? { cols: 100, rows: 30 } : { cols: 120, rows: 24 };
const host = createHost({ ...initial, ...config });
const { child, terminal, state, sleep, snapshot, viewport, settle, frame, resize, close, output } = host;
// The live area starts with its blank edge row, directly above the status.
function liveTop() {
  const buffer = terminal.buffer.active;
  let status = buffer.length - 1;
  while (status >= 0 && !buffer.getLine(status).translateToString(true).includes('turn 1')) status--;
  return status - 1;
}
// Accepted: after a growth the live area can sit high on a scrolled screen.
// Narrowing re-wraps rows below it, and the terminal scrolls its viewport by
// those rows before scode can redraw, leaving the live area's first rows in
// scrollback. Detected as the terminal leaves them, before scode sees the
// resize; from then on only the screen must hold exactly one live area.
let stranded = false;
function resizeTracked(cols, rows) {
  resize(cols, rows);
  if (liveTop() < terminal.buffer.active.baseY) stranded = true;
}
function check(label) {
  const text = snapshot();
  const buffer = terminal.buffer.active;
  const screen = Array.from({ length: terminal.rows },
    (_, row) => buffer.getLine(buffer.baseY + row)?.translateToString(true) ?? '').join('\n');
  for (const marker of ['turn 1', '1 todos', 'ResizeCompletedTask', 'ResizeHistorySentinel', 'DraftSurvivesResize']) {
    const live = marker !== 'ResizeHistorySentinel';
    assert.equal((live && stranded ? screen : text).split(marker).length - 1, 1, `${label}: ${marker}\n${text}`);
  }
  for (let i = 0; i < 70; i++)
    assert.equal(countRows(text, `Earlier history line ${i}`),
      1, `${label}: history ${i} was lost or duplicated\n${text}`);
  // The resumed prompt's echo is shaded to the edge it was laid out at. Its
  // fill must be erased, not written: written spaces are text and reflow into
  // extra shaded rows when the terminal narrows.
  for (let y = 0; y + 1 < buffer.length; y++) {
    if (buffer.getLine(y).translateToString(true).includes('❯ Saved resize conversation'))
      assert(!buffer.getLine(y + 1).isWrapped, `${label}: the shaded echo reflowed into extra rows\n${text}`);
  }
  // One blank row parts history from the live area at every size.
  if (!stranded) {
    const status = liveTop() + 1;
    let above = status - 1;
    while (above >= 0 && buffer.getLine(above).translateToString(true).trim() === '') above--;
    assert.equal(status - above - 1, 1, `${label}: blank rows between history and the live area\n${text}`);
    assert(buffer.getLine(above).translateToString(true).includes('ResizeHistorySentinel'),
      `${label}: the live area must follow history directly\n${text}`);
  }
  console.log(JSON.stringify({ label, history: 70, chrome: 1, draft: true, stranded }));
}
async function queuedPeer() {
  await settle(text => text.includes('❯'));
  child.write(config.prompt + '\r');
  await frame(() => fs.existsSync(path.join(config.root, 'cancel-ready')));
  // The Rust fixture now injects through the real Mailbox API.
  await frame(text => text.includes('queued: Message from mac-ai'));
  let started = Date.now();
  resize(42, 60);
  await frame(text => text.split('\n').some(line => line.includes('queued: Message from mac-ai')
    && line.endsWith('…')) && !text.includes('QUEUED-BODY-END'), started);
  child.write('draft-中文');
  await frame(text => text.includes('❯ draft-中文'));
  started = Date.now();
  resize(180, 60);
  // Release artifacts may show the supplied summary or the legacy body preview.
  await frame(text => text.split('\n').some(line => line.includes('queued: Message from mac-ai')
    && (line.includes(config.firstLine) || (config.peerSummary && line.includes(config.peerSummary))))
    && !text.includes('QUEUED-BODY-END') && text.includes('❯ draft-中文'), started);
  child.write('\x15');
  await frame(text => !text.includes('draft-中文'));
  child.write('\x03');
  await frame(text => text.includes('Cancelled'));
  child.write('\x1b');
  // The status counts assistant responses, including tool continuations. A
  // live peer acknowledgment may legitimately use send before its final reply.
  await settle(text => text.includes('│ QUEUED-BODY-END')
    && Number(text.match(/· turn (\d+) ·/)?.[1]) >= 2
    && text.split('\n').some(line => line.trim().replace(/^•\s*/, '') === config.expectedReply)
    && !text.includes('queued: Message from mac-ai'));
  const text = snapshot();
  assert.equal(text.split('\n').filter(line => line.trim() === '╭─ Message from mac-ai').length, 1, text);
  assert.equal(text.split('│ QUEUED-BODY-END').length - 1, 1, text);
  assert(!text.includes('<mailbox-message'), text);
  console.log('SCODE_XTERM_QUEUED_PEER_PASS');
}
async function parallelTools() {
  await settle(text => text.includes('❯'));
  child.write('\x1b[200~' + config.prompt + '\x1b[201~');
  await frame(text => text.includes('Pasted') || text.includes('TOOL_BATCH:')
    || text.includes('In one assistant'));
  child.write('\r');
  // The Rust producer marks readiness only after both FIFO readers have
  // opened. Neither gets a result until every resize assertion completes.
  await frame(() => fs.existsSync(path.join(config.root, 'parallel-ready')));
  for (const width of [52, 170, 66, 100]) {
    const started = Date.now();
    resize(width, 80);
    await frame(text => {
      const rows = text.split('\n');
      const starts = rows.flatMap((row, i) => row.startsWith('● Bash(') ? [i] : []);
      return starts.length === 2 && starts[1] === starts[0] + 1
        && !rows.some(row => row.trim() === '╎')
        && ['one', 'two'].every((name, index) => {
          const row = rows[starts[index]];
          return row.includes(name + '.fifo')
            && (width < 100 ? row.endsWith('…') : row.includes('resizes_END_' + name.toUpperCase()));
        });
    }, started);
    child.write('x');
    await frame(text => text.split('\n').some(row => row.trimEnd() === '❯ x'));
    child.write('\x15');
    await frame(text => !text.split('\n').some(row => row.trimEnd() === '❯ x'));
    console.log(JSON.stringify({ scenario: 'parallel', width, pendingCards: 2, input: true }));
  }
  fs.writeFileSync(path.join(config.root, 'parallel-release'), 'release');
  await settle(text => text.includes('FIRST_OK') && text.includes('SECOND_OK')
    && text.split('\n').some(row => row.trim().replace(/^•\s*/, '') === 'Concurrency batch done.')
    && text.includes('ctx '));
  console.log('SCODE_XTERM_PARALLEL_TOOLS_PASS');
}
function inputSlot() {
  // Tiny resizes can move an obsolete live frame into retained scrollback.
  // Locate the current editor between the last two input separators rather
  // than treating every old prompt visible after growth as an active editor.
  const rows = viewport().split('\n');
  const separator = '─'.repeat(terminal.cols);
  const end = rows.findLastIndex(row => row === separator);
  const start = rows.slice(0, end).findLastIndex(row => row === separator);
  if (start < 0 || end < 0 || !rows[start + 1]?.startsWith('❯')) return null;
  return rows.slice(start + 1, end).join('\n');
}
async function sharedBudget() {
  const payload = `DraftHead${'_keep_'.repeat(120)}DraftTail`;
  const command = `! echo ${payload} > draft.txt`;
  const history = label => {
    const text = snapshot();
    for (let i = 0; i < 70; i++)
      assert.equal(countRows(text, `Budget history line ${i}`),
        1, `${label}: history ${i} lost or duplicated\n${text}`);
    assert.equal(text.split('BudgetHistorySentinel').length - 1, 1, label);
  };
  await settle(() => viewport().includes('BudgetTask2') && viewport().includes('❯'));
  child.write(`\x1b[200~${command}\x1b[201~`);
  await settle(() => viewport().includes('compact') && inputSlot()?.includes('draft.txt'));
  assert(viewport().includes('3 todos'), viewport());
  assert(!viewport().includes('BudgetTask'), viewport());
  assert.equal(viewport().split('❯').length - 1, 1, viewport());
  history('folded');
  let started = Date.now();
  resize(80, 40);
  await settle(() => viewport().includes('BudgetTask2') && inputSlot()?.includes('DraftHead')
    && inputSlot()?.includes('draft.txt') && !viewport().includes('compact'), started);
  history('grown');
  // Move and edit in one burst before hiding the same editor.
  // Existing Up navigation reaches the start of this single logical line.
  // Then probe same-batch Home/middle insertion with the normal editor.
  child.write('\x1b[A\x1b[H\x1b[C\x1b[C\x1b[C\x1b[C\x1b[CX');
  await settle(() => inputSlot()?.includes('! echXo'));
  child.write('\x7f');
  await settle(() => inputSlot()?.includes('❯ ! echo') && inputSlot()?.includes('DraftHead') && !inputSlot()?.includes('! echXo'));
  started = Date.now();
  resize(12, 8);
  await settle(() => viewport().includes('Enlarge') && viewport().includes('terminal'), started);
  child.write('MustNotAppear');
  await sleep(150);
  started = Date.now();
  resize(80, 40);
  await settle(() => inputSlot()?.includes('❯ ! echo') && inputSlot()?.includes('DraftHead') && viewport().includes('BudgetTask2'), started);
  assert(!snapshot().includes('MustNotAppear'), snapshot());
  child.write('Z');
  await settle(() => inputSlot()?.includes('! echZo'));
  child.write('\x7f');
  await settle(() => inputSlot()?.includes('❯ ! echo') && inputSlot()?.includes('DraftHead') && !inputSlot()?.includes('! echZo'));
  child.write('\r');
  const file = path.join(config.root, 'draft.txt');
  await settle(() => fs.existsSync(file) && snapshot().includes('(no output)')
    && inputSlot()?.trimEnd() === '❯');
  assert.equal(fs.readFileSync(file, 'utf8').trim(), payload, 'all draft bytes must survive');
  history('submitted');
  console.log('SCODE_XTERM_SHARED_BUDGET_PASS');
}
// scode measures at startup how this terminal draws a ZWJ cluster, then lays
// out history, the editor and its caret by that rule.
async function graphemeWidth() {
  const cluster = '\u{1F468}\u200D\u{1F4BB}';
  const width = config.unicode === 'graphemes' ? 2 : 4;
  const prompt = 2;
  await settle(text => text.includes('GraphemeHistoryEnd') && text.includes('❯'));
  // The probe is drawn, then erased, before anything else. A terminal that
  // never reports its cursor never sees it and gets the assumed rule, as
  // does every terminal on Windows, where ConPTY reports the console host's.
  const measured = !config.silent && process.platform !== 'win32';
  const banner = output().indexOf('Cluster echo');
  assert.equal(output().slice(0, banner).includes(cluster), measured,
    `probe drawn before the history (silent: ${config.silent})`);
  const overflowed = () => {
    const buffer = terminal.buffer.active;
    for (let y = 1; y < buffer.length; y++)
      if (buffer.getLine(y).isWrapped) return y;
    return -1;
  };
  assert.equal(overflowed(), -1, `history overflowed the terminal edge\n${snapshot()}`);
  const editor = () => {
    const buffer = terminal.buffer.active;
    for (let y = buffer.length - 1; y >= 0; y--) {
      const line = buffer.getLine(y);
      if (line.translateToString(true).startsWith('❯ ab')) return line;
    }
    assert.fail(`no editor row\n${snapshot()}`);
  };
  const column = char => {
    const line = editor();
    for (let x = 0; x < terminal.cols; x++) if (line.getCell(x).getChars() === char) return x;
    return -1;
  };
  // The caret is the cell whose background differs from the shaded row's.
  const caret = () => {
    const line = editor();
    const background = cell => `${cell.getBgColorMode()}:${cell.getBgColor()}`;
    const row = background(line.getCell(0));
    for (let x = prompt; x < terminal.cols; x++) if (background(line.getCell(x)) !== row) return x;
    return -1;
  };
  const expectCaret = async (expected, label) => {
    await settle(() => caret() === expected).catch(() => {});
    assert.equal(caret(), expected, `${label}: caret column (${config.unicode})\n${snapshot()}`);
  };
  child.write(`ab${cluster}XY`);
  await settle(text => text.includes('XY'));
  assert.equal(column('X'), prompt + 2 + width, `text after the cluster (${config.unicode})\n${snapshot()}`);
  await expectCaret(prompt + 4 + width, 'end of the draft');
  child.write('\x1b[D\x1b[D');
  await expectCaret(prompt + 2 + width, 'two Lefts: on X');
  child.write('\x1b[D');
  await expectCaret(prompt + 2, 'one more Left: before the whole cluster');
  child.write('\x1b[C\x7f');
  await settle(text => text.includes('❯ abXY'));
  assert.equal(column('X'), prompt + 2, `Backspace removes the whole cluster\n${snapshot()}`);
  await expectCaret(prompt + 2, 'after Backspace');
  assert.equal(overflowed(), -1, `the editor overflowed the terminal edge\n${snapshot()}`);
  child.write('\x15');
  await settle(text => !text.includes('abXY'));
}

// One blank row parts history from the live area. The live layout owns it;
// no resize may change it, and none may leave blank rows in history.
async function liveEdge() {
  const lines = () => snapshot().split('\n');
  const edge = turn => {
    const rows = lines();
    const status = rows.findLastIndex(row => row.includes(`turn ${turn} ·`));
    assert(status >= 0, `no status for turn ${turn}\n${snapshot()}`);
    let above = status - 1;
    while (above >= 0 && rows[above].trim() === '') above--;
    return { blank: status - above - 1, above: rows[above] };
  };
  const reply = 'Mock streaming says hello from the parity harness.';
  const turn = async (prompt, n) => {
    child.write(prompt + '\r');
    await settle(text => text.includes(`turn ${n} ·`) && text.includes('/help'));
  };
  const resizeTo = async (cols, rows, turnNumber) => {
    const started = Date.now();
    resize(cols, rows);
    await settle(text => text.includes(`turn ${turnNumber} ·`)
      && text.split('\n').some(line => line === '─'.repeat(cols)), started);
  };
  await settle(text => text.includes('❯') && text.includes('/help'));
  await turn(config.first, 1);
  assert.deepEqual(edge(1), { blank: 1, above: `• ${reply}` }, `after a reply\n${snapshot()}`);
  for (const [cols, rows] of [[80, 30], [100, 30], [60, 30], [100, 30], [100, 20], [100, 30]]) {
    await resizeTo(cols, rows, 1);
    assert.deepEqual(edge(1), { blank: 1, above: `• ${reply}` }, `${cols}x${rows}\n${snapshot()}`);
  }
  await turn(config.second, 2);
  assert.equal(edge(2).blank, 1, `after the next turn\n${snapshot()}`);
  const rows = lines();
  const echo = rows.findLastIndex(row => row.includes('Say hello again'));
  let above = echo - 1;
  while (above >= 0 && rows[above].trim() === '') above--;
  assert.equal(rows[above], `• ${reply}`, `history follows history\n${snapshot()}`);
  assert.equal(echo - above - 1, 1, `history kept no blank rows from the resizes\n${snapshot()}`);
  console.log('SCODE_XTERM_LIVE_EDGE_PASS');
}

async function run() {
  try {
    fs.mkdirSync(config.logRoot, { recursive: true });
    if (config.scenario === 'performance') {
      await require('./performance.cjs').run(host, config);
    } else if (config.scenario === 'budget') {
      await sharedBudget();
    } else if (config.scenario === 'a2a') {
      await queuedPeer();
    } else if (config.scenario === 'parallel') {
      await parallelTools();
    } else if (config.scenario === 'graphemes') {
      await graphemeWidth();
    } else if (config.scenario === 'edge') {
      await liveEdge();
    } else {
      await settle(text => text.includes('turn 1') && text.includes('❯'));
      child.write('DraftSurvivesResize');
      await settle(text => text.includes('DraftSurvivesResize'));
      check('initial');
      for (const [cols, rows] of [[240,40], [100,40], [240,40], [80,40], [240,40],
        [60,40], [240,40], [60,18], [240,40]]) {
        const started = Date.now();
        resizeTracked(cols, rows);
        await settle(text => text.includes('DraftSurvivesResize')
          && text.split('\n').some(line => line === '─'.repeat(cols)), started);
        check(`${cols}x${rows}`);
      }
      const rapidStarted = Date.now();
      for (const cols of [200, 90, 140, 70, 240]) { resizeTracked(cols, 40); await sleep(10); }
      await settle(text => text.includes('DraftSurvivesResize') && text.includes('─'.repeat(240)), rapidStarted);
      check('rapid');
      child.write('\x15');
      await settle(text => !text.includes('DraftSurvivesResize'));
    }
    child.write('/exit');
    await settle(text => text.includes('❯ /exit'));
    child.write('\r');
    for (let i = 0; i < 250; i++) {
      if (state.exitCode === undefined && process.platform === 'win32') state.exitCode = child._agent?.exitCode;
      if (state.exited && state.exitCode !== undefined && !state.pending) break;
      await sleep(20);
    }
    assert(state.exited, 'scode did not exit');
    assert.equal(state.exitCode, 0);
    console.log('SCODE_XTERM_RESIZE_PASS');
  } finally {
    await close();
  }
}
run().then(() => process.exit(0)).catch(error => { console.error(error); process.exit(1); });
