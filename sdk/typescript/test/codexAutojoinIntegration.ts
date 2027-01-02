import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { randomUUID } from 'node:crypto';
import { channel } from 'node:diagnostics_channel';
import { once } from 'node:events';
import { createServer } from 'node:net';
import { execFileSync, spawn, type ChildProcess } from 'node:child_process';
import { WebSocketServer } from 'ws';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { codexOwnerObservation } from '../src/codexOwnerObservation';
import { MAILBOX_DELIVERY_PROVENANCE } from '../src/mailboxPresentation';
import type { CodexAutojoin, CodexAgentClaim } from '../src/codexAutojoin';
const root = path.resolve(__dirname,'../..');
const {readCodexOwnerStatus,connectCodexAutojoin,codexMailboxAdmission,sendScodeMessage,CodexEnrollmentError} = require(process.env.SCODE_AUTOJOIN_TEST_LIBRARY
  ?? path.join(root,'dist/index.cjs')) as typeof import('../src/index');
const directory = fs.mkdtempSync(path.join(os.tmpdir(),process.platform==='win32'
  ? "codex-owner ' & 🧪-" : 'codex-autojoin-'));
const workspaceAlias = path.join(directory,'workspace-alias');
fs.symlinkSync(directory,workspaceAlias,'junction');
let nativeWorkspace = workspaceAlias;
const journal = path.join(directory,'acp.jsonl');
const calls: Array<{method:string}> = [];
const enrollments: CodexAgentClaim[] = [];
const ids = Array.from({length:7},()=>randomUUID());
let offline = true;
let loaded = ids.slice(0,4);
let owner: CodexAutojoin | undefined;
let mcp: Client | undefined;
let mcpOwnerPid: number | undefined;
let firstMcpOwner: ChildProcess | undefined;
let auditFailureOwner: ChildProcess | undefined;
let windowsOwnerTask: ReturnType<typeof import('../src/codexMcp')['prepareWindowsCodexOwner']> | undefined;
let holdReads = false;
let initialNativeOffline = true;
let refuseInventory = false;
let nativeMailbox = false;
let retiringRead: {id: string; absent: boolean} | undefined;
const pendingReads: Array<()=>void> = [];
const queued: Array<{threadId:string;id:string;clientUserMessageId:string}> = [];
const server = new WebSocketServer({host:'127.0.0.1',port:0});
const proxyEnv: Record<string,string> = {SCODE_NATIVE_ENV_SENTINEL:'owned-proxy'};
for(const [key,value] of Object.entries(process.env))if(value!==undefined && key!=='CODEX_THREAD_ID')proxyEnv[key]=value;
server.on('connection',socket=>socket.on('message',bytes=>{
  const call=JSON.parse(bytes.toString());calls.push(call);
  if(call.id===undefined)return;
  if(initialNativeOffline) { socket.terminate(); return; }
  if(refuseInventory && call.method==='thread/loaded/list') {
    socket.send(JSON.stringify({jsonrpc:'2.0',id:call.id,error:{code:-32603,message:'fixture inventory unavailable'}}));
    return;
  }
  // A native server without the thread-scoped mailbox methods refuses them.
  if(!nativeMailbox && ['thread/queue/list','thread/turns/list','thread/queue/add'].includes(call.method)) {
    socket.send(JSON.stringify({jsonrpc:'2.0',id:call.id,error:{code:-32601,message:`Method not found: ${call.method}`}}));
    return;
  }
  const retiring=retiringRead;
  if(call.method==='thread/read'&&retiring&&call.params.threadId===retiring.id){
    if(retiring.absent)loaded=loaded.filter(id=>id!==retiring.id);
    socket.send(JSON.stringify({jsonrpc:'2.0',id:call.id,error:{code:-32600,message:`thread not loaded: ${retiring.id}`}}));
    return;
  }
  const thread={id:call.params?.threadId,cwd:nativeWorkspace,status:{type:'idle'},
    parentThreadId:null as string|null,threadSource:'user',ephemeral:false,canAcceptDirectInput:true,turns:[]};
  if(thread.id===ids[2]){thread.threadSource='subagent';thread.parentThreadId=ids[0];}
  if(thread.id===ids[3])thread.threadSource='guardian_review';
  if(call.method==='thread/queue/add')queued.push({threadId:call.params.threadId,id:`queued-${queued.length}`,
    clientUserMessageId:call.params.clientUserMessageId});
  const result=call.method==='initialize'?{userAgent:'fixture'}:call.method==='thread/loaded/list'
    ?{data:loaded,nextCursor:null}:call.method==='thread/read'?{thread}
      :call.method==='thread/turns/list'?{data:[],nextCursor:null}
      :call.method==='thread/queue/list'?{data:queued.filter(row=>row.threadId===call.params.threadId)
        .map(({id,clientUserMessageId})=>({id,clientUserMessageId})),nextCursor:null}
      :call.method==='thread/queue/add'?{queuedSubmission:queued.at(-1)}:{};
  const reply = () => {if(socket.readyState===1)socket.send(JSON.stringify({jsonrpc:'2.0',id:call.id,result}));};
  if(holdReads&&call.method==='thread/read')pendingReads.push(reply);else reply();
}));
const rows = () => fs.existsSync(journal)?fs.readFileSync(journal,'utf8').trim().split('\n').filter(Boolean).map(line=>JSON.parse(line)):[];
async function main() {
  await once(server,'listening');
  const address=server.address();assert.ok(address&&typeof address!=='string');
  const config={native:{codexArgv:[process.execPath,path.join(root,'test/fixtures/codex-stdio-proxy.mjs'),String(address.port),'normal'],
    socket:'fixture-native.sock',env:proxyEnv,closeTimeoutMs:600},stateDirectory:path.join(directory,'bindings'),peers:[],pollIntervalMs:100000,
    mailbox:codexMailboxAdmission(),
    async resolveAgent(claim: CodexAgentClaim){
      enrollments.push(claim);
      if(claim.threadId===ids[4])throw new Error('Provider lost response after possible enrollment');
      if(claim.threadId===ids[6]&&offline){
        await new Promise(resolve=>setTimeout(resolve,4000));
        throw new CodexEnrollmentError('not_submitted','Node unavailable before enrollment submission');
      }
      const file=path.join(directory,claim.actor+'.profile');
      fs.writeFileSync(file,JSON.stringify({scodeArgv:[process.execPath,path.join(root,'test/fixtures/scode-direct-a2a-agent.mjs')],
        workspace:claim.workspace,acpSessionId:'fixture-'+claim.operationId,closeTimeoutMs:300,
        env:{HYDRA_DIRECT_FIXTURE_JOURNAL:journal,SCODE_DIRECT_FIXTURE_ACTOR:claim.threadId===ids[5]?'another-actor':claim.actor},
      }),{flag:'wx',mode:0o600});
      return {actor:claim.actor,configFile:file};
    },
  };
  owner=await connectCodexAutojoin(config);
  assert.equal(owner.inventoryAvailable,false,'no inventory was read from the failed proxy');
  assert.equal(owner.canRetire, false, 'startup connection failure is not an empty-root observation');
  assert.equal(enrollments.length, 0, 'offline startup cannot invent a new agent');
  assert.throws(()=>owner!.connectionFor(ids[0]), /inventory unavailable/);
  initialNativeOffline=false;
  await new Promise(resolve=>setTimeout(resolve,1100)); await owner.refresh();
  assert.equal(owner.inventoryAvailable,true,'inventory may be available before mailbox admission');
  assert.equal(enrollments.length,0,'a native server without the mailbox methods cannot enroll or receive peer input');
  assert.equal(owner.canRetire,false,'an unqualified root is not an empty native inventory');
  assert.equal(rows().length,0,'an unqualified native server starts no Scode receiver');
  assert.throws(()=>owner!.connectionFor(ids[0]),/native_unqualified/);
  assert.deepEqual(owner.status().map(row=>row.state),['native_unqualified','native_unqualified']);
  nativeMailbox=true;
  await new Promise(resolve=>setTimeout(resolve,5100)); await owner.refresh();
  assert.equal(owner.status().length,2,'subagents and feature workers never become root Agents');
  const first=owner.status();assert.equal(new Set(first.map(row=>row.actor)).size,2);
  for(const row of first) {
    assert.ok(rows().some(event=>event.method==='initialize' && event.attachment?.actor===row.actor
      && event.attachment.workspace===path.basename(nativeWorkspace)), 'the attached helper receives the verified thread workspace basename');
  }
  assert.throws(()=>owner!.connectionFor(undefined),/metadata/);
  assert.throws(()=>owner!.connectionFor(ids[2]),/authenticated/);
  for(const row of first){
    const result=await sendScodeMessage(owner.connectionFor(row.threadId),{to:'fixture-peer',message:'exact 🧪\0',summary:'one append'});
    assert.equal(JSON.parse(result.content).routing.sender,row.actor);
  }
  const originalSession=owner.connectionFor(ids[0]).sessionId;
  const originalReceiver = owner.connectionFor(ids[0]);
  process.kill(originalReceiver.pid, 'SIGTERM');
  await originalReceiver.exited;
  const disconnected = codexOwnerObservation({
    mode: 'codex-autojoin', state: 'observing', agents: owner.status(),
  }).agents.find(row => row.threadId === ids[0]);
  assert.ok(disconnected);
  assert.equal(disconnected.receiverAttached, false);
  assert.equal(disconnected.build, null);
  assert.equal(disconnected.inputOwner, null, 'a closed receiver cannot claim current input ownership');
  await new Promise(resolve=>setTimeout(resolve,5100)); await owner.refresh();
  assert.notEqual(owner.connectionFor(ids[0]).pid, originalReceiver.pid);
  assert.equal(owner.connectionFor(ids[0]).sessionId, originalSession);
  assert.equal(enrollments.length, 2, 'transport recovery never re-enrolls the original actor');
  for(const socket of server.clients) socket.terminate();
  await new Promise(resolve=>setTimeout(resolve,100)); await owner.refresh();
  assert.equal(owner.connectionFor(ids[0]).sessionId, originalSession, 'native proxy recovery retains ACP ownership');

  // A real proxy round trip retires another root between list and read. Its
  // confirmed absence must not invalidate a still-loaded root or resend tools.
  retiringRead={id:ids[1],absent:true};await owner.refresh();
  assert.equal(owner.connectionFor(ids[0]).sessionId,originalSession);
  assert.throws(()=>owner!.connectionFor(ids[1]),/authenticated/);
  assert.equal(rows().filter(row=>row.method==='_sudocode/a2a/send').length,2);
  retiringRead=undefined;loaded.push(ids[1]);await owner.refresh();
  assert.equal(enrollments.length,2,'retirement reuses the original identity');
  retiringRead={id:ids[1],absent:false};await owner.refresh();
  assert.throws(()=>owner!.connectionFor(ids[0]),/inventory unavailable/,
    'an inconsistent still-listed root must fail closed, not be discarded');
  retiringRead=undefined;await owner.refresh();
  assert.equal(owner.connectionFor(ids[0]).sessionId,originalSession);
  loaded=[ids[1],ids[2],ids[3]];await owner.refresh();
  assert.throws(()=>owner!.connectionFor(ids[0]),/authenticated/);
  nativeWorkspace=fs.realpathSync.native(directory);
  loaded=ids.slice(0,4);await owner.refresh();
  assert.equal(owner.connectionFor(ids[0]).sessionId,originalSession);
  assert.equal(enrollments[0].workspace,workspaceAlias,'canonical lookup must preserve the original issuance input');
  assert.equal(enrollments.length,2,'unload/reload reuses the committed identity/profile');
  const originalBinding=JSON.parse(fs.readFileSync(path.join(config.stateDirectory,ids[0]+'.json'),'utf8'));
  const originalProfile=fs.readFileSync(originalBinding.configFile,'utf8');
  const replacedProfile=JSON.parse(originalProfile);replacedProfile.acpSessionId='another-session-for-the-same-actor';
  fs.writeFileSync(originalBinding.configFile,JSON.stringify(replacedProfile));
  await owner.refresh();
  assert.throws(()=>owner!.connectionFor(ids[0]),/ACP session differs/,
    'a mutable same-actor profile cannot replace the original ACP session');
  fs.writeFileSync(originalBinding.configFile,originalProfile);
  loaded=loaded.filter(id=>id!==ids[0]);await owner.refresh();
  loaded.push(ids[0]);await owner.refresh();
  assert.equal(owner.connectionFor(ids[0]).sessionId,originalSession);
  assert.equal(enrollments.length,2,'restoring the original profile reuses its original claim');
  loaded.push(ids[4],ids[5]);await owner.refresh();
  assert.equal(owner.status().find(row=>row.threadId===ids[4])?.state,'recovery_required');
  assert.throws(()=>owner!.connectionFor(ids[4]),/lost response/);
  assert.throws(()=>owner!.connectionFor(ids[5]),/does not match/);
  const beforeClose=owner.status();
  await owner.close();
  owner=await connectCodexAutojoin(config);
  const identities = (rows: ReturnType<CodexAutojoin['status']>) => rows.map(row=>[row.threadId,row.actor]).sort((a,b)=>a[0].localeCompare(b[0]));
  assert.deepEqual(identities(owner.status()),identities(beforeClose),
    'restart must keep every original Agent, including uncertain operations');
  assert.equal(owner.connectionFor(ids[0]).sessionId,originalSession);
  assert.equal(enrollments.length,4,'restart does not retry an ambiguous issuance or remint a failed actor');
  assert.equal(owner.status().find(row=>row.threadId===ids[4])?.state,'recovery_required');
  await owner.refresh();assert.equal(enrollments.length,4);
  loaded.push(ids[6]);await owner.refresh();
  const pending=owner.status().find(row=>row.threadId===ids[6]);
  assert.equal(pending?.state,'waiting_for_identity');
  const pendingClaim=enrollments.at(-1);
  offline=false;
  const attempts=enrollments.length;
  await new Promise(resolve=>setTimeout(resolve,2100));await owner.refresh();
  assert.equal(enrollments.length,attempts,'a slow attempt is not repeated sooner than it took');
  for(const end=Date.now()+15000;enrollments.length===attempts&&Date.now()<end;){
    await new Promise(resolve=>setTimeout(resolve,200));await owner.refresh();
  }
  assert.equal(owner.status().find(row=>row.threadId===ids[6])?.state,'connected');
  assert.deepEqual(enrollments.at(-1),pendingClaim,'definite no-submission recovery keeps the original operation/actor');
  assert.equal(rows().filter(row=>row.method==='_sudocode/a2a/send').length,2,'no replay on restart');
  assert.ok(!rows().some(row=>['session/new','session/prompt'].includes(row.method)));
  assert.ok(!calls.some(row=>['thread/start','thread/resume','turn/start'].includes(row.method)));
  // Accept an OS path alias, but never adopt its new target after it moves.
  const beforeRetarget=enrollments.length;
  const otherWorkspace=path.join(directory,'another-workspace');fs.mkdirSync(otherWorkspace);
  nativeWorkspace=otherWorkspace;await owner.refresh();
  assert.throws(()=>owner!.connectionFor(ids[0]),/workspace differs/,'cached connections must not bypass workspace binding');
  nativeWorkspace=fs.realpathSync.native(directory);
  loaded=loaded.filter(id=>id!==ids[0]&&id!==ids[1]);await owner.refresh();
  loaded.push(ids[0],ids[1]);await owner.refresh();
  assert.equal(owner.connectionFor(ids[0]).sessionId,originalSession);
  loaded=loaded.filter(id=>id!==ids[0]);await owner.refresh();
  fs.unlinkSync(workspaceAlias);fs.symlinkSync(otherWorkspace,workspaceAlias,'junction');
  loaded.push(ids[0]);await owner.refresh();
  assert.throws(()=>owner!.connectionFor(ids[0]),/workspace differs/);
  loaded=loaded.filter(id=>id!==ids[0]);await owner.refresh();
  fs.unlinkSync(workspaceAlias);fs.symlinkSync(directory,workspaceAlias,'junction');
  loaded.push(ids[0]);await owner.refresh();
  assert.equal(owner.connectionFor(ids[0]).sessionId,originalSession);
  assert.equal(enrollments.length,beforeRetarget,'path recovery cannot re-enroll or change the operation');
  await owner.close();owner=undefined;
  const bindingFile=path.join(config.stateDirectory,ids[0]+'.json');
  const legacy=JSON.parse(fs.readFileSync(bindingFile,'utf8'));delete legacy.canonicalWorkspace;
  fs.writeFileSync(bindingFile,JSON.stringify(legacy));
  await assert.rejects(connectCodexAutojoin(config),/canonical workspace; operator migration required/);
  assert.equal(enrollments.length,beforeRetarget);

  // A resumed root can become visible before the owner's periodic inventory.
  // Its first real MCP call must wait for attachment, before any send begins.
  loaded=[];
  const reservation=createServer();reservation.listen(0,'127.0.0.1');await once(reservation,'listening');
  const reserved=reservation.address();assert.ok(reserved&&typeof reserved!=='string');
  await new Promise<void>(resolve=>reservation.close(()=>resolve()));
  const mcpConfig=path.join(directory,'mcp.json');
  const mcpJournal=path.join(directory,'mcp-native.jsonl');
  const mcpNative=process.platform==='win32' ? config.native : {...config.native,
    codexArgv:[...config.native.codexArgv.slice(0,-1),'fail-reconnect-close'],
    env:{...config.native.env,SCODE_FIXTURE_RECONNECT_JOURNAL:mcpJournal}};
  fs.writeFileSync(mcpConfig,JSON.stringify({version:1,mode:'codex-autojoin',native:mcpNative,
    stateDirectory:path.join(directory,'mcp-bindings'),auditLog:path.join(directory,'mcp-audit.jsonl'),peers:[],peerInputVersion:3,
    enrollmentArgv:[process.execPath,path.join(root,'test/fixtures/codexAgentEnrollment.cjs'),directory],
    endpoint:{port:reserved.port,token:'01'.repeat(32)},
  }),{mode:0o600});
  if(process.platform==='win32'){
    const {prepareWindowsCodexOwner}=require(path.join(root,'dist/index.cjs')) as typeof import('../src/index');
    const prepared=prepareWindowsCodexOwner(mcpConfig,path.join(root,'dist/server.cjs'));
    assert.equal(prepared.registered,false);assert.equal(prepared.started,false);
    const beforeMissingTask=rows().length;
    assert.throws(()=>execFileSync(process.execPath,[path.join(root,'dist/server.cjs'),'--codex','--config',mcpConfig],
      {timeout:7000,stdio:['ignore','pipe','pipe']}),/prepared task/,
    'a missing user task must not fall back to a child in the native MCP Job');
    assert.equal(rows().length,beforeMissingTask,'missing preparation cannot start an ACP receiver');
    execFileSync(prepared.installationArgv[0],prepared.installationArgv.slice(1),{timeout:10000,windowsHide:true});
    windowsOwnerTask=prepared;
  }
  const entry=path.join(root,'dist/server.cjs');
  const observeOwner = () => JSON.parse(execFileSync(process.execPath,
    [entry, '--observe-codex-owner', '--config', mcpConfig],
    {encoding: 'utf8', timeout: 12000, stdio: ['ignore','pipe','pipe']}));
  assert.throws(observeOwner, /ECONNREFUSED/);
  assert.equal(fs.existsSync(path.join(directory,'mcp-audit.jsonl')), false);
  refuseInventory=true;
  firstMcpOwner=spawn(process.execPath,[entry,'--codex-owner','--config',mcpConfig],{stdio:'ignore'});
  const firstExit=once(firstMcpOwner,'exit');
  const auditPath=path.join(directory,'mcp-audit.jsonl');
  const listenDeadline=Date.now()+10000;
  while(!fs.existsSync(auditPath)||!fs.readFileSync(auditPath,'utf8').includes('"phase":"listening"')) {
    assert.equal(firstMcpOwner.exitCode,null);
    assert.ok(Date.now()<listenDeadline,'isolated owner did not listen');
    await new Promise(resolve=>setTimeout(resolve,25));
  }
  mcp=new Client({name:'autojoin-process-acceptance',version:'1'},{capabilities:{}});
  const transport=new StdioClientTransport({command:process.execPath,args:[entry,'--codex','--config',mcpConfig],stderr:'pipe'});
  await mcp.connect(transport);
  const readyDeadline=Date.now()+10000;
  for(;;){
    const snapshot=await readCodexOwnerStatus(mcpConfig);
    if(snapshot.state==='native_unavailable'){
      assert.equal(snapshot.ownerPid,firstMcpOwner.pid);
      assert.deepEqual(snapshot.agents,[]);
      assert.equal(observeOwner().state,'native_unavailable');
      break;
    }
    assert.notEqual(snapshot.state,'observing','failed listing cannot present a healthy empty inventory');
    assert.ok(Date.now()<readyDeadline,'owner did not expose the refused native inventory');
    await new Promise(resolve=>setTimeout(resolve,25));
  }
  refuseInventory=false;
  for(;;){
    if ((await readCodexOwnerStatus(mcpConfig)).state === 'observing') break;
    assert.ok(Date.now()<readyDeadline,'MCP owner did not attach its native observer');
    await new Promise(resolve=>setTimeout(resolve,25));
  }
  assert.ok((await mcp.listTools()).tools.some(tool=>tool.name==='scode_inbox'),'the bridge presents the mailbox tool');
  const recoveredInventory=observeOwner();
  assert.equal(recoveredInventory.ownerPid,firstMcpOwner.pid);
  assert.equal(recoveredInventory.state,'observing');
  assert.deepEqual(recoveredInventory.agents, []);
  console.log('PASS Codex observer: unavailable inventory distinguished from verified empty inventory');
  if(process.platform!=='win32') {
    for(const client of server.clients)client.terminate();
    const deadline=Date.now()+15000;
    let waitingPid:number|undefined;
    for(;;) {
      const snapshot=await readCodexOwnerStatus(mcpConfig);
      const proxies=fs.readFileSync(mcpJournal,'utf8').trim().split('\n').map(line=>JSON.parse(line))
        .filter(row=>row.phase==='proxy');
      if(snapshot.state==='waiting_for_proxy_exit') {
        assert.equal(proxies.length,2);
        assert.equal(snapshot.waitingForProxyExitPid,proxies[1].pid);
        waitingPid=snapshot.waitingForProxyExitPid;
      } else if(proxies.length===3 && snapshot.state==='observing') {
        assert.ok(waitingPid);
        assert.equal(snapshot.waitingForProxyExitPid,undefined);
        break;
      }
      assert.ok(Date.now()<deadline,'MCP did not expose the stalled PID and recover');
      await new Promise(resolve=>setTimeout(resolve,40));
    }
  }
  holdReads=true;loaded=[ids[0]];
  const sending=mcp.callTool({name:'scode_send',arguments:{to:'fixture-peer',message:'first resumed send',summary:'one append'},
    _meta:{threadId:ids[0]}});
  const attachmentDeadline=Date.now()+3000;
  while(!pendingReads.length){
    assert.ok(Date.now()<attachmentDeadline,'MCP call did not resolve the newly loaded root');
    await new Promise(resolve=>setTimeout(resolve,25));
  }
  assert.equal(await Promise.race([sending.then(()=>true),new Promise(resolve=>setTimeout(()=>resolve(false),100))]),false,
    'first MCP call must wait for its root attachment');
  assert.equal(rows().filter(row=>row.method==='_sudocode/a2a/send').length,2,'nothing appended while attachment was held');
  holdReads=false;for(const reply of pendingReads.splice(0))reply();
  assert.equal((await sending).isError,false);
  const observedReceivers = observeOwner().agents;
  assert.equal(observedReceivers.length, 1);
  assert.equal(observedReceivers[0].threadId, ids[0]);
  assert.equal(observedReceivers[0].receiverAttached, true);
  assert.equal(observedReceivers[0].inputOwner, 'client');
  assert.ok(!('executable' in observedReceivers[0]) && !('error' in observedReceivers[0]));
  assert.equal(rows().filter(row=>row.method==='_sudocode/a2a/send').length,3,'resumed command appends exactly once');
  assert.ok(!rows().some(row=>['session/new','session/prompt'].includes(row.method)));
  const legacyId=randomUUID();
  const legacyProfile=path.join(directory,'legacy-profile.json');
  const legacySession='original-existing-acp-session';
  // The profile of an existing fixed-session agent is that entry's config file, with the keys --init writes.
  fs.writeFileSync(legacyProfile,JSON.stringify({version:1,auditLog:path.join(directory,'external-commands.jsonl'),
    scodeArgv:[process.execPath,path.join(root,'test/fixtures/scode-direct-a2a-agent.mjs')],
    workspace:otherWorkspace,acpSessionId:legacySession,closeTimeoutMs:300,
    env:{HYDRA_DIRECT_FIXTURE_JOURNAL:journal,SCODE_DIRECT_FIXTURE_ACTOR:'existing-agent'},
  }));
  const mappingFile=path.join(directory,'existing-mapping.json');
  fs.writeFileSync(mappingFile,JSON.stringify({threadId:legacyId,workspace:directory,actor:'existing-agent',
    configFile:legacyProfile,acpSessionId:legacySession}));
  const importArgs=[path.join(root,'dist/server.cjs'),'--bind-codex','--config',mcpConfig,'--binding',mappingFile];
  const prepare=()=>execFileSync(process.execPath,importArgs,{encoding:'utf8',stdio:['ignore','pipe','pipe']});
  const beforeImport=rows().length;
  assert.throws(prepare,/owner is already running/,'preparation shares the running owner exclusion');
  assert.equal(rows().length,beforeImport,'refused preparation cannot start another receiver');
  const snapshot=await readCodexOwnerStatus(mcpConfig);
  assert.equal(snapshot.ownerPid,firstMcpOwner.pid);
  const frontendPid=transport.pid;
  const firstAgent=snapshot.agents.find((row:{threadId:string})=>row.threadId===ids[0]);
  assert.ok(firstAgent?.actor && firstAgent.receiver?.sessionId);
  assert.deepEqual(firstAgent.receiver.build, {version:'1.2.3',gitSha:'abc123def'});
  // Only the handle of this test's own foreground owner is signalled. Retire
  // the fixture receiver first, then reload its original binding on recovery.
  loaded=[];
  const unloadDeadline=Date.now()+10000;
  for(;;){
    if (!(await readCodexOwnerStatus(mcpConfig)).agents.length) break;
    assert.ok(Date.now()<unloadDeadline);
    await new Promise(resolve=>setTimeout(resolve,40));
  }
  firstMcpOwner.kill('SIGTERM');await firstExit;firstMcpOwner=undefined;
  assert.ok((await mcp.listTools()).tools.some(tool=>tool.name==='scode_send'));
  assert.equal(transport.pid,frontendPid);
  loaded=[ids[0]];
  const attachDeadline=Date.now()+15000;
  for(;;){
    const recovered=await readCodexOwnerStatus(mcpConfig);
    const agent=recovered.agents.find((row:{threadId:string})=>row.threadId===ids[0]);
    if(agent?.state==='connected'){
      assert.equal(agent.actor,firstAgent.actor);
      assert.equal(agent.receiver?.sessionId,firstAgent.receiver?.sessionId);
      mcpOwnerPid=recovered.ownerPid;
      assert.notEqual(mcpOwnerPid,snapshot.ownerPid);
      break;
    }
    assert.ok(Date.now()<attachDeadline,'same stdio client did not recover the original agent');
    await new Promise(resolve=>setTimeout(resolve,50));
  }
  const lookup=await mcp.callTool({name:'scode_agent_list',arguments:{},_meta:{threadId:ids[0]}});
  assert.equal(lookup.isError,false);
  assert.equal(rows().filter(row=>row.method==='_sudocode/a2a/send').length,3,'owner restart never replays the previous send');
  await mcp.close();mcp=undefined;
  await new Promise(resolve=>setTimeout(resolve,6000));
  assert.doesNotThrow(()=>process.kill(mcpOwnerPid!,0),'loaded native roots keep their owner after MCP clients disconnect');
  loaded=[];
  const retirement=Date.now()+12000;
  for(;;){
    try {process.kill(mcpOwnerPid!,0);}
    catch(error){assert.equal((error as NodeJS.ErrnoException).code,'ESRCH');break;}
    assert.ok(Date.now()<retirement,'owner did not retire after authoritative root unload');
    await new Promise(resolve=>setTimeout(resolve,50));
  }
  const retiredOwnerPid=mcpOwnerPid;
  mcpOwnerPid=undefined;
  const allEvents=fs.readFileSync(path.join(directory,'mcp-audit.jsonl'),'utf8').trim().split('\n')
    .map(line=>JSON.parse(line));
  assert.ok(allEvents.filter(row=>row.provenance==='codex-autojoin-owner')
    .every(row=>row.pid===snapshot.ownerPid||row.pid===retiredOwnerPid));
  const lifecycle=allEvents.filter(row=>row.pid===retiredOwnerPid);
  const observed=lifecycle.filter(row=>row.phase==='native_inventory');
  assert.ok(observed.some(row=>row.roots.some((thread:{threadId:string;qualified:boolean})=>thread.threadId===ids[0]&&thread.qualified)),
    'the actual owner must record its qualifying native root');
  assert.deepEqual(observed.at(-1).loaded,[]);
  assert.equal(lifecycle.find(row=>row.phase==='stopping')?.reason,'no_qualified_native_roots');
  assert.equal(lifecycle.find(row=>row.phase==='stopped')?.reason,'no_qualified_native_roots');
  assert.ok(!allEvents.some(row=>row.phase==='owner_crash'));
  const afterRetirement=rows().length;
  const configBytes=fs.readFileSync(mcpConfig);
  const imported=JSON.parse(prepare());
  assert.equal(imported.startedAgent,false);assert.equal(imported.acpSessionId,legacySession);
  assert.deepEqual(fs.readFileSync(mcpConfig),configBytes);
  assert.equal(rows().length,afterRetirement,'offline import performs no ACP operation');
  const frozenFile=path.join(directory,'mcp-bindings',legacyId+'.json');
  const frozenBytes=fs.readFileSync(frozenFile);
  assert.throws(prepare,/cannot be overwritten/);
  assert.deepEqual(fs.readFileSync(frozenFile),frozenBytes);
  const claimsBeforeImport=enrollments.length;
  loaded=[legacyId];
  owner=await connectCodexAutojoin({...config,stateDirectory:path.join(directory,'mcp-bindings')});
  assert.equal(owner.connectionFor(legacyId).sessionId,legacySession);
  assert.equal(owner.status()[0].actor,'existing-agent');
  assert.equal(enrollments.length,claimsBeforeImport,'existing import cannot enroll or remint');
  const sent=await sendScodeMessage(owner.connectionFor(legacyId),{to:'fixture-peer',message:'legacy original',summary:'original identity'});
  assert.equal(JSON.parse(sent.content).routing.sender,'existing-agent');
  const profileBytes=fs.readFileSync(legacyProfile);
  const changed=JSON.parse(profileBytes.toString());changed.workspace=directory;
  fs.writeFileSync(legacyProfile,JSON.stringify(changed));await owner.refresh();
  assert.throws(()=>owner!.connectionFor(legacyId),/ACP workspace differs/);
  fs.writeFileSync(legacyProfile,profileBytes);loaded=[];await owner.refresh();loaded=[legacyId];await owner.refresh();
  assert.equal(owner.connectionFor(legacyId).sessionId,legacySession);
  await owner.close();owner=await connectCodexAutojoin({...config,stateDirectory:path.join(directory,'mcp-bindings')});
  assert.equal(owner.connectionFor(legacyId).sessionId,legacySession);
  assert.equal(enrollments.length,claimsBeforeImport);
  assert.equal(rows().filter(row=>row.method==='_sudocode/a2a/send').length,4);
  assert.ok(!rows().some(row=>['session/new','session/prompt'].includes(row.method)));
  await owner.close();owner=undefined;

  // Codex is the agent its peers address: the owned scode offers its unread
  // peer frame to the mailbox owner, which wakes the original thread once, and
  // never answers the peer with its own model.
  loaded=[ids[0]];
  const deliveryCalls=calls.length,deliveryRows=rows().length;
  owner=await connectCodexAutojoin({...config,peers:['fixture-peer'],stateDirectory:path.join(directory,'delivery-bindings'),
    async resolveAgent(claim) {
      const resolved=await config.resolveAgent(claim);
      const profile=JSON.parse(fs.readFileSync(resolved.configFile,'utf8'));
      profile.scodeArgv.push('mailbox');
      fs.writeFileSync(resolved.configFile,JSON.stringify(profile));
      return resolved;
    }});
  const peerSession=owner.connectionFor(ids[0]);
  await peerSession.request('_fixture/input-state',{update:{kind:'error',message:'old model health probe failure'}});
  await peerSession.request('_fixture/input-state',{update:{kind:'state',state:{revision:1,paused:true,running:false,pending:[]}}});
  const paused=owner.status()[0];
  assert.equal(paused.receiver?.input.state,'paused');
  assert.equal(paused.receiver?.input.inputOwner,'client');
  assert.equal(paused.state,'connected','client-owned peer delivery is independent of a paused model queue');
  assert.equal(paused.receiver?.sessionId,peerSession.sessionId);
  assert.equal(paused.receiver?.pid,peerSession.pid);
  type Wake={method:string;params:{threadId:string;clientUserMessageId:string;input:Array<{type:string;text:string}>}};
  const wakes=()=>calls.slice(deliveryCalls).filter(call=>call.method==='thread/queue/add') as Wake[];
  const deliveryDeadline=Date.now()+5000;
  while(!wakes().length){
    assert.ok(Date.now()<deliveryDeadline,'the unread peer frame did not wake the Codex thread');
    await new Promise(resolve=>setTimeout(resolve,25));
  }
  await new Promise(resolve=>setTimeout(resolve,200));
  assert.equal(wakes().length,1,'one unread frame spends one wake of the original thread');
  assert.equal(wakes()[0].params.threadId,ids[0]);
  assert.deepEqual(wakes()[0].params.input,[{type:'text',text:MAILBOX_DELIVERY_PROVENANCE+'\nPeer body 🧪\n⟦ack fixture-ack⟧'}]);
  assert.deepEqual(owner.status()[0].mailbox,{state:'submitted',deliveryId:'delivery-one',
    clientId:wakes()[0].params.clientUserMessageId,submissions:1});
  const mailbox=owner.mailboxFor(ids[0]);assert.ok(mailbox);
  await assert.rejects(mailbox.inbox({}),/mailbox_input_queued/);
  await assert.rejects(mailbox.inbox({ack:['fixture-ack']}),/mailbox_input_queued/);
  // Only the native fixture advances its queue. The mailbox remains unread.
  const queuedWakeIndex=queued.findIndex(row=>row.threadId===ids[0]&&row.clientUserMessageId===wakes()[0].params.clientUserMessageId);
  assert.ok(queuedWakeIndex>=0);
  queued.splice(queuedWakeIndex,1);
  assert.deepEqual((await mailbox.inbox({})).content,[{type:'text',text:'Peer body 🧪\n⟦ack fixture-ack⟧'}]);
  assert.deepEqual((await mailbox.inbox({ack:['fixture-ack']})).content,[{type:'text',text:'No unread mailbox frames'}],
    'only the acknowledgement retires the frame');
  const deliveryJournal=rows().slice(deliveryRows);
  const handover=deliveryJournal.find(row=>row.method==='initialize');
  assert.equal(handover.peerOwned,3,'the owned scode hands peer input over');
  assert.deepEqual(handover.peers,['fixture-peer'],'the owned scode admits the fixed allowlist only');
  assert.ok(deliveryJournal.filter(row=>row.method==='peer_offer').every(row=>row.params.sessionId===peerSession.sessionId
    &&row.params.threadId===ids[0]),'every offer names the original session and thread');
  assert.ok(!deliveryJournal.some(row=>row.method==='session/prompt'),'no scode model turn for a peer');
  assert.ok(!calls.slice(deliveryCalls).some(call=>['thread/queue/start','turn/start','turn/steer'].includes(call.method)));
  await owner.close();owner=undefined;loaded=[legacyId];

  // Initial agent_list can fail with a VALID native audit. It must preserve
  // its operation error and recover the ready binding, never re-enroll it.
  for (const cleanupUnknown of process.platform==='win32' ? [false] : [false,true]) {
    loaded=[ids[0]];
    const tag=cleanupUnknown?'initial-query-cleanup-unknown':'initial-query-recovery';
    const stateDirectory=path.join(directory,tag);
    const failureFile=path.join(directory,tag+'.first-failure');
    const beforeRows=rows().length,beforeCalls=calls.length;
    const beforeEnrollments: number=enrollments.length;
    const errors: unknown[]=[];
    owner=await connectCodexAutojoin({...config,stateDirectory,onError:error=>errors.push(error),
      async resolveAgent(claim) {
        const resolved=await config.resolveAgent(claim);
        const profile=JSON.parse(fs.readFileSync(resolved.configFile,'utf8'));
        profile.scodeArgv.push('initial-list-unavailable'+(cleanupUnknown?'-cleanup-unknown':''));
        profile.env.SCODE_DIRECT_FIXTURE_INITIAL_LIST_FAILURE=failureFile;
        fs.writeFileSync(resolved.configFile,JSON.stringify(profile));
        return resolved;
      }});
    const failed=owner.status()[0];
    assert.equal(failed.state,'disconnected');
    assert.match(failed.error!,/Owned Node identity query failed:.*Unavailable.*tcp connect error/);
    assert.doesNotMatch(failed.error!,/does not match/);
    const originalError=errors.find(error=>error instanceof Error&&error.message.startsWith('Owned Node identity query failed:')) as Error;
    assert.ok(originalError?.cause,'retain the authenticated original result');
    const originalResult=originalError.cause as {isError:boolean;content:string};
    assert.equal(originalResult.isError,true);
    assert.match(originalResult.content,/Unavailable/);
    const bindingFile=path.join(stateDirectory,ids[0]+'.json');
    const originalBinding=fs.readFileSync(bindingFile);
    const binding=JSON.parse(originalBinding.toString());
    const originalProfile=fs.readFileSync(binding.configFile);
    const profile=JSON.parse(originalProfile.toString());
    const firstLoad=rows().slice(beforeRows).find(row=>row.method==='session/load');
    assert.equal(firstLoad.sessionId,profile.acpSessionId);
    assert.ok(rows().slice(beforeRows).some(row=>row.pid===firstLoad.pid&&row.method==='session/close'));
    await new Promise(resolve=>setTimeout(resolve,5100));await owner.refresh();
    assert.equal(enrollments.length,beforeEnrollments+1,'recovery never calls the issuer again');
    assert.deepEqual(fs.readFileSync(bindingFile),originalBinding);
    assert.deepEqual(fs.readFileSync(binding.configFile),originalProfile);
    const afterRows=rows().slice(beforeRows);
    assert.ok(!afterRows.some(row=>['session/new','session/prompt','_sudocode/a2a/send'].includes(row.method)));
    assert.ok(!calls.slice(beforeCalls).some(call=>call.method==='thread/queue/add'));
    assert.throws(()=>process.kill(firstLoad.pid,0),{code:'ESRCH'},'the original owned ACP actually exited');
    if(cleanupUnknown) {
      assert.ok(fs.existsSync(failureFile+'.drained'),'bounded stderr holder ended naturally');
      assert.equal(afterRows.filter(row=>row.method==='session/load').length,1,'unknown cleanup never grants a replacement');
      assert.equal(owner.status()[0].state,'disconnected');
      assert.throws(()=>owner!.connectionFor(ids[0]),/Owned Node identity query failed/);
      await assert.rejects(owner.close());owner=undefined;
    } else {
      const reconnected=owner.connectionFor(ids[0]);
      assert.notEqual(reconnected.pid,firstLoad.pid);
      assert.equal(reconnected.sessionId,profile.acpSessionId);
      assert.equal(owner.status()[0].actor,failed.actor);
      assert.equal(afterRows.filter(row=>row.method==='session/load').length,2);
      await owner.close();owner=undefined;
    }
    loaded=[legacyId];
  }

  if(process.platform!=='win32') {
    // A delayed replacement of the native proxy preserves the sibling receiver.
    loaded=[ids[0]];
    const failureDirectory=path.join(directory,'cleanup-bindings');
    const reconnectJournal=path.join(directory,'autojoin-reconnect.jsonl');
    const exitWaits: number[]=[];
    owner=await connectCodexAutojoin({...config,stateDirectory:failureDirectory,
      onProxyExitWait:pid=>{if(pid!==undefined)exitWaits.push(pid);},
      native:{...config.native,codexArgv:[...config.native.codexArgv.slice(0,-1),'fail-reconnect-close'],
        closeTimeoutMs:300,env:{...proxyEnv,SCODE_FIXTURE_RECONNECT_JOURNAL:reconnectJournal}}});
    const sibling=owner.connectionFor(ids[0]);
    for(const socket of server.clients)socket.terminate();
    const deadline=Date.now()+15000;
    let stalled=false;
    for(;;) {
      await owner.refresh();
      let attached: unknown;
      try {attached=owner.connectionFor(ids[0]);}
      catch(error) {
        if(String(error).includes('Waiting for exit of Codex proxy pid')) {
          stalled=true;
          assert.equal(sibling.closed,false,'the receiver stays attached while the replacement waits');
        }
      }
      if(stalled&&attached)break;
      assert.ok(Date.now()<deadline,'the native proxy replacement did not stall and recover');
      await new Promise(resolve=>setTimeout(resolve,25));
    }
    const proxies=fs.readFileSync(reconnectJournal,'utf8').trim().split('\n').map(line=>JSON.parse(line))
      .filter(row=>row.phase==='proxy');
    assert.equal(proxies.length,3);
    assert.equal(exitWaits.at(-1),proxies[1].pid,'the replacement waited for the exit of its refused proxy');
    assert.equal(owner.connectionFor(ids[0]),sibling);
    assert.ok(fs.existsSync(reconnectJournal+'.drained'));
    await owner.close();
    assert.equal((await sibling.exited).code,0);
    owner=undefined;
    loaded=[legacyId];
  }

  // A directory at the log path deterministically refuses append on every OS,
  // including elevated test users. Startup must still fail before admission.
  const auditFile=path.join(directory,'mcp-audit.jsonl');
  const priorAudit=path.join(directory,'mcp-audit.previous.jsonl');
  fs.renameSync(auditFile,priorAudit);fs.mkdirSync(auditFile);
  const beforeAuditRefusal=calls.length;
  assert.throws(()=>execFileSync(process.execPath,[path.join(root,'dist/server.cjs'),
    '--codex-owner','--config',mcpConfig],{timeout:3000,stdio:['ignore','pipe','pipe']}),
  /EISDIR|EACCES|EPERM/,'initial audit failure must refuse before native observation');
  assert.equal(calls.length,beforeAuditRefusal);
  fs.rmdirSync(auditFile);fs.renameSync(priorAudit,auditFile);

  // The same failure AFTER successful startup is observation-only: native and
  // ACP connections must close, the owner must exit successfully and release
  // its exclusive endpoint, even when neither shutdown audit can be written.
  const acpBeforeAuditFailure=rows().length;
  auditFailureOwner=spawn(process.execPath,[path.join(root,'dist/server.cjs'),
    '--codex-owner','--config',mcpConfig],{stdio:['ignore','ignore','pipe']});
  const auditFailureExit=once(auditFailureOwner,'exit');
  let auditFailureStderr='';auditFailureOwner.stderr!.on('data',bytes=>{auditFailureStderr+=String(bytes);});
  const auditReadyDeadline=Date.now()+10000;
  for(;;){
    const observations=fs.readFileSync(auditFile,'utf8').trim().split('\n').map(line=>JSON.parse(line));
    if(observations.some(row=>row.pid===auditFailureOwner!.pid&&row.phase==='native_inventory'
      &&row.roots.some((thread:{threadId:string;qualified:boolean})=>thread.threadId===legacyId&&thread.qualified)))break;
    assert.ok(Date.now()<auditReadyDeadline,'owner did not attach before the audit failure');
    await new Promise(resolve=>setTimeout(resolve,25));
  }
  fs.renameSync(auditFile,path.join(directory,'mcp-audit.before-failure.jsonl'));fs.mkdirSync(auditFile);
  loaded=[];
  let auditExitTimer: ReturnType<typeof setTimeout> | undefined;
  try {
    const [code,signal]=await Promise.race([auditFailureExit,new Promise<never>((_,reject)=>{
      auditExitTimer=setTimeout(()=>reject(new Error('audit failure prevented owner retirement')),12000);
    })]);
    assert.equal(code,0,auditFailureStderr);assert.equal(signal,null);
  } finally {clearTimeout(auditExitTimer);}
  auditFailureOwner=undefined;
  assert.equal(server.clients.size,0,'shutdown must close the native observer despite failed logging');
  const acpStarted=rows().slice(acpBeforeAuditFailure).find(row=>row.method==='session/load'&&row.sessionId===legacySession);
  assert.ok(acpStarted,'the failure case must exercise an actual ACP child');
  assert.throws(()=>process.kill(acpStarted.pid,0),{code:'ESRCH'},'shutdown must close its ACP child');
  const released=createServer();released.listen(reserved.port,'127.0.0.1');await once(released,'listening');
  await new Promise<void>(resolve=>released.close(()=>resolve()));
  if (process.platform === 'win32') {
    // Reproduce an actual post-enrollment Windows rename refusal with another
    // process's native file handle, not a mocked fs or a longer PTY deadline.
    for (const transient of [true,false]) {
      const threadId=randomUUID();loaded=[threadId];nativeWorkspace=fs.realpathSync.native(directory);
      const stateDirectory=path.join(directory,transient?'transient-publication':'held-publication');
      const bindingFile=path.join(stateDirectory,threadId+'.json');
      const submitted: CodexAgentClaim[]=[];
      let holder: ChildProcess | undefined;
      let holderExit: Promise<unknown> | undefined;
      let output='',error='';
      const retry=channel('sudocode.codex.binding.retry');
      const refusals: Array<{state:string;code:string}>=[];
      // The clock starts at a real refused rename, never at process startup.
      // This also rejects a run that never experienced any sharing violation.
      const observe=(event:unknown)=>{
        if(!holder || holder.exitCode!==null)return;
        const {state,code}=event as {state:string;code:string};
        refusals.push({state,code});
        if(transient && state==='ready' && !holder.stdin!.writableEnded)holder.stdin!.end('delayed\n');
      };
      const publicationConfig={...config,stateDirectory,async resolveAgent(claim:CodexAgentClaim){
        submitted.push(claim);
        const profile=await config.resolveAgent(claim);
        const powershell=path.join(process.env.SystemRoot!,'System32/WindowsPowerShell/v1.0/powershell.exe');
        holder=spawn(powershell,['-NoLogo','-NoProfile','-NonInteractive','-File',
          path.join(root,'test/fixtures/windowsBindingHold.ps1'),bindingFile],
        {stdio:['pipe','pipe','pipe'],windowsHide:true});
        holderExit=once(holder,'close');
        holder.stdout!.on('data',bytes=>{output+=String(bytes);});
        holder.stderr!.on('data',bytes=>{error+=String(bytes);});
        const end=Date.now()+5000;
        while(!output.includes('held')) {
          assert.equal(holder.exitCode,null,error);assert.ok(Date.now()<end,'Windows binding holder did not become ready');
          await new Promise(resolve=>setTimeout(resolve,10));
        }
        return profile;
      }};
      retry.subscribe(observe);
      try {
        owner=await connectCodexAutojoin(publicationConfig);
        assert.equal(submitted.length,1,'local publication must never resubmit enrollment');
        console.log('BINDING_RENAME_REFUSED '+JSON.stringify({transient,refusals,holder:output.trim()}));
        assert.deepEqual(refusals.map(row=>row.state),transient?['ready']:['ready','recovery_required']);
        assert.ok(refusals.every(row=>['EPERM','EACCES','EBUSY'].includes(row.code)));
        if(transient) {
          assert.equal(owner.status()[0].state,'connected',
            'transient Windows binding replacement must retain the original enrollment: '+String(owner.status()[0].error));
          const binding=JSON.parse(fs.readFileSync(bindingFile,'utf8'));
          assert.equal(binding.state,'ready');assert.equal(binding.actor,submitted[0].actor);
          assert.equal(binding.operationId,submitted[0].operationId);
          assert.equal(owner.connectionFor(threadId).sessionId,'fixture-'+submitted[0].operationId);
          await owner.close();owner=undefined;
          owner=await connectCodexAutojoin(publicationConfig);
          assert.equal(submitted.length,1,'restart uses the committed original profile');
          assert.equal(owner.connectionFor(threadId).sessionId,'fixture-'+submitted[0].operationId);
        } else {
          assert.equal(owner.status()[0].state,'recovery_required');
          assert.throws(()=>owner!.connectionFor(threadId));
          const original=fs.readFileSync(bindingFile,'utf8');
          assert.equal(JSON.parse(original).state,'provisioning','failed replacement must retain the previous durable record');
          await owner.refresh();assert.equal(submitted.length,1);
          holder!.stdin!.end('release\n');await holderExit;
          await owner.close();owner=undefined;
          owner=await connectCodexAutojoin(publicationConfig);
          assert.equal(submitted.length,1,'persistent write failure and restart cannot invent another identity');
          assert.equal(owner.status()[0].state,'recovery_required');
          const retained=JSON.parse(fs.readFileSync(bindingFile,'utf8'));
          assert.equal(retained.actor,submitted[0].actor);assert.equal(retained.operationId,submitted[0].operationId);
        }
        await holderExit;
        assert.equal(holder!.exitCode,0,error);
        assert.deepEqual(output.trim().split(/\r?\n/),['held','released']);
        console.log('PASS Windows binding publication '+(transient?'temporary hold preserves original enrollment and restart':'persistent hold retains Unknown without re-enrollment'));
      } finally {
        retry.unsubscribe(observe);
        if(holder?.exitCode===null && !holder.stdin!.writableEnded)holder.stdin!.end('release\n');
        if(holderExit)await holderExit;
        await owner?.close();owner=undefined;
      }
    }
    loaded=[];
  }
  console.log('PASS native autojoin processes: root filtering, distinct identities, original SID pinning, independent frozen workspaces, exclusive offline import, original actor/session restart, owner retention/unload retirement, single-respondent peer delivery, initial audit refusal, audit-failure cleanup, first-MCP readiness and no inference/replay');
}
void main().catch(error=>{console.error(error);process.exitCode=1;}).finally(async()=>{
  loaded=[];
  holdReads=false;for(const reply of pendingReads.splice(0))reply();
  await owner?.close();
  await mcp?.close();
  if(firstMcpOwner?.exitCode===null && firstMcpOwner.signalCode===null){
    const exited=once(firstMcpOwner,'exit');firstMcpOwner.kill('SIGTERM');await exited;
  }
  if(auditFailureOwner?.exitCode===null){auditFailureOwner.kill('SIGKILL');await once(auditFailureOwner,'exit');}
  for(const client of server.clients)client.terminate();
  await new Promise<void>(resolve=>server.close(()=>resolve()));
  if(windowsOwnerTask)execFileSync(windowsOwnerTask.removalArgv[0],windowsOwnerTask.removalArgv.slice(1),
    {timeout:10000,windowsHide:true});
  fs.rmSync(directory,{recursive:true,force:true});
});
