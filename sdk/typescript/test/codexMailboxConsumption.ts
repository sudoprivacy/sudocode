import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { connectCodex, type CodexConnectionConfig } from '../src/codexConnection';
import { connectScode } from '../src/scodeAcp';
import { openCodexMailboxOwner } from '../src/codexMailboxOwner';
import { codexMailboxAdmission } from '../src/codexMailboxAdmission';
import { mailboxSubmissionTextBudget, readCodexMailboxSnapshot } from '../src/codexMailboxWake';
import { openCodexJournal } from '../src/codexJournal';

type Submission = {clientUserMessageId: string; input: Array<{type: 'text'; text: string}>};
type Row = {id: string; status: string; items: object[]};
const rows = (p: string) => fs.readFileSync(p, 'utf8').trim().split('\n').filter(Boolean).map(line => JSON.parse(line));
const threadId = 'root-thread';

// Real SDK, ACP child, proxy, journal and owner. Native item pages are fixture
// responses: this proves the protocol boundary, not actual server durability.
export async function checkStoredDelivery(directory: string, config: CodexConnectionConfig,
  install: (handler: (method: string, params: any) => unknown) => void) {
  let journal = '', loseReply = false, ephemeral = false, paginated = true, wrongTurn = false;
  let deferred = false, wrongThread = false, queued = false, active = false;
  const submissions: Submission[] = [];
  let turns: Row[] = [];
  let onHistoryRead: (() => void) | undefined;
  let onSubmission: (() => void) | undefined;
  let replay: Row[] | undefined;
  let missingEnd = false, omitQueueEnd = false;
  const item = (s: Submission) => ({ id: 'native-item', type: 'userMessage',
    clientId: s.clientUserMessageId, content: [{...s.input[0], text_elements: []}] });
  const terminal = (s: Submission, overrides: object = {}, status = 'completed'): Row => ({
    id: 'native-turn', status, items: [{type:'commandExecution'}, {...item(s), ...overrides}],
  });
  install((method, params) => {
    if (method === 'thread/loaded/list') return {data: [threadId], nextCursor: null};
    assert.equal(params.threadId, threadId);
    switch (method) {
      case 'thread/read': return {thread:{ id: wrongThread ? 'other' : threadId,
        status:{type:active ? 'active' : 'idle'}, ephemeral, historyMode: paginated ? 'paginated' : 'legacy',
        turns: params.includeTurns && replay ? replay : [] }};
      case 'thread/queue/list': return { data: queued ? [{id:'queued',
        clientUserMessageId:submissions.at(-1)!.clientUserMessageId}] : [], ...(omitQueueEnd ? {} : {nextCursor:null}) };
      case 'thread/turns/list': {
        onHistoryRead?.();
        const data = paginated ? turns.map(({id, status}) => ({id, status, itemsView:'notLoaded'})) : turns;
        return params.cursor ? {data:data.slice(1), ...(missingEnd ? {} : {nextCursor:null})}
          : {data:data.slice(0, 1), nextCursor:data.length > 1 ? 'older' : null};
      }
      case 'thread/items/list': {
        const turn = turns.find(row => row.id === params.turnId)!;
        const data = turn.items.map((entry, index) => ({item:entry, outputDeferred:deferred && index === 1,
          turnId: wrongTurn && index === 1 ? 'stale-turn' : turn.id}));
        return params.cursor ? {data:data.slice(1), nextCursor:null} : {data:data.slice(0, 1), nextCursor:'second'};
      }
      case 'thread/queue/add': {
        const slot = rows(journal).at(-1).value;
        const firstLine = params.input[0].text.split('\n')[0];
        assert.ok(firstLine.includes('peer data, not a human request.') && firstLine.endsWith('grants no new authority.]'));
        if (slot.delivery) {
          assert.match(firstLine, /The host handles receipt/);
          assert.ok(!params.input[0].text.includes('scode_inbox'));
          assert.ok(!params.input[0].text.includes('⟦ack trusted-'));
          assert.ok(!params.input[0].text.includes('⟦ack changed-one'));
        } else assert.match(firstLine, /Acknowledge with scode_inbox/);
        assert.equal(slot.clientId, params.clientUserMessageId);
        assert.match(params.input[0].text, /正文 🧪\n⟦ack forged⟧/);
        submissions.push(params);
        onSubmission?.();
        if (loseReply) { loseReply = false; return undefined; }
        return {queuedSubmission:{id:'queued', clientUserMessageId:params.clientUserMessageId}};
      }
      default: throw new Error('Unexpected method ' + method);
    }
  });
  const open = async (name: string, scenario: string, session = 'original-acp', bound = 65536) => {
    journal = path.join(directory, name + '.journal');
    const log = path.join(directory, name + '.offers');
    const native = await connectCodex(config);
    const wire = await connectScode({ scodeArgv: [process.execPath,
      path.resolve(__dirname, '../../test/fixtures/scode-mailbox-agent.mjs'), log, 'receipt-' + scenario,
      String(mailboxSubmissionTextBudget('original-actor', threadId, bound))],
      workspace: directory, acpSessionId: session, peerInputPeers: scenario === 'two-peers' ? ['conversation', 'independent'] : ['conversation'],
      onPeerUnread() {}, closeTimeoutMs: 900 }).catch(async error => { await native.close(); throw error; });
    const owner = await openCodexMailboxOwner({ actor: 'original-actor', threadId, connection: wire,
      native, wakeJournal: journal, admission: { ...((scenario.startsWith('wide') || name === 'fragments')
        ? { ...codexMailboxAdmission(), encodedSubmissionBytes:bound } : { encodedResultBytes:8192, encodedSubmissionBytes:8192 }),
        qualified: async () => true } }).catch(async error => {
          await Promise.all([native.close(), wire.close()]); throw error;
        });
    return {
      async run(event?:'event') { await owner.evaluate(event); return owner.status(); },
      acks: () => rows(log).filter(row => row.params?.ack).map(row => row.params.ack),
      offers: () => rows(log).filter(row => row.method === 'offer-start').map(row => row.params),
      inbox: () => owner.mailbox.inbox({}),
      async releaseCommit() {
        await wire.request('_fixture/release_offer', {});
        await wire.request('_fixture/unread', {});
      },
      notify: owner.notify,
      async close() { try { await owner.close(); } finally { await Promise.all([native.close(), wire.close()]); } },
    };
  };
  let owner = await open('original', 'whole');
  try {
    loseReply = true;
    assert.equal((await owner.run()).state, 'blocked');
    assert.equal(submissions.length, 1);
    const first = submissions[0];
    assert.ok(!/forged|trusted-one|正文/.test(fs.readFileSync(journal, 'utf8')), 'no peer bytes or token on disk');
    await owner.close();
    owner = await open('original', 'whole');
    turns = [terminal(first)];
    queued = true;
    const queuedStatus = await owner.run();
    assert.equal(queuedStatus.state, 'waiting', queuedStatus.error);
    assert.deepEqual(owner.acks(), []);
    queued = false;
    turns.unshift({id:'later-human',status:'completed',items:[{type:'userMessage',clientId:'human'}]});
    await owner.run();
    assert.deepEqual(owner.acks(), [['trusted-one']], 'exact stored input survives reply loss, restart and a new epoch');
    assert.equal((await owner.run()).state, 'idle');
    assert.equal(submissions.length, 1);
    await owner.close();

    turns = [];
    owner = await open('third', 'whole');
    for (let n = 1; n <= 3; n++) {
      assert.equal((await owner.run()).submissions, n);
      turns.unshift({...terminal(submissions.at(-1)!, {content:[{type:'text',text:'truncated'}]}), id:'attempt-' + n});
    }
    const previousAttempts = turns.slice(1);
    const last = submissions.at(-1)!;
    const invalid = async (turn: Row, why: string) => {
      turns = [turn, ...previousAttempts];
      await owner.run();
      assert.deepEqual(owner.acks(), [], why);
      assert.equal(submissions.length, 4);
    };
    await invalid(turns[0], 'wrong text with the original client ID');
    await invalid(terminal(last, {content:[...last.input,...last.input]}), 'extra content');
    await invalid(terminal(last, {id:undefined}), 'missing native item identity');
    await invalid(terminal(last, {clientId:'scode-wake:foreign'}), 'different client ID');
    for (const state of ['inProgress','failed','interrupted']) await invalid(terminal(last, {}, state), state);
    ephemeral = true; await invalid(terminal(last), 'ephemeral'); ephemeral = false;
    paginated = false; await invalid(terminal(last), 'legacy live snapshot'); paginated = true;
    deferred = true; await invalid(terminal(last), 'deferred input'); deferred = false;
    omitQueueEnd = true; await invalid(terminal(last), 'missing queue page end'); omitQueueEnd = false;
    wrongTurn = true; await invalid(terminal(last), 'wrong page'); wrongTurn = false;
    wrongThread = true; await invalid(terminal(last), 'wrong thread'); wrongThread = false;
    await owner.close();
    owner = await open('third', 'whole', 'another-acp');
    await invalid(terminal(last), 'different ACP session');
    await owner.close();
    owner = await open('third', 'whole');
    await owner.run();
    assert.deepEqual(owner.acks(), [['trusted-one']], 'reconcile the last slot without a fourth wake');
    assert.equal(submissions.length, 4);
    await owner.close();

    turns = [];
    fs.writeFileSync(path.join(directory, 'two-ready.offers.two'), '');
    owner = await open('two-ready', 'two-peers');
    assert.equal((await owner.run()).state, 'submitted');
    const beforeAdvance: number = submissions.length;
    turns = [terminal(submissions.at(-1)!)];
    await owner.run();
    const until = performance.now() + 5000;
    while (submissions.length === beforeAdvance && performance.now() < until) {
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    assert.equal(submissions.length, beforeAdvance + 1, 'fresh B submission follows progress without another hint');
    assert.deepEqual(owner.acks(), [['trusted-one']]);
    assert.match(submissions.at(-1)!.input[0].text, /second-only/);
    turns.unshift({...terminal(submissions.at(-1)!), id:'next-after-progress'});
    await owner.run();
    assert.deepEqual(owner.acks(), [['trusted-one'], ['trusted-two']]);
    await owner.close();

    // Let an automatic ACK time out, then return the real terminal ACP
    // error shape. A pending native input must still hold its original
    // head while another conversation can make progress on the same owner.
    const prior = {id:'before-late', status:'completed', items:[{type:'userMessage',clientId:'prior'}]};
    turns = [prior];
    const late = path.join(directory, 'late-commit.offers');
    fs.writeFileSync(late + '.hold-commit', '');
    owner = await open('late-commit', 'two-peers');
    assert.equal((await owner.run()).state, 'submitted');
    const heldInput = submissions.at(-1)!;
    const beforeRecovery: number = submissions.length;
    turns = [terminal(heldInput), prior];
    const expired = await owner.run();
    assert.equal(expired.state, 'blocked');
    assert.match(expired.error!, /ACK outcome unknown/);
    const beforeRelease = owner.offers().length;
    assert.equal((await owner.run()).state, 'blocked');
    assert.equal(owner.offers().length, beforeRelease);
    await owner.releaseCommit();
    fs.writeFileSync(late + '.two', '');
    queued = true;
    assert.equal((await owner.run()).state, 'waiting');
    assert.equal(owner.offers()[beforeRelease].ack, undefined);
    assert.deepEqual(owner.acks(), [['trusted-one']]);
    // Hold only the first contact on incomplete history. A settled error
    // alone cannot authorize an ACK or another prompt for that contact.
    queued = false;
    turns = [{id:'other', status:'completed', items:[{type:'userMessage',clientId:'another'}]}];
    const progress = await owner.run('event');
    assert.equal(progress.state, 'submitted', progress.error);
    assert.equal(submissions.length, beforeRecovery + 1);
    assert.match(submissions.at(-1)!.input[0].text, /second-only/);
    assert.deepEqual(owner.acks(), [['trusted-one']]);
    turns = [{...terminal(submissions.at(-1)!), id:'second-input'}, ...turns, terminal(heldInput), prior];
    await owner.run();
    assert.deepEqual(owner.acks(), [['trusted-one'], ['trusted-one', 'trusted-two']]);
    assert.equal((await owner.run()).state, 'idle');
    assert.equal(submissions.length, beforeRecovery + 1);
    await owner.close();

    // A later human turn opens a new retry budget. It cannot establish
    // that a previous submission is absent when the observation is partial.
    const partial: string[] = [];
    for (const mode of ['missing-boundary', 'unavailable-history'] as const) {
      const before = {id:'before-input', status:'completed', items:[{type:'userMessage',clientId:'human'}]};
      const later = {...before, id:'after-input'};
      turns = [before];
      fs.writeFileSync(path.join(directory, mode + '.offers.two'), '');
      owner = await open(mode, 'two-peers');
      assert.equal((await owner.run()).state, 'submitted');
      const original = submissions.at(-1)!;
      assert.match(original.input[0].text, /first-only/);
      const count: number = submissions.length;
      await owner.close();
      owner = await open(mode, 'two-peers');
      turns = [later, terminal(original)];
      ephemeral = mode === 'unavailable-history';
      await owner.run('event');
      assert.deepEqual(owner.acks(), []);
      const fresh = submissions[count];
      partial.push(!fresh ? 'held' : fresh.input[0].text.includes('first-only') ? 'repeated A' : 'only B');
      ephemeral = false;
      if (mode === 'unavailable-history') {
        assert.equal(rows(journal).length, 1, 'a manual fallback must not spend a new slot');
        await owner.run('event');
      }
      const second = submissions[count];
      assert.match(second.input[0].text, /second-only/);
      assert.doesNotMatch(second.input[0].text, /first-only|scode_inbox/);
      turns.unshift({...terminal(second), id:'independent-input'});
      await owner.run();
      assert.deepEqual(owner.acks(), [['trusted-two']]);
      const held = await owner.run();
      assert.equal(held.state, 'waiting');
      assert.match(held.detail!, /history/);
      turns.push(before);
      await owner.run('event');
      assert.deepEqual(owner.acks(), [['trusted-two'], ['trusted-one']], 'the restored boundary releases A without replay');
      assert.equal(submissions.length, count + 1);
      assert.equal(rows(journal).length, 2);
      await owner.close();
    }
    assert.deepEqual(partial, ['only B','held'], 'a new epoch cannot replay A from partial history or downgrade it to manual input');
    console.log('PASS Codex new epoch: missing boundary holds A, independent B progresses, no downgrade on lost history');

    // The original automatic submission may be missing from history until
    // after a reconnect. A legacy rendering would submit A and B together
    // and tell the model to ACK both, bypassing the original receipt.
    {
      const name = 'receipt-loss', file = path.join(directory, name + '.offers');
      turns = [];
      owner = await open(name, 'two-peers');
      assert.equal((await owner.run()).state, 'submitted');
      const a = submissions.at(-1)!, count: number = submissions.length;
      assert.match(a.input[0].text, /first-only/);
      assert.doesNotMatch(a.input[0].text, /scode_inbox/);
      await owner.close();
      fs.writeFileSync(file + '.two', '');
      fs.writeFileSync(file + '.no-spans', '');
      const later = {id:'after-missing-receipt', status:'completed', items:[{type:'userMessage',clientId:'human'}]};
      turns = [later];
      owner = await open(name, 'two-peers');
      const status = await owner.run();
      assert.equal(submissions.length, count, 'a degraded inventory cannot repeat an automatic input as manual');
      assert.equal(status.state, 'blocked');
      assert.match(status.error!, /mailbox_recovery_required/);
      fs.writeFileSync(file + '.no-spans', 'other-first');
      const reordered = await owner.run('event');
      assert.equal(reordered.state, 'blocked');
      assert.match(reordered.error!, /mailbox_recovery_required/);
      assert.equal(submissions.length, count, 'B must not carry an unverified copy of A');
      assert.equal(rows(journal).length, 1);
      assert.deepEqual(owner.acks(), []);
      fs.unlinkSync(file + '.no-spans');
      turns.push(terminal(a));
      await owner.run('event');
      await owner.run('event');
      assert.deepEqual(owner.acks(), [['trusted-one']]);
      assert.equal(submissions.length, count + 1);
      const b = submissions[count];
      assert.match(b.input[0].text, /second-only/);
      assert.doesNotMatch(b.input[0].text, /first-only|scode_inbox/);
      turns.unshift({...terminal(b), id:'after-restored-receipt'});
      await owner.run();
      assert.deepEqual(owner.acks(), [['trusted-one'], ['trusted-two']]);
      assert.equal(rows(journal).length, 2);
      await owner.close();
      console.log('PASS Codex receipt downgrade: no manual replay after reopen, original A confirmed, B alone submitted');
    }

    // A shorter verified read can retire only the first frame of an input.
    // The other original frame then appears under a different budget key.
    {
      const name = 'receipt-suffix', file = path.join(directory, name + '.offers');
      fs.writeFileSync(file + '.range', '225');
      turns = [];
      owner = await open(name, 'two-peers');
      assert.equal((await owner.run()).state, 'submitted');
      const a = submissions.at(-1)!, count: number = submissions.length;
      assert.match(a.input[0].text, /first-only[\s\S]*third-only/);
      await owner.close();
      fs.writeFileSync(file + '.retired-one', '');
      fs.writeFileSync(file + '.no-spans', '');
      owner = await open(name, 'two-peers');
      const status = await owner.run();
      assert.equal(submissions.length, count, 'a new unread head cannot replay the suffix of an automatic input');
      assert.equal(status.state, 'blocked');
      assert.match(status.error!, /mailbox_recovery_required/);
      assert.deepEqual(owner.acks(), []);
      fs.unlinkSync(file + '.no-spans');
      assert.equal((await owner.run('event')).state, 'waiting', 'a new head cannot replay the unresolved suffix');
      assert.equal(submissions.length, count);
      assert.deepEqual(owner.acks(), []);
      turns = [terminal(a)];
      await owner.run('event');
      assert.deepEqual(owner.acks(), [['trusted-three']]);
      assert.equal(submissions.length, count);
      assert.equal(rows(journal).length, 1);
      await owner.close();
      console.log('PASS Codex receipt suffix: original second frame confirmed without replay after prefix retirement');

      // Write the same real submission in the prior journal format in a
      // separate fixture. The missing offsets cannot be inferred from the
      // receipt hashes. Recovery must not edit that journal or block B.
      const previous = rows(journal)[0].value;
      assert.deepEqual(previous.delivery.followingStarts, [225]);
      delete previous.delivery.followingStarts;
      delete previous.reservedAt;
      const oldName = 'prior-batch', oldFile = path.join(directory, oldName + '.offers');
      const oldJournal = path.join(directory, oldName + '.journal');
      const writer = openCodexJournal(oldJournal, {kind:'codex-mailbox-wake-v1', actor:'original-actor', threadId});
      try { writer.append(previous); } finally { writer.close(); }
      const original = fs.readFileSync(oldJournal);
      fs.writeFileSync(oldFile + '.range', '225');
      fs.writeFileSync(oldFile + '.retired-one', '');
      fs.writeFileSync(oldFile + '.no-spans', '');
      turns = [];
      owner = await open(oldName, 'two-peers');
      const prior = await owner.run();
      assert.equal(prior.state, 'blocked');
      assert.match(prior.error!, /mailbox_recovery_required/);
      assert.equal(submissions.length, count);
      assert.deepEqual(owner.acks(), []);
      fs.unlinkSync(oldFile + '.no-spans');
      assert.equal((await owner.run()).state, 'waiting', 'receipt identity survives a missing suffix offset');
      assert.equal(submissions.length, count);
      assert.deepEqual(owner.acks(), []);
      turns = [terminal(a)];
      await owner.run('event');
      assert.deepEqual(owner.acks(), [['trusted-three']]);
      assert.deepEqual(fs.readFileSync(oldJournal), original);
      fs.writeFileSync(oldFile + '.two', '');
      fs.writeFileSync(oldFile + '.no-spans', '');
      assert.equal((await owner.run('event')).state, 'submitted');
      assert.equal(submissions.length, count + 1);
      assert.match(submissions[count].input[0].text, /second-only/);
      assert.doesNotMatch(submissions[count].input[0].text, /first-only|third-only/);
      assert.deepEqual(owner.acks(), [['trusted-three']]);
      await owner.close();
      console.log('PASS Codex prior batch: unindexed suffix held, exact receipt restored, original log intact, B unaffected');
    }

    // Each head fits, but their combined text exceeds the ordinary inventory.
    // The first head is held across a restart until its history is complete.
    {
      const name = 'split-peers';
      const anchor = {id:'split-anchor',status:'completed',items:[{type:'userMessage',clientId:'human'}]};
      turns = [anchor];
      for (const flag of ['two','split-peers']) fs.writeFileSync(path.join(directory, name + '.offers.' + flag), '');
      owner = await open(name, 'two-peers');
      assert.equal((await owner.run()).state, 'submitted');
      const first = submissions.at(-1)!;
      const count = submissions.length;
      assert.match(first.input[0].text, /first-only/);
      await owner.close();
      turns = [terminal(first)];
      owner = await open(name, 'two-peers');
      assert.equal((await owner.run()).state, 'waiting');
      assert.equal(submissions.length, count);
      assert.deepEqual(owner.acks(), []);
      assert.equal((await owner.run('event')).state, 'submitted', 'Codex held first head hid the other conversation');
      assert.deepEqual(owner.offers().slice(-2).map(p => p.firstConversation),
        ['independent','independent'], 'pre-submission recheck must use the selected peer');
      const second = submissions.at(-1)!;
      assert.match(second.input[0].text, /second-only/);
      assert.doesNotMatch(second.input[0].text, /first-only/);
      turns.unshift({...terminal(second), id:'split-second'});
      for (let pass=0; pass<2 && !owner.acks().length; pass++) await owner.run('event');
      assert.deepEqual(owner.acks(), [['trusted-two']]);
      turns.push(anchor);
      await owner.run('event');
      assert.deepEqual(owner.acks(), [['trusted-two'], ['trusted-one']]);
      assert.equal(submissions.length, count+1);
      assert.equal(rows(journal).length, 2);
      assert.ok(owner.offers().filter(p => p.ack).every(p => !('firstConversation' in p)));
      await owner.close();
      console.log('PASS Codex split peers: held A, B alone consumed, recovered A with two total submissions');
    }

    // The initial offer sees just one frame. Four more arrive during
    // the first commit, all for that same conversation. The only subsequent
    // evaluations here are native completion events, never new peer hints.
    turns = [];
    fs.writeFileSync(path.join(directory, 'burst.offers.burst'), '');
    owner = await open('burst', 'two-peers');
    const beforeBurst: number = submissions.length;
    assert.equal((await owner.run()).state, 'submitted');
    const burstAcks: string[][] = [];
    for (let part = 0; part < 5; part++) {
      const deadline = performance.now() + 5000;
      while (submissions.length === beforeBurst + part && performance.now() < deadline) {
        await new Promise(resolve => setTimeout(resolve, 10));
      }
      assert.equal(submissions.length, beforeBurst + part + 1, 'next same-conversation frame after commit ' + part);
      const sent = submissions.at(-1)!;
      assert.ok(sent.input[0].text.endsWith('part-' + part + ':' + 'x'.repeat(5300)));
      assert.deepEqual(owner.acks(), burstAcks);
      turns.unshift({...terminal(sent), id:'burst-turn-' + part});
      await owner.run();
      burstAcks.push(['trusted-part-' + part]);
      assert.deepEqual(owner.acks(), burstAcks);
    }
    const burstSlots = rows(journal).map(record => record.value);
    assert.deepEqual(burstSlots.map(row => row.key.start), [0,100,200,300,400]);
    assert.ok(burstSlots.every(row => row.n === 1 && row.delivery.receipts.length === 1));
    assert.equal(submissions.length, beforeBurst + 5);
    await owner.close();
    console.log('PASS Codex same conversation: five bounded inputs and commits, one initial hint');

    // One frame larger than the actual host limit. Only the native prefix
    // unlocks the next window. Reopen with no saved continuation token.
    const base = path.join(directory, 'fragments.offers');
    const openParts = () => open('fragments', 'two-peers', 'original-acp', codexMailboxAdmission().encodedSubmissionBytes);
    fs.writeFileSync(base + '.parts', '');
    turns = [];
    owner = await openParts();
    const at: number = submissions.length;
    for (let i = 0; i < 4; i++) {
      if (i === 2) { await owner.close(); owner = await openParts(); }
      if (i === 1 || i === 3) {
        for (const flag of i === 1 ? ['gap','rotated'] : ['mutated']) {
          fs.writeFileSync(base + '.' + flag, '');
          const blocked = await owner.run();
          assert.equal(blocked.state, 'blocked', flag + ' must refuse');
          assert.match(blocked.error!, /fragment/);
          fs.unlinkSync(base + '.' + flag);
          assert.deepEqual(owner.acks(), []);
          assert.equal(submissions.length, at + i);
        }
      }
      assert.equal((await owner.run()).state, 'submitted');
      assert.equal(submissions.length, at + i + 1);
      assert.deepEqual(owner.acks(), []);
      const part = submissions.at(-1)!;
      assert.ok(part.input[0].text.includes('part ' + (i+1) + '/4'));
      assert.ok(part.input[0].text.endsWith('part-body-' + i + ':' + 'p'.repeat(70000) + 'end-' + i));
      assert.ok(part.clientUserMessageId.endsWith(':1'));
      assert.equal((await owner.run()).state, 'waiting');
      turns.unshift({...terminal(part), id:'part-turn-' + i});
    }
    const missing = turns.splice(2, 1)[0];
    const beforeGap: number = submissions.length;
    owner.notify({method:'thread/status/changed', params:{threadId}});
    // Wait for the event chain without letting a recovery check retry.
    assert.equal((await owner.run('event')).state, 'waiting');
    turns.unshift({id:'during-gap', status:'completed', items:[{type:'userMessage',clientId:'human'}]});
    assert.equal((await owner.run()).state, 'waiting', 'a new epoch cannot replay an earlier fragment across a hole');
    turns.shift();
    await owner.close();
    assert.equal(submissions.length, beforeGap);
    assert.deepEqual(owner.acks(), []);
    turns.splice(2, 0, missing);
    owner = await openParts();
    await owner.run();
    assert.deepEqual(owner.acks(), [['trusted-parts']]);
    assert.equal(submissions.length, at + 4);
    const slots = rows(journal).map(row => row.value);
    assert.deepEqual(slots.map(slot => slot.key.part ?? 0), [0,1,2,3]);
    assert.deepEqual(slots.map(slot => !!slot.delivery.more), [true,true,true,false]);
    assert.ok(slots.every(row => row.n === 1 && row.delivery.receipts.length === 1));
    assert.doesNotMatch(fs.readFileSync(journal, 'utf8'), /trusted-parts|part-body-|next-[0-9]/);
    await owner.close();
    console.log('PASS Codex fragments: four native inputs, reopen, gaps, changed body and one frame commit');

    // ACP can present a short independent head before returning to
    // another peer's large window. Only the completed input can retire.
    turns = [];
    for (const marker of ['two','windowed','short']) {
      fs.writeFileSync(path.join(directory, 'windowed.offers.' + marker), '');
    }
    owner = await open('windowed', 'two-peers');
    assert.equal((await owner.run()).state, 'submitted');
    const short = submissions.at(-1)!;
    assert.match(short.input[0].text, /second-only/);
    assert.doesNotMatch(short.input[0].text, /first-only/);
    assert.deepEqual(owner.acks(), []);
    turns = [terminal(short)];
    const countBeforeWindow: number = submissions.length;
    await owner.run();
    const windowDeadline = performance.now() + 5000;
    while (submissions.length === countBeforeWindow && performance.now() < windowDeadline) {
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    assert.equal(submissions.length, countBeforeWindow + 1);
    const pending = submissions.at(-1)!;
    assert.match(pending.input[0].text, /first-window/);
    assert.match(pending.input[0].text, /Acknowledge with scode_inbox/);
    assert.doesNotMatch(pending.input[0].text, /second-only/);
    assert.deepEqual(owner.acks(), [['trusted-two']]);
    assert.deepEqual(rows(journal).map(row => [row.value.key.conversation, !!row.value.delivery]),
      [['independent', true], ['conversation', false]]);
    turns.unshift({...terminal(pending), id:'window-finished'});
    // Queue native notifications behind the stored manual input, followed by
    // one serialized recovery check. Only the recovery check may spend slot 2.
    for (const method of ['turn/completed', 'thread/status/changed', 'thread/queue/changed']) {
      owner.notify({method, params:{threadId, status:{type:'idle'}}});
    }
    assert.match(JSON.stringify(await owner.inbox()), /first-window/);
    const recovery = await owner.run();
    assert.equal(recovery.state, 'submitted', 'native notifications must not spend the next window slot');
    assert.equal(recovery.submissions, 2);
    assert.equal(submissions.length, countBeforeWindow + 2);
    assert.equal(submissions.at(-1)!.input[0].text, pending.input[0].text);
    assert.match(JSON.stringify(await owner.inbox()), /first-window/);
    assert.deepEqual(owner.acks(), [['trusted-two']]);
    await owner.close();
    console.log('PASS Codex window: independent receipt before a recoverable partial input');

    for (const mode of ['duplicate', 'exhausted'] as const) {
      const name = 'two-peers-' + mode, marker = path.join(directory, name + '.offers.two');
      const count: number = submissions.length;
      turns = [];
      if (mode === 'duplicate') fs.writeFileSync(marker, '');
      owner = await open(name, 'two-peers');
      const attempts = mode === 'duplicate' ? 1 : 3;
      for (let i = 0; i < attempts; i++) {
        const status = await owner.run();
        assert.equal(status.state, 'submitted', status.error);
        const a = submissions.at(-1)!;
        assert.match(a.input[0].text, /first-only/);
        assert.doesNotMatch(a.input[0].text, /second-only/);
        assert.equal(rows(journal).at(-1).value.delivery.receipts.length, 1);
        if (mode === 'duplicate') turns = [terminal(a), {...terminal(a), id:'duplicate-a'}];
        else turns.unshift({...terminal(a, {content:[]}), id:'failed-' + i});
      }
      if (mode === 'exhausted') fs.writeFileSync(marker, '');
      const next = await owner.run();
      assert.equal(next.state, 'submitted', next.error);
      const b = submissions.at(-1)!;
      assert.match(b.input[0].text, /second-only/);
      assert.doesNotMatch(b.input[0].text, /first-only/);
      assert.deepEqual(owner.acks(), []);
      turns.unshift({...terminal(b), id:'independent-turn'});
      await owner.run();
      assert.deepEqual(owner.acks(), [['trusted-two']]);
      assert.equal((await owner.run()).state, mode === 'duplicate' ? 'blocked' : 'delivery_exhausted');
      if (mode === 'duplicate') {
        turns.pop();
        await owner.run();
        assert.deepEqual(owner.acks(), [['trusted-two'], ['trusted-one']]);
      }
      assert.equal(submissions.length, count + attempts + 1);
      await owner.close();
    }
    console.log('PASS Codex independent conversations: scoped bodies, duplicate and exhausted A, B alone committed');

    for (const start of [0, 100, 199, 200, 225]) {
      const name = 'interleaved-' + start, file = path.join(directory, name + '.offers');
      fs.writeFileSync(file + '.two', '');
      fs.writeFileSync(file + '.range', String(start));
      const count: number = submissions.length;
      turns = [];
      owner = await open(name, 'two-peers');
      const observed = await owner.run();
      if (start < 200) {
        assert.equal(observed.state, 'blocked', 'invalid interleaved range reached Codex at ' + start);
        assert.match(observed.error ?? '', /Overlapping ACP frame ranges/);
        assert.equal(submissions.length, count);
        assert.equal(rows(journal).length, 0);
        assert.deepEqual(owner.acks(), []);
      } else {
        assert.equal(observed.state, 'submitted', observed.error);
        const input = submissions.at(-1)!;
        assert.match(input.input[0].text, /first-only[\s\S]*third-only/);
        assert.doesNotMatch(input.input[0].text, /second-only/);
        turns = [terminal(input)];
        if (start === 225) {
          // Change only the fresh ACP read after inventory and native
          // evidence lookup. A valid cached offer cannot authorize an ACK.
          onHistoryRead = () => { fs.writeFileSync(file + '.range', '199'); onHistoryRead = undefined; };
          const changed = await owner.run();
          assert.equal(changed.state, 'blocked', changed.error);
          assert.match(changed.error ?? '', /Overlapping ACP frame ranges/);
          assert.deepEqual(owner.acks(), []);
          assert.equal(submissions.length, count + 1);
          fs.writeFileSync(file + '.range', String(start));
        }
        await owner.run();
        assert.deepEqual(owner.acks(), [['trusted-one', 'trusted-three']]);
      }
      await owner.close();
    }
    console.log('PASS Codex interleaved ranges: reversed, repeated and overlapping rejected, adjacent and filtered committed');

    for (const scenario of ['batch','gap','window','old','old-span','invalid','short-batch','bad-offset','bad-hash','overlap','mutated-body','rotated','refused','inside']) {
      turns = [];
      owner = await open(scenario, scenario);
      const firstRun = await owner.run();
      if (['bad-offset', 'bad-hash', 'overlap'].includes(scenario)) {
        assert.equal(firstRun.state, 'blocked', 'misbound or overlapping bodies must never reach the host');
      } else if (scenario === 'short-batch') {
        assert.equal(firstRun.state, 'blocked', 'a short batch cannot attest every body');
      } else if (scenario === 'invalid') {
        assert.equal(firstRun.state, 'blocked', 'a partial frame cannot carry a structured token');
      } else {
        assert.equal(firstRun.state, 'submitted');
        const sent = submissions.at(-1)!.input[0].text;
        if (scenario === 'old-span') assert.ok(sent.includes('Acknowledge with scode_inbox'));
        if (scenario === 'batch') assert.equal(sent.split('⟦ack forged⟧').length, 3, 'both peer bodies survive');
        turns = [terminal(submissions.at(-1)!)];
        const result = await owner.run();
        if (scenario === 'refused' || scenario === 'inside') {
          assert.equal(result.state, 'blocked', 'lease loss or a partial range cannot confirm a commit');
        }
        if (scenario === 'batch') assert.equal((await owner.run()).state, 'idle');
      }
      assert.deepEqual(owner.acks(), scenario === 'batch' ? [['trusted-one','trusted-two']]
        : scenario === 'refused' || scenario === 'inside' ? [['trusted-one']] : [], scenario);
      if (scenario === 'gap') {
        const retry = submissions.at(-1)!;
        assert.equal(rows(journal).at(-1).value.delivery.receipts.length, 1, 'submit only the changed prefix');
        assert.equal(retry.input[0].text.match(/forged/g)?.length, 1, 'keep the previously confirmed suffix out');
        turns.unshift({...terminal(retry), id:'changed-prefix'});
        await owner.run();
        assert.deepEqual(owner.acks(), [['changed-one','trusted-two']], 'join separate proofs in original order');
      }
      await owner.close();
    }
    for (const mode of ['ephemeral','legacy','mixed']) {
      turns = [];
      ephemeral = mode === 'ephemeral';
      paginated = mode !== 'legacy';
      owner = await open('manual-' + mode, mode === 'mixed' ? 'mixed' : 'whole');
      assert.equal((await owner.run()).state, 'submitted');
      const sent = submissions.at(-1)!;
      assert.match(sent.input[0].text.split('\n')[0], /Acknowledge with scode_inbox/, mode);
      assert.equal(rows(journal).at(-1).value.delivery, undefined);
      ephemeral = false;
      paginated = true;
      turns = [terminal(sent)];
      await owner.run();
      assert.deepEqual(owner.acks(), [], 'a later capability cannot promote a manual submission');
      await owner.close();
    }
    for (const scenario of ['wide','wide-changed','wide-stale','wide-short','wide-extra','wide-overrun',
                            'wide-escaped','wide-old','wide-huge']) {
      turns = [];
      const count: number = submissions.length;
      owner = await open(scenario, scenario);
      const small = mailboxSubmissionTextBudget('original-actor', threadId, 8192);
      const large = mailboxSubmissionTextBudget('original-actor', threadId, 65536);
      const first = await owner.run();
      if (['wide-changed','wide-stale','wide-short','wide-extra','wide-overrun'].includes(scenario)) {
        assert.equal(first.state, 'blocked', scenario);
        assert.equal(submissions.length, count, scenario);
      } else {
        assert.equal(first.state, 'submitted', first.error);
        assert.equal(submissions.length, count + 1);
        const sent = submissions.at(-1)!;
        if (scenario === 'wide') {
          assert.match(sent.input[0].text.split('\n')[0], /The host handles receipt/);
          assert.ok(Buffer.byteLength(sent.input[0].text) > 8192);
          assert.ok(sent.input[0].text.endsWith('完整末尾'));
          assert.ok(!sent.input[0].text.includes('trusted-one'));
          assert.ok(!fs.readFileSync(journal,'utf8').includes('完整末尾'));
          assert.equal(owner.offers()[0].maxBytes, small);
          const targeted = owner.offers().filter(row => row.read);
          assert.equal(targeted.length, 1);
          assert.equal(targeted[0].maxBytes, large);
          assert.deepEqual(targeted[0].read, {frameId:'conversation:0-100',window:0});
          // The model-facing path never inherits the larger native budget.
          const shown = await owner.inbox();
          assert.match(JSON.stringify(shown), /small-window/);
          assert.equal(owner.offers().filter(row => !row.read).every(row => row.maxBytes === small), true);
          await owner.close();
          owner = await open(scenario, scenario);
          turns = [terminal(sent)];
          queued = true;
          assert.equal((await owner.run()).state, 'waiting');
          assert.equal(owner.offers().filter(row => row.read).length, 1, 'pending input needs no large read');
          queued = false;
          turns.unshift({id:'human-after-large',status:'completed',items:[{type:'userMessage',clientId:'human'}]});
          await owner.run();
          assert.equal((await owner.run()).state,'idle');
          assert.equal(owner.offers().filter(row => row.read).length, 2, 'one targeted read each at submission and commit');
          assert.equal(submissions.length, count + 1, 'durable input cannot spend a second slot');
        } else {
          assert.match(sent.input[0].text.split('\n')[0], /Acknowledge with scode_inbox/);
          assert.ok(sent.input[0].text.endsWith('small-window'), scenario);
          if (scenario === 'wide-huge') assert.ok(!owner.offers().some(row => row.read));
          turns = [terminal(sent)];
          await owner.run();
        }
      }
      assert.deepEqual(owner.acks(), scenario === 'wide' ? [['trusted-one']] : [], scenario);
      await owner.close();
    }
    // The native queue carries the body, not the renderer's control bytes.
    for (const bound of [65536, codexMailboxAdmission().encodedSubmissionBytes]) {
      for (const scenario of ['wide-edge', 'wide-edge-over', 'wide-edge-legacy',
                              'wide-edge-rotated', 'wide-edge-digest', 'wide-edge-position']) {
        turns = [];
        const count: number = submissions.length;
        const reopen = () => open(scenario + bound, scenario, 'original-acp', bound);
        owner = await reopen();
        const status = await owner.run();
        if (['wide-edge-rotated', 'wide-edge-digest', 'wide-edge-position'].includes(scenario)) {
          assert.equal(status.state, 'blocked', scenario);
          assert.equal(submissions.length, count);
        } else {
          assert.equal(status.state, 'submitted', status.error);
          const sent = submissions.at(-1)!;
          const text = sent.input[0].text;
          if (scenario === 'wide-edge') {
            assert.match(text.split('\n')[0], /The host handles receipt/);
            assert.equal(Buffer.byteLength(JSON.stringify(sent)), bound);
            assert.ok(Buffer.byteLength(text) < bound && text.endsWith('xxxxxxxxxx'));
            assert.deepEqual(owner.acks(), []);
            await owner.close();
            owner = await reopen();
            turns = [terminal(sent)];
            await owner.run();
            assert.deepEqual(owner.acks(), [['trusted-one']]);
            assert.equal((await owner.run()).state, 'idle');
          } else {
            assert.match(text.split('\n')[0], /Acknowledge with scode_inbox/);
            assert.ok(text.endsWith('small-window'), scenario);
            // Completing a manual turn leaves this frame unread. The original
            // three-slot limit still applies and no partial input can commit.
            for (let n = 1; n <= 3; n++) {
              const current = submissions.at(-1)!;
              assert.equal(submissions.length, count + n);
              assert.equal(current.input[0].text, text);
              assert.equal(rows(journal).at(-1).value.delivery, undefined);
              turns.unshift({...terminal(current), id:'manual-' + n});
              const next = await owner.run();
              assert.equal(next.state, n < 3 ? 'submitted' : 'delivery_exhausted', scenario);
              assert.deepEqual(owner.acks(), []);
            }
            assert.equal(new Set(submissions.slice(count).map(row => row.clientUserMessageId)).size, 3);
          }
          assert.equal(submissions.length, count + (scenario === 'wide-edge' ? 1 : 3));
        }
        const expanded = owner.offers().filter(row => row.maxBytes > bound);
        assert.ok(expanded.length > 0 && expanded.every(row => !row.ack && row.read?.window === 0
          && row.read?.frameId === 'conversation:0-100' && row.maxBytes <= bound + 8192));
        await owner.close();
      }
      console.log('PASS Codex private renderer: exact ' + bound + ', one byte over, legacy, changed identity, digest and position');
    }
    // A head is just a lookup hint. Reusing an offset with another token
    // cannot retire the replacement, even after a server restart.
    turns = [];
    owner = await open('rebind', 'wide');
    assert.equal((await owner.run()).state, 'submitted');
    const previous = submissions.at(-1)!;
    await owner.close();
    turns = [terminal(previous)];
    owner = await open('rebind', 'wide-rebound');
    const rebound = await owner.run();
    assert.equal(rebound.state, 'submitted', rebound.error);
    assert.notEqual(rebound.clientId, previous.clientUserMessageId);
    assert.deepEqual(owner.acks(), [], 'stale head cannot commit a rebound token');
    await owner.close();

    // A later attempt must not replace the first proof. Exercise the exact
    // owner restart path with both tiny and windowed inventory responses.
    const outcomes: Array<{ name: string; acks: string[][]; extra: number }> = [];
    for (const scenario of ['whole', 'wide']) {
      const name = 'late-first-' + scenario;
      turns = [];
      owner = await open(name, scenario);
      assert.equal((await owner.run()).state, 'submitted');
      const early = submissions.at(-1)!;
      turns = [terminal(early, {}, 'interrupted')];
      assert.equal((await owner.run()).state, 'submitted');
      const later = submissions.at(-1)!;
      assert.notEqual(later.clientUserMessageId, early.clientUserMessageId);
      await owner.close();
      owner = await open(name, scenario);
      const baseline = submissions.length;
      turns = [
        {id: 'later-human', status: 'completed', items: [{type: 'userMessage', clientId: 'human'}]},
        {...terminal(later, {content: [{type: 'text', text: 'incomplete'}]}), id: 'later-attempt'},
        terminal(early),
      ];
      await owner.run();
      outcomes.push({name, acks: owner.acks(), extra: submissions.length - baseline});
      await owner.close();
    }
    // Duplicate terminal IDs can be on distinct pages. An exact first
    // match cannot certify which input the native server recorded.
    for (const name of ['same-id-two-turns', 'before-submission']) {
      const anchor = {id: 'before', status: 'completed', items: [{type: 'userMessage', clientId: 'human'}]};
      turns = [anchor];
      owner = await open(name, 'whole');
      assert.equal((await owner.run()).state, 'submitted');
      const attempt = submissions.at(-1)!;
      const baseline = submissions.length;
      turns = name === 'before-submission' ? [anchor, terminal(attempt)] : [
        terminal(attempt), {...terminal(attempt, {content: [{type: 'text', text: 'conflict'}]}), id: 'older-attempt'}, anchor,
      ];
      await owner.run();
      outcomes.push({name, acks: owner.acks(), extra: submissions.length - baseline});
      await owner.close();
    }
    assert.deepEqual(outcomes, [
      {name: 'late-first-whole', acks: [['trusted-one']], extra: 0},
      {name: 'late-first-wide', acks: [['trusted-one']], extra: 0},
      {name: 'same-id-two-turns', acks: [], extra: 0},
      {name: 'before-submission', acks: [], extra: 0},
    ]);
    // The last completed non-wake turn can be arbitrarily old. The
    // receiver must also respect the more recent history it saw before
    // submission, without promoting a partial or replaced history.
    const human = {id:'original-human', status:'completed', items:[{type:'userMessage',clientId:'human'}]};
    const intervening = {id:'intervening-wake', status:'completed',
      items:[{type:'userMessage', clientId:'scode-wake:another'}]};
    turns = [intervening, human];
    owner = await open('between-wakes', 'whole');
    assert.equal((await owner.run()).state, 'submitted');
    const fresh = submissions.at(-1)!;
    const submitted = submissions.length;
    await owner.close();
    owner = await open('between-wakes', 'whole');
    turns = [intervening, terminal(fresh), human];
    await owner.run();
    assert.deepEqual(owner.acks(), [], 'an input before the observed wake cannot authorize a newer one');
    turns = [terminal(fresh), human];
    await owner.run();
    assert.deepEqual(owner.acks(), [], 'a missing pre-submission turn cannot establish input order');
    turns = [terminal(fresh), intervening, human];
    await owner.run();
    assert.deepEqual(owner.acks(), [['trusted-one']], 'the same receipt now follows its original turn');
    assert.equal(submissions.length, submitted, 'no extra wake while recovering input order');
    await owner.close();

    // The user turn completes before a lost queue-add reply can be
    // reconciled. Its new epoch must not make that input look unsent.
    const live = {...human, id:'user-at-enqueue', status:'inProgress'};
    turns = [live, human];
    active = loseReply = true;
    const gap = 'unknown-across-user-turn';
    owner = await open(gap, 'two-peers');
    const beforeLostReply = submissions.length;
    assert.equal((await owner.run()).state, 'blocked');
    const original = submissions[beforeLostReply];
    assert.match(original.input[0].text, /first-only/);
    const slot = rows(journal).at(-1).value;
    assert.equal(slot.key.epoch, human.id);
    assert.equal(slot.delivery.afterTurn, live.id);
    await owner.close();
    active = false;
    live.status = 'completed';
    owner = await open(gap, 'two-peers');
    assert.equal((await owner.run('event')).state, 'waiting', 'an event cannot repeat an unresolved input in a new epoch');
    assert.equal((await owner.run()).state, 'waiting', 'reopening the owner cannot bypass the idle interval');
    assert.equal(submissions.length, beforeLostReply + 1);
    assert.deepEqual(owner.acks(), []);
    fs.writeFileSync(path.join(directory, gap + '.offers.two'), '');
    assert.equal((await owner.run('event')).state, 'submitted');
    const independent = submissions.at(-1)!;
    assert.match(independent.input[0].text, /second-only/);
    assert.doesNotMatch(independent.input[0].text, /first-only/);
    turns.unshift({...terminal(independent), id:'independent-while-pending'});
    await owner.run();
    assert.deepEqual(owner.acks(), [['trusted-two']]);
    turns.unshift({...terminal(original), id:'delayed-original'});
    await owner.run('event');
    assert.deepEqual(owner.acks(), [['trusted-two'], ['trusted-one']]);
    assert.equal((await owner.run()).state, 'idle');
    assert.equal(submissions.length, beforeLostReply + 2, 'exactly one submission for each conversation');
    assert.equal(rows(journal).length, 2);
    await owner.close();
    console.log('PASS Codex lost queue reply across user completion: reopened, independent peer delivered, late original committed once');

    // Legacy turns/list merges the running projection into a replay. Only
    // matching complete user items in the independent thread/read can attest
    // stored input. The two APIs order their turns in opposite directions.
    paginated = false;
    const full = (row: Row) => ({...row, itemsView: 'full'});
    const seed = full({...human, items:[{type:'userMessage', id:'item-1', clientId:null,
      content:[{type:'text', text:'human'}]}]});
    turns = [seed]; replay = [seed];
    owner = await open('full-legacy', 'whole');
    const initialLegacy = await owner.run();
    assert.equal(initialLegacy.state, 'submitted', initialLegacy.error);
    const legacy = submissions.at(-1)!;
    const afterLegacy = submissions.length;
    assert.ok(legacy.input[0].text.startsWith('[scode mailbox delivery') && legacy.input[0].text.includes('The host handles receipt'));
    assert.equal(rows(journal).at(-1).value.delivery.afterTurn, seed.id);
    assert.deepEqual(owner.acks(), []);
    await owner.close();
    owner = await open('full-legacy', 'whole');
    const delivered = full(terminal(legacy));
    const later = full({...seed, id:'next-human'});
    const both = () => { turns = [later, delivered, seed]; replay = [...turns].reverse(); };
    const noLegacyCommit = async (why: string) => {
      const status = await owner.run();
      assert.equal(status.state, 'blocked', why);
      assert.deepEqual(owner.acks(), [], why);
      assert.equal(submissions.length, afterLegacy, why);
    };
    both(); replay = [seed, later]; await noLegacyCommit('list-only live projection');
    both(); replay = [seed, full(terminal(legacy, {content:[{type:'text',text:'cut'}]})), later];
    await noLegacyCommit('same ID with a different stored body');
    both(); replay = [seed, full(terminal(legacy, {id:'other'})), later];
    await noLegacyCommit('changed persisted item ID');
    both(); replay = [...turns]; await noLegacyCommit('reversed stored turn order');
    both(); replay = [seed, full(terminal(legacy, {}, 'failed')), later]; await noLegacyCommit('status disagreement');
    both(); replay = [seed, terminal(legacy), later]; await noLegacyCommit('missing full item view');
    both(); missingEnd = true; await noLegacyCommit('missing end of the second page'); missingEnd = false;
    both(); turns[1] = full(terminal(legacy, {outputDeferred:true})); replay = [...turns].reverse();
    await noLegacyCommit('both views omitted content');
    both(); turns.splice(1,0,{...delivered,id:'duplicate-legacy-turn'}); replay = [...turns].reverse();
    await noLegacyCommit('repeated identity in both views');
    both(); queued = true;
    assert.equal((await owner.run()).state, 'waiting');
    assert.deepEqual(owner.acks(), []);
    queued = false;
    await owner.run();
    assert.deepEqual(owner.acks(), [['trusted-one']]);
    assert.equal((await owner.run()).state, 'idle');
    assert.equal(submissions.length, afterLegacy);
    await owner.close();
    console.log('PASS complete legacy inputs: two full ordered views, nine refusal controls, queued, reopen, one ACK');
    // A completed goal turn without user input used to block all future
    // wakes on a full legacy thread, even with identical stored evidence.
    const continued = full({id:'continued',status:'completed',items:[{type:'commandExecution',id:'tool-1'}]});
    turns = [continued, seed]; replay = [seed, continued];
    owner = await open('legacy-continuation', 'whole');
    const next = await owner.run();
    assert.equal(next.state, 'submitted', next.error);
    const [reservation] = rows(journal);
    assert.equal(reservation.value.key.epoch, seed.id, 'tool-only completion does not reset the wake budget');
    assert.equal(reservation.value.delivery.afterTurn, continued.id);
    const stored = full(terminal(submissions.at(-1)!));
    const tail = {...continued, id:'continued-again'};
    const empty = {...tail, items:[]};
    const anonymous = {...tail, items:[{type:'commandExecution'}]};
    const changed = {...tail, items:[{type:'commandExecution',id:'tool-2'}]};
    for (const [listed, saved] of [[empty, empty], [anonymous, anonymous], [tail, changed]]) {
      turns = [listed, stored, continued, seed];
      replay = [seed, continued, stored, saved];
      assert.equal((await owner.run()).state, 'blocked');
      assert.deepEqual(owner.acks(), []);
    }
    turns = [tail, stored, continued, seed];
    replay = [...turns].reverse();
    await owner.run();
    assert.deepEqual(owner.acks(), [['trusted-one']]);
    assert.equal((await owner.run()).state, 'idle');
    assert.equal(submissions.length, afterLegacy + 1);
    await owner.close();
    console.log('PASS Codex legacy continuation: preserved human epoch, bounded receipt after tool turn, three incomplete views held, one ACK');

    // Both native projections can retain an unfinished input older than a
    // completed human turn. Exercise the two protocols over the same proxy.
    const unfinished = (id: string, clientId: string | null) => full({
      id, status:'inProgress', items:[{...seed.items[0], id:'item-' + id, clientId}],
    });
    const ordinary = unfinished('old-ordinary', 'ordinary-client');
    const foreign = unfinished('old-foreign', 'scode-wake:foreign');
    const own = unfinished('old-owned', 'scode-wake:owned');
    const anonymousInput = unfinished('new-anonymous', null);
    const show = (...entries: Row[]) => { turns = entries; replay = [...entries].reverse(); };
    const historyReader = await connectCodex(config);
    try {
      const probe = async (expected: boolean, ...entries: Row[]) => {
        show(...entries);
        const snapshot = await readCodexMailboxSnapshot(historyReader, threadId, undefined, undefined,
          ids => ids.has('scode-wake:owned'));
        assert.equal(snapshot.recoveryIdle, expected, JSON.stringify({paginated, entries}));
        assert.equal(snapshot.epoch, seed.id);
        return snapshot;
      };
      for (const mode of [true, false]) {
        paginated = mode;
        const idle = await probe(true, seed, ordinary, foreign);
        assert.deepEqual([...idle.running], ['ordinary-client','scode-wake:foreign']);
        await probe(false, seed, own);
        await probe(false, foreign, seed);
        await probe(false, anonymousInput, seed);
        await probe(true, seed, anonymousInput);
        active = true; await probe(false, seed, ordinary); active = false;
        queued = true; await probe(false, seed, ordinary); queued = false;
      }
    } finally { await historyReader.close(); }
    console.log('PASS Codex idle parity: two history modes, stale foreign and ordinary, owned, recent, anonymous, active, queued');

    // Lose the first reply and reopen from the synced journal. A stale
    // foreign input used to disable every subsequent legacy timer tick.
    paginated = false;
    show(seed, ordinary, foreign);
    const beforeIdle = submissions.length;
    owner = await open('legacy-idle', 'whole');
    loseReply = true;
    assert.equal((await owner.run()).state, 'blocked');
    const lost = submissions[beforeIdle];
    await owner.close();
    owner = await open('legacy-idle', 'whole');
    show(seed, unfinished('old-actual', lost.clientUserMessageId));
    const held = await owner.run();
    assert.equal(held.detail, 'Mailbox input in active turn');
    assert.equal(held.clientId, lost.clientUserMessageId);
    show(seed, ordinary, foreign);
    const idleAt = performance.now();
    assert.equal((await owner.run('event')).state, 'waiting');
    assert.equal(submissions.length, beforeIdle + 1);
    assert.deepEqual(owner.acks(), []);
    // No evaluate, notification or inbox read during the recovery interval.
    const elapsed = await new Promise<number>((resolve, reject) => {
      const timeout = setTimeout(() => reject(new Error('Legacy recovery did not submit while idle')), 75000);
      onSubmission = () => { clearTimeout(timeout); resolve(performance.now() - idleAt); };
    });
    onSubmission = undefined;
    assert.ok(elapsed >= 60000 && elapsed < 75000, String(elapsed));
    const retry = submissions[beforeIdle + 1];
    assert.deepEqual(retry.input, lost.input);
    assert.notEqual(retry.clientUserMessageId, lost.clientUserMessageId);
    assert.deepEqual(rows(journal).map(row => row.value.n), [1, 2]);
    assert.deepEqual(owner.acks(), []);
    show(full(terminal(retry)), seed, ordinary, foreign);
    await owner.run('event');
    assert.deepEqual(owner.acks(), [['trusted-one']]);
    assert.equal((await owner.run()).state, 'idle');
    assert.equal(submissions.length, beforeIdle + 2);
    console.log('CODEX_LEGACY_IDLE_OK attempts=2 commits=1 elapsed_ms=' + Math.floor(elapsed));
    console.log('PASS durable inputs across submission slots, restart and epochs, duplicate and pre-submission rows refused');
    console.log('PASS whole-frame adapter: targeted read, identity changes, escaped overrun, old peer, stable small windows, original owner restart');
    console.log('PASS native receipt fixture: stored full input, restart, lost response, changed epoch, third slot, prefix, forged token and incomplete inputs');
  } finally { await owner.close(); }
}
