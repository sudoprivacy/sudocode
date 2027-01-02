import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { randomUUID } from 'node:crypto';
import { execFile, spawn } from 'node:child_process';
import { promisify } from 'node:util';
import { once } from 'node:events';
import { createServer } from 'node:net';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { WebSocketServer } from 'ws';
import type { CodexAgentClaim } from '../src/codexAutojoin';
const sdk=path.resolve(__dirname,'../..');
const {BRIDGE_STATUS_URI,codexMailboxAdmission,connectCodexAutojoin,enrollCodexAgent,readBridgeStatus,refreshCodexProfiles,sendScodeMessage}=require(path.join(sdk,'dist/index.cjs')) as typeof import('../src/index');

// These journeys share one event loop. Blocking on even an unrelated operator
// process keeps an in-flight MCP status read from receiving its response.
const execute=promisify(execFile);
async function commandOutput(argv: string[],input?: string){
  const command=execute(argv[0],argv.slice(1),{encoding:'utf8'});
  command.child.stdin?.end(input);
  return (await command).stdout;
}
async function refreshFromCli(file: string){
  const output=await commandOutput([process.execPath,path.join(sdk,'dist/server.cjs'),'--refresh-codex-profiles','--config',file]);
  return output.trim().split('\n').map(line=>JSON.parse(line)) as {actor:string;outcome:string}[];
}

const root=fs.mkdtempSync(path.join(os.tmpdir(),'codex-operator-'));
const workspace=path.join(root,'project');fs.mkdirSync(workspace);
fs.mkdirSync(path.join(workspace,'.nexus/sudocode'),{recursive:true});
const projectConfig=path.join(workspace,'.nexus/sudocode/settings.json');
fs.writeFileSync(projectConfig,'{"agentName":"original-project-actor"}\n');
const original=fs.readFileSync(projectConfig);
const journal=path.join(root,'acp.jsonl');
const grantFile=path.join(root,'grant.json');
const grant={version:1,purpose:'codex-a2a',stateDirectory:path.join(root,'operator'),
  nexusArgv:[process.execPath,path.join(sdk,'test/fixtures/operatorMint.cjs'),root],
  scode:{scodeArgv:[process.execPath,path.join(sdk,'test/fixtures/scode-direct-a2a-agent.mjs'),'operator'],
    env:{HYDRA_DIRECT_FIXTURE_JOURNAL:journal},closeTimeoutMs:900}};
fs.writeFileSync(grantFile,JSON.stringify(grant));
const ids=[randomUUID(),randomUUID()];let loaded=[...ids];
const gatedId=randomUUID(),gate=path.join(root,'list-release');let gatedSession: string|undefined;
const calls: string[]=[];
const server=new WebSocketServer({host:'127.0.0.1',port:0});
server.on('connection',socket=>socket.on('message',bytes=>{
  const call=JSON.parse(bytes.toString());calls.push(call.method);
  if(call.id===undefined)return;
  const result=call.method==='initialize'?{userAgent:'fixture'}:call.method==='thread/loaded/list'?{data:loaded,nextCursor:null}
    :call.method==='thread/read'?{thread:{id:call.params.threadId,cwd:workspace,status:{type:'idle'},
      parentThreadId:null,threadSource:'user',ephemeral:false,canAcceptDirectInput:true,turns:[]}}
    :['thread/queue/list','thread/turns/list'].includes(call.method)?{data:[],nextCursor:null}:{};
  socket.send(JSON.stringify({id:call.id,result}));
}));
const mintRows=()=>fs.readFileSync(path.join(root,'mint.jsonl'),'utf8').trim().split('\n').map(line=>JSON.parse(line));
// The initialize of every scode whose peer input an owner took over.
const handovers=()=>fs.readFileSync(journal,'utf8').trim().split('\n').map(line=>JSON.parse(line))
  .filter(row=>row.method==='initialize'&&row.peerOwned);
const claim=(): CodexAgentClaim=>({version:1,actor:'codex-'+randomUUID().replaceAll('-',''),operationId:randomUUID(),threadId:randomUUID(),workspace});
async function main(){
  await once(server,'listening');const address=server.address();assert.ok(address&&typeof address!=='string');
  const startupErrors: string[]=[];
  const config={native:{codexArgv:[process.execPath,path.join(sdk,'test/fixtures/codex-stdio-proxy.mjs'),String(address.port),'normal'],
    socket:'fixture-native.sock',env:{...Object.fromEntries(Object.entries(process.env).filter(([key,value])=>key!=='CODEX_THREAD_ID'&&value!==undefined)),SCODE_NATIVE_ENV_SENTINEL:'owned-proxy'},
    closeTimeoutMs:600},stateDirectory:path.join(root,'bindings'),peers:[],pollIntervalMs:100000,mailbox:codexMailboxAdmission(),
    onError:(error: unknown)=>{startupErrors.push(String(error));},
    resolveAgent:async(input: CodexAgentClaim)=>{
      const result=await enrollCodexAgent(grantFile,input);
      if(input.threadId===gatedId){
        const profile=JSON.parse(fs.readFileSync(result.configFile,'utf8'));
        gatedSession=profile.acpSessionId;profile.env.SCODE_DIRECT_FIXTURE_LIST_GATE=gate;
        fs.writeFileSync(result.configFile,JSON.stringify(profile));
      }
      return result;
    }};
  let network=await connectCodexAutojoin(config);
  try {
    assert.equal(network.status().filter(row=>row.state==='connected').length,2,
      JSON.stringify({agents:network.status(),inventoryAvailable:network.inventoryAvailable,calls,startupErrors}));
    assert.equal(network.inventoryAvailable,true);
    assert.equal(new Set(network.status().map(row=>row.actor)).size,2,'same project has distinct actual actors');
    for(const row of network.status())assert.match(row.actor,/^codex-project-[0-9a-f]{8}$/,'a new actor names its workspace folder');
    const sid=network.connectionFor(ids[0]).sessionId;
    for(const row of network.status()){
      const sent=await sendScodeMessage(network.connectionFor(row.threadId),{to:'fixture-peer',message:'exact 🧪\0',summary:'private actor'});
      assert.equal(JSON.parse(sent.content).routing.sender,row.actor);
      const binding=JSON.parse(fs.readFileSync(path.join(config.stateDirectory,row.threadId+'.json'),'utf8'));
      assert.notEqual(binding.acp.canonicalWorkspace,binding.canonicalWorkspace);
      assert.equal(binding.workspaceBinding.operationId,binding.operationId);
    }
    loaded=[];await network.refresh();loaded=[...ids];await network.refresh();
    assert.equal(network.connectionFor(ids[0]).sessionId,sid);
    await network.close();
    const allowlisted=handovers();
    assert.equal(allowlisted.length,4);
    assert.ok(allowlisted.every(row=>row.peerOwned===3&&Array.isArray(row.peers)&&row.peers.length===0),
      'default reception remains the explicit allowlist');
    network=await connectCodexAutojoin({...config,peerPolicy:'node-namespace'});
    assert.equal(network.connectionFor(ids[0]).sessionId,sid);
    assert.equal(mintRows().length,2,'unload, resume and owner restart never mint or create another ACP session');
    await network.close();
    const namespace=handovers().slice(allowlisted.length);
    assert.equal(namespace.length,2);
    assert.ok(namespace.every(row=>row.peerOwned===3&&row.peers===undefined),
      'explicit Node reception leaves admission to the verified Node namespace');
    assert.ok(!calls.some(method=>['turn/start','turn/steer','thread/queue/add'].includes(method)),'an empty mailbox wakes no thread');
    network=await connectCodexAutojoin(config);
    assert.deepEqual(fs.readFileSync(projectConfig),original);
    const replay=mintRows()[0];const ready=await enrollCodexAgent(grantFile,{...replay});
    assert.equal(ready.actor,replay.actor);assert.equal(mintRows().length,2);
    // Exercise the actual public operator entry, not only its exported function.
    const publicClaim=claim();
    const result=JSON.parse(await commandOutput([process.execPath,path.join(sdk,'dist/server.cjs'),'--enroll-codex','--config',grantFile],
      JSON.stringify(publicClaim)));
    assert.equal(result.workspaceBinding.threadId,publicClaim.threadId);
    const before=mintRows().length;
    const lostGrant=path.join(root,'lost-grant.json');
    fs.writeFileSync(lostGrant,JSON.stringify({...grant,nexusArgv:[...grant.nexusArgv,'lost']}));
    const lost=claim();await assert.rejects(enrollCodexAgent(lostGrant,lost));
    await assert.rejects(enrollCodexAgent(lostGrant,lost));assert.equal(mintRows().length,before+1,'unknown operation never resubmits');
    const invalid=claim();
    await assert.rejects(enrollCodexAgent(path.join(root,'absent-grant.json'),invalid),error=>(error as {outcome:string}).outcome==='not_submitted');
    assert.equal(mintRows().length,before+1);
    // An unreachable Node submits nothing: the same operation runs again once it is back.
    const outageGrant=path.join(root,'outage-grant.json');
    fs.writeFileSync(outageGrant,JSON.stringify({...grant,nexusArgv:[...grant.nexusArgv,'outage']}));
    const outage=claim();fs.writeFileSync(path.join(root,'outage'),'');
    await assert.rejects(enrollCodexAgent(outageGrant,outage),error=>(error as {outcome:string}).outcome==='not_submitted');
    assert.ok(!fs.existsSync(path.join(grant.stateDirectory,outage.actor,'operation.json')),'a refusal releases its reservation');
    assert.equal(mintRows().length,before+1);
    fs.rmSync(path.join(root,'outage'));
    assert.equal((await enrollCodexAgent(outageGrant,outage)).actor,outage.actor);
    assert.equal(mintRows().length,before+2,'the retried operation issues exactly once');
    // A failure after issuance resumes the same operation from its records: the
    // receipt replays without another mint and the one ACP session is loaded again.
    const refused=path.join(root,'list-refused');
    const resumeGrant=path.join(root,'resume-grant.json');
    fs.writeFileSync(resumeGrant,JSON.stringify({...grant,scode:{...grant.scode,
      env:{...grant.scode.env,SCODE_DIRECT_FIXTURE_LIST_REFUSED:refused}}}));
    const resumed=claim();fs.writeFileSync(refused,'');
    await assert.rejects(enrollCodexAgent(resumeGrant,resumed),
      error=>(error as {outcome:string}).outcome==='resumable' && /agent_list failed: .*transport error/.test(String(error)));
    const savedSession=JSON.parse(fs.readFileSync(path.join(grant.stateDirectory,resumed.actor,'session.json'),'utf8')).sessionId;
    const sessionsCreated=()=>fs.readFileSync(journal,'utf8').trim().split('\n').map(line=>JSON.parse(line))
      .filter(row=>row.method==='session/new').length;
    const createdBefore=sessionsCreated();
    assert.equal(mintRows().length,before+3);
    fs.rmSync(refused);
    // The owner changed the scode launch policy meanwhile: the operation resumes
    // under the policy in force now, because launch policy is not part of it.
    const completed=await enrollCodexAgent(grantFile,resumed);
    assert.equal(JSON.parse(fs.readFileSync(completed.configFile,'utf8')).acpSessionId,savedSession,
      'the resumed operation keeps its one ACP session');
    assert.equal(sessionsCreated(),createdBefore,'resuming creates no second ACP session');
    assert.equal(mintRows().length,before+3,'resuming replays the receipt without another mint');
    assert.deepEqual(await enrollCodexAgent(resumeGrant,resumed),completed,'a completed operation replays its result');
    // Nothing further is issued for a completed operation, so it replays under any
    // operator record, a reservation from before operation identity included.
    assert.deepEqual(await enrollCodexAgent(lostGrant,resumed),completed,'a completed operation outlives its Node operator command');
    const reservation=path.join(grant.stateDirectory,resumed.actor,'operation.json');
    const current=JSON.parse(fs.readFileSync(reservation,'utf8'));
    fs.writeFileSync(reservation,JSON.stringify({claim:current.claim,grantSha256:'0'.repeat(64),
      nativeCanonicalWorkspace:current.nativeCanonicalWorkspace}));
    assert.deepEqual(await enrollCodexAgent(grantFile,resumed),completed,'a pre-identity completed reservation replays');
    // An operation still in flight may have been submitted by the command that
    // started it, and only that command may drive it on.
    await assert.rejects(enrollCodexAgent(grantFile,lost),/another Node operator command/);
    const lostReservation=path.join(grant.stateDirectory,lost.actor,'operation.json');
    const lostRecord=JSON.parse(fs.readFileSync(lostReservation,'utf8'));
    fs.writeFileSync(lostReservation,JSON.stringify({claim:lostRecord.claim,grantSha256:'0'.repeat(64),
      nativeCanonicalWorkspace:lostRecord.nativeCanonicalWorkspace}));
    await assert.rejects(enrollCodexAgent(lostGrant,lost),/another Node operator command/,'a pre-identity reservation in flight keeps its hash check');
    await assert.rejects(enrollCodexAgent(grantFile,{...lost,operationId:randomUUID()}),/Another operation holds this actor/);
    assert.equal(mintRows().length,before+3,'refused resumptions submit nothing');
    // The launch policy reaches completed actors: a replay republishes it, and an
    // explicit refresh republishes every enrolled actor; neither touches the
    // operation's session, workspace or records, nor issues anything.
    const profileOf=(actor: string)=>JSON.parse(fs.readFileSync(path.join(grant.stateDirectory,actor,'profile.json'),'utf8'));
    const policyGrant=path.join(root,'policy-grant.json');
    const currentExecutable=path.join(root,path.basename(process.execPath));
    fs.copyFileSync(process.execPath,currentExecutable);
    const currentPolicy={...grant.scode,scodeArgv:[currentExecutable,...grant.scode.scodeArgv.slice(1)],closeTimeoutMs:1900};
    fs.writeFileSync(policyGrant,JSON.stringify({...grant,scode:currentPolicy}));
    const recordsBefore=['operation.json','result.json','session.json'].map(name=>fs.readFileSync(path.join(grant.stateDirectory,resumed.actor,name)));
    assert.deepEqual(await enrollCodexAgent(policyGrant,resumed),completed);
    assert.equal(profileOf(resumed.actor).closeTimeoutMs,1900,'a completed replay publishes the current launch policy');
    assert.equal(profileOf(resumed.actor).scodeArgv[0],currentExecutable);
    assert.equal(profileOf(resumed.actor).acpSessionId,savedSession);
    assert.deepEqual(['operation.json','result.json','session.json'].map(name=>fs.readFileSync(path.join(grant.stateDirectory,resumed.actor,name))),recordsBefore);
    const refreshed=await refreshFromCli(grantFile);
    assert.equal(refreshed.find(row=>row.actor===resumed.actor)?.outcome,'replaced');
    assert.equal(refreshed.find(row=>row.actor===lost.actor)?.outcome,'in_flight','an operation in flight picks the policy up when it resumes');
    assert.ok(refreshed.every(row=>row.outcome!=='refused'),JSON.stringify(refreshed));
    assert.equal(profileOf(resumed.actor).closeTimeoutMs,900);
    assert.ok(refreshCodexProfiles(grantFile).every((row: {outcome:string})=>['unchanged','in_flight'].includes(row.outcome)),'a refresh is idempotent');
    const tampered=path.join(grant.stateDirectory,outage.actor,'profile.json');const untouched=fs.readFileSync(tampered);
    fs.writeFileSync(tampered,JSON.stringify({...profileOf(outage.actor),acpSessionId:randomUUID()}));
    const refusal=(refreshCodexProfiles(grantFile) as {actor:string;outcome:string;detail?:string}[]).find(row=>row.actor===outage.actor);
    assert.ok(refusal);assert.equal(refusal.outcome,'refused');assert.match(refusal.detail??'',/belongs to another operation/);
    fs.writeFileSync(tampered,untouched);
    assert.equal(mintRows().length,before+3,'refreshing issues nothing');
    // Old equal-cwd replies still refuse private contexts without the new proof.
    const badConfig={...config,stateDirectory:path.join(root,'legacy-bindings'),resolveAgent:async(input:CodexAgentClaim)=>{
      const profile=await enrollCodexAgent(grantFile,input);delete profile.workspaceBinding;return profile;
    }};
    const old=await connectCodexAutojoin(badConfig);
    try {assert.ok(old.status().every(row=>row.state==='recovery_required' && row.error?.includes('ACP workspace differs')));}
    finally {await old.close();}
    loaded.push(gatedId);const inFlight=network.refresh();
    try {
      const end=Date.now()+5000;
      while(true){
        const rows=fs.readFileSync(journal,'utf8').trim().split('\n').map(line=>JSON.parse(line));
        if(gatedSession&&rows.filter(row=>row.method==='_sudocode/a2a/agent_list'&&row.input.sessionId===gatedSession).length===2)break;
        if(Date.now()>end)throw new Error('Actual owner identity check did not reach the controlled barrier');
        await new Promise(resolve=>setTimeout(resolve,10));
      }
      assert.equal(network.status().find(row=>row.threadId===gatedId)?.state,'connecting');
      assert.throws(()=>network.connectionFor(gatedId),/authenticated Agent/,'a live ACP transport is not admitted before Node identity verification');
    }finally {fs.writeFileSync(gate,'release');await inFlight;}
    assert.equal(network.connectionFor(gatedId).sessionId,gatedSession);
    // Ready bindings bypass enrollment. Refresh their profiles through the real
    // operator CLI, then reconnect through those same bindings and verify which
    // executable actually loads each original session and authenticates its actor.
    await network.close();
    const readyBindings=loaded.map(id=>{
      const file=path.join(config.stateDirectory,id+'.json'),bytes=fs.readFileSync(file);
      const binding=JSON.parse(bytes.toString('utf8'));
      assert.equal(binding.state,'ready');
      return {file,bytes,binding,records:['operation.json','result.json','session.json'].map(name=>({
        file:path.join(grant.stateDirectory,binding.actor,name),
        bytes:fs.readFileSync(path.join(grant.stateDirectory,binding.actor,name))}))};
    });
    const currentJournal=path.join(root,'current-acp.jsonl');
    // The offline CLI fences the owner, then settles only the original completed claim.
    const selected=readyBindings[0].binding;
    const recoveryDirectory=path.join(root,'recovery-bindings');
    fs.mkdirSync(recoveryDirectory);
    const recoveryFile=path.join(recoveryDirectory,selected.threadId+'.json');
    const {acp,configFile,workspaceBinding,...identity}=selected;
    const heldBytes=JSON.stringify({...identity,state:'recovery_required'});
    fs.writeFileSync(recoveryFile,heldBytes);
    const runtime=path.join(root,'recovery-runtime.json');
    const entry=path.join(sdk,'dist/server.cjs');
    const listener=createServer();
    await new Promise<void>(resolve=>listener.listen(0,'127.0.0.1',resolve));
    const port=listener.address(); assert.ok(port && typeof port!=='string');
    fs.writeFileSync(runtime,JSON.stringify({version:1,mode:'codex-autojoin',native:config.native,
      stateDirectory:recoveryDirectory,peers:[],peerInputVersion:3,auditLog:path.join(root,'recovery.jsonl'),
      endpoint:{port:port.port,token:'0'.repeat(64)},enrollmentArgv:[process.execPath,entry,'--enroll-codex','--config',grantFile]}));
    const recover=async(...options: string[])=>JSON.parse(await commandOutput(
      [process.execPath,entry,'--recover-codex-binding',selected.threadId,'--config',runtime,...options]));
    try {
      await assert.rejects(()=>recover('--original-grant',grantFile),/owner is already running/);
      const waiting=await recover();
      assert.equal(waiting.state,'completed','an occupied endpoint is not proof that an owner settled the binding');
      assert.equal(fs.readFileSync(recoveryFile,'utf8'),heldBytes,'the command writes no binding beside an owner');
    }
    finally {await new Promise<void>(resolve=>listener.close(()=>resolve()));}
    const sdkResult=readyBindings[0].records.find(row=>path.basename(row.file)==='result.json')!;
    const savedReservation=readyBindings[0].records.find(row=>path.basename(row.file)==='operation.json')!;
    const beforeRefusals=mintRows().length;
    fs.unlinkSync(sdkResult.file);
    try {
      await assert.rejects(()=>recover('--original-grant',lostGrant),/another Node operator command/);
      await assert.rejects(()=>recover('--original-grant',grantFile),/--receipt-only support/);
      await assert.rejects(()=>recover('--original-grant','relative'),/absolute SDK grant file/);
      await assert.rejects(()=>recover('--original-grant',grantFile,'--enroll-codex'),/requires an absolute SDK grant/);
      assert.equal(mintRows().length,beforeRefusals);
      assert.deepEqual(fs.readFileSync(savedReservation.file),savedReservation.bytes);
      assert.equal(fs.readFileSync(recoveryFile,'utf8'),heldBytes);
      const verifier=path.join(root,process.platform==='win32'?'nexus-agent-enroll.exe':'nexus-agent-enroll');
      const nodeGrant=path.join(root,'node-grant.json'),currentGrant=path.join(root,'current-grant.json');
      fs.writeFileSync(currentGrant,JSON.stringify({...grant,nexusArgv:[verifier,'--grant',nodeGrant]}));
      const installed=fs.readFileSync(runtime);
      const rotated=JSON.parse(installed.toString());
      rotated.enrollmentArgv[4]=currentGrant;
      fs.writeFileSync(runtime,JSON.stringify(rotated));
      try {
        const sessionCount=sessionsCreated();
        const frozen=JSON.stringify({...selected,state:'recovery_required'});
        fs.writeFileSync(recoveryFile,frozen);
        await assert.rejects(()=>recover('--original-grant',grantFile),/missing its completed SDK result/);
        assert.equal(fs.readFileSync(recoveryFile,'utf8'),frozen);
        fs.writeFileSync(recoveryFile,heldBytes);

        // This native process rejects the supplied arguments before producing a receipt.
        fs.copyFileSync(process.execPath,verifier,fs.constants.COPYFILE_FICLONE);
        await assert.rejects(()=>recover('--original-grant',grantFile),/receipt-only.*exited.*without a response/i);
        assert.equal(fs.existsSync(sdkResult.file),false);
        assert.equal(fs.readFileSync(recoveryFile,'utf8'),heldBytes);
        assert.equal(sessionsCreated(),sessionCount);
        assert.equal(mintRows().length,beforeRefusals);
        if(process.platform!=='win32'){
          fs.copyFileSync(path.join(sdk,'test/fixtures/operatorMint.cjs'),verifier);
          fs.chmodSync(verifier,0o700);
          fs.writeFileSync(nodeGrant,JSON.stringify({receipt:path.join(root,'absent-receipt')}));
          await assert.rejects(()=>recover('--original-grant',grantFile),/No issued receipt/);
          assert.equal(fs.existsSync(sdkResult.file),false);
          assert.equal(fs.readFileSync(recoveryFile,'utf8'),heldBytes);
          const savedReceipt=path.join(root,'operations',selected.actor+'.receipt');
          const wrongReceipt=path.join(root,'other-operation.receipt');
          const issued=JSON.parse(fs.readFileSync(savedReceipt,'utf8'));
          fs.writeFileSync(nodeGrant,JSON.stringify({receipt:wrongReceipt}));
          for(const mismatch of [{actor:readyBindings[1].binding.actor},{operationId:randomUUID()}]){
            fs.writeFileSync(wrongReceipt,JSON.stringify({...issued,...mismatch}));
            await assert.rejects(()=>recover('--original-grant',grantFile),/another operation or credential/);
            assert.equal(fs.existsSync(sdkResult.file),false);
            assert.equal(fs.readFileSync(recoveryFile,'utf8'),heldBytes);
            assert.equal(sessionsCreated(),sessionCount);
          }
          fs.writeFileSync(nodeGrant,JSON.stringify({receipt:savedReceipt}));
          const savedSession=readyBindings[0].records.find(row=>path.basename(row.file)==='session.json')!;
          fs.unlinkSync(savedSession.file);
          try {
            await assert.rejects(()=>recover('--original-grant',grantFile),/lacks its saved ACP session/);
            assert.equal(fs.existsSync(sdkResult.file),false);
            assert.equal(fs.readFileSync(recoveryFile,'utf8'),heldBytes);
            assert.equal(sessionsCreated(),sessionCount);
          } finally {fs.writeFileSync(savedSession.file,savedSession.bytes);}
          const restored=await recover('--original-grant',grantFile);
          assert.equal(restored.acpSessionId,acp.sessionId);
          assert.deepEqual(await recover('--original-grant',grantFile),restored);
          assert.equal(sessionsCreated(),sessionCount);
          assert.equal(mintRows().length,beforeRefusals);
          assert.deepEqual(fs.readFileSync(sdkResult.file),sdkResult.bytes);
          assert.deepEqual(fs.readFileSync(savedReservation.file),savedReservation.bytes);
        }
      } finally {fs.writeFileSync(runtime,installed);fs.writeFileSync(recoveryFile,heldBytes);}
    } finally {fs.writeFileSync(sdkResult.file,sdkResult.bytes);}
    const saved=readyBindings[0].records.find(row=>path.basename(row.file)==='session.json')!;
    fs.writeFileSync(saved.file,JSON.stringify({...JSON.parse(saved.bytes.toString()),sessionId:randomUUID()}));
    try {
      await assert.rejects(recover,/saved actor workspace or ACP session/);
      assert.equal(fs.readFileSync(recoveryFile,'utf8'),heldBytes);
    } finally {fs.writeFileSync(saved.file,saved.bytes);}
    const mintCount=mintRows().length,sessionCount=sessionsCreated();
    const settled=await recover();
    assert.deepEqual(settled,{state:'ready',threadId:selected.threadId,actor:selected.actor,
      operationId:selected.operationId,acpSessionId:acp.sessionId});
    const settledBytes=fs.readFileSync(recoveryFile);
    assert.deepEqual(JSON.parse(settledBytes.toString()),selected);
    assert.deepEqual(await recover(),settled);
    assert.deepEqual(await recover('--original-grant',grantFile),settled);
    assert.deepEqual(fs.readFileSync(recoveryFile),settledBytes);
    assert.equal(mintRows().length,mintCount);
    assert.equal(sessionsCreated(),sessionCount);
    fs.writeFileSync(policyGrant,JSON.stringify({...grant,scode:{...currentPolicy,
      env:{HYDRA_DIRECT_FIXTURE_JOURNAL:currentJournal}}}));
    const mintsBeforeRefresh=mintRows().length;
    const readyRefresh=await refreshFromCli(policyGrant);
    for(const {binding} of readyBindings)assert.equal(readyRefresh.find(row=>row.actor===binding.actor)?.outcome,'replaced');
    assert.ok(!fs.existsSync(currentJournal),'refresh does not launch ACP');
    let reenrollments=0;
    network=await connectCodexAutojoin({...config,resolveAgent:async()=>{
      reenrollments++;throw new Error('Ready binding must not invoke enrollment');
    }});
    assert.equal(reenrollments,0);
    assert.equal(network.status().filter(row=>row.state==='connected').length,readyBindings.length);
    for(const {file,bytes,binding,records} of readyBindings){
      assert.equal(network.connectionFor(binding.threadId).sessionId,binding.acp.sessionId);
      const sent=await sendScodeMessage(network.connectionFor(binding.threadId),{to:'fixture-peer',summary:'refreshed original actor',message:'refreshed original binding'});
      assert.equal(JSON.parse(sent.content).routing.sender,binding.actor);
      assert.equal(profileOf(binding.actor).closeTimeoutMs,1900);
      assert.deepEqual(fs.readFileSync(file),bytes,'refresh and ready reconnect preserve the complete binding');
      for(const record of records)assert.deepEqual(fs.readFileSync(record.file),record.bytes);
    }
    const currentProtocol=fs.readFileSync(currentJournal,'utf8').trim().split('\n').map(line=>JSON.parse(line));
    assert.ok(currentProtocol.every(row=>fs.realpathSync.native(row.executable)===fs.realpathSync.native(currentExecutable)),
      'the refreshed environment and copied executable are actually used');
    assert.deepEqual(currentProtocol.filter(row=>row.method==='session/load').map(row=>row.sessionId).sort(),
      readyBindings.map(row=>row.binding.acp.sessionId).sort());
    assert.ok(!currentProtocol.some(row=>['session/new','session/prompt'].includes(row.method)));
    assert.equal(mintRows().length,mintsBeforeRefresh,'ready reconnect never mints again');
    assert.deepEqual(fs.readFileSync(projectConfig),original);
    const firstFile=path.join(config.stateDirectory,ids[0]+'.json');
    const binding=JSON.parse(fs.readFileSync(firstFile,'utf8'));binding.workspaceBinding.operationId=randomUUID();
    fs.writeFileSync(firstFile,JSON.stringify(binding));
    await assert.rejects(connectCodexAutojoin(config),/Operator workspace binding differs/);
    const protocol=fs.readFileSync(journal,'utf8').trim().split('\n').map(line=>JSON.parse(line));
    assert.ok(!protocol.some(row=>row.method==='session/prompt'),'no inference translation');
    assert.ok(!calls.some(method=>['thread/start','thread/resume'].includes(method)));
  } finally {await network.close();}
}
/** A Claude Code session whose credential is issued at once, but whose first
 * agent_list takes longer than the 30 s the Node operator command has. Its own
 * stores, so the journey runs beside the others. */
async function slowClaudeEnrollment(){
  const home=path.join(root,'slow-claude');fs.mkdirSync(home);
  const release=path.join(home,'release'),slowJournal=path.join(home,'acp.jsonl'),grantPath=path.join(home,'grant.json');
  fs.writeFileSync(grantPath,JSON.stringify({...grant,stateDirectory:path.join(home,'operator'),
    nexusArgv:[...grant.nexusArgv.slice(0,2),home],
    scode:{...grant.scode,env:{HYDRA_DIRECT_FIXTURE_JOURNAL:slowJournal,SCODE_DIRECT_FIXTURE_LIST_GATE:release}}}));
  const rows=(file: string)=>fs.existsSync(file)?fs.readFileSync(file,'utf8').trim().split('\n').map(line=>JSON.parse(line)):[];
  // The limit after issuance is resumable, and resuming neither mints nor opens a second session.
  const late=claim();
  await assert.rejects(enrollCodexAgent(grantPath,late,3000),
    error=>(error as {outcome:string}).outcome==='resumable' && /not ready within 3000 ms/.test(String(error)));
  fs.writeFileSync(release,'');
  assert.equal((await enrollCodexAgent(grantPath,late)).actor,late.actor);
  assert.equal(rows(path.join(home,'mint.jsonl')).length,1,'resuming after the limit issues nothing');
  assert.equal(rows(slowJournal).filter(row=>row.method==='session/new').length,1,'resuming loads the one ACP session');
  fs.rmSync(release);
  // The real bridge over the real adapter process.
  const server=path.join(sdk,'dist/server.cjs'),sessionId=randomUUID(),stateDirectory=path.join(home,'claude');
  const bridgeConfig=path.join(home,'claude.json'),auditLog=path.join(home,'audit.jsonl');
  fs.writeFileSync(bridgeConfig,JSON.stringify({version:1,mode:'claude-autojoin',stateDirectory,auditLog,peerPolicy:'node-namespace',
    enrollmentArgv:[process.execPath,server,'--enroll-codex','--config',grantPath]}));
  const bindingFile=path.join(stateDirectory,'bindings',sessionId+'.json');
  const state=()=>fs.existsSync(bindingFile)?JSON.parse(fs.readFileSync(bindingFile,'utf8')).state:undefined;
  const until=async(done: ()=>boolean,ms: number,failure: string)=>{
    for(const end=Date.now()+ms;!done();await new Promise(resolve=>setTimeout(resolve,50))){
      if(Date.now()>end)assert.fail(`${failure}: ${state()} ${JSON.stringify(rows(auditLog))}`);
    }
  };
  const bridge=spawn(process.execPath,[server,'--claude','--config',bridgeConfig],{stdio:['pipe','ignore','inherit'],
    env:{...process.env,CLAUDE_CODE_ENTRYPOINT:'cli',CLAUDE_CODE_SESSION_ID:sessionId,CLAUDE_PROJECT_DIR:workspace}});
  const exited=once(bridge,'close');
  try {
    await until(()=>rows(slowJournal).filter(row=>row.method==='_sudocode/a2a/agent_list').length===3,20000,'the adapter lists agents');
    await new Promise(resolve=>setTimeout(resolve,31000));
    assert.equal(state(),'provisioning','the bridge still waits for its adapter after 30 s');
    fs.writeFileSync(release,'');
    await until(()=>state()==='ready',10000,'the slow enrollment completes');
    assert.equal(rows(path.join(home,'mint.jsonl')).length,2,'the session is issued one credential');
  } finally {fs.writeFileSync(release,'');bridge.stdin.end();await exited;}
}
/** Claude Code sessions whose enrollment outcome their bridge does not know:
 * the status names the recovery command, and the running bridge attaches after it. */
async function claudeRecovery(){
  // A failed check closes every bridge too, so it is reported and not waited out.
  const clients: Client[]=[];
  try {await claudeRecoveryJourney(clients);}
  finally {await Promise.allSettled(clients.map(client=>client.close()));}
}
async function claudeRecoveryJourney(clients: Client[]){
  const home=path.join(root,'claude-recovery');fs.mkdirSync(home);
  const release=path.join(home,'release'),recoveryJournal=path.join(home,'acp.jsonl'),server=path.join(sdk,'dist/server.cjs');
  const rows=(file: string)=>fs.existsSync(file)?fs.readFileSync(file,'utf8').trim().split('\n').map(line=>JSON.parse(line)):[];
  const minted=()=>rows(path.join(home,'mint.jsonl')).length;
  const install=(name: string,mode: string[]=[],env: Record<string,string>={},version=1)=>{
    const grantPath=path.join(home,name+'-grant.json'),file=path.join(home,name+'.json'),state=path.join(home,name);
    fs.writeFileSync(grantPath,JSON.stringify({...grant,stateDirectory:path.join(home,'operator'),
      nexusArgv:[...grant.nexusArgv.slice(0,2),home,...mode],
      scode:{...grant.scode,env:{HYDRA_DIRECT_FIXTURE_JOURNAL:recoveryJournal,SCODE_DIRECT_FIXTURE_LIST_GATE:release,...env}}}));
    fs.writeFileSync(file,JSON.stringify({version,mode:'claude-autojoin',stateDirectory:state,auditLog:path.join(home,name+'-audit.jsonl'),
      peerPolicy:'node-namespace',enrollmentArgv:[process.execPath,server,'--enroll-codex','--config',grantPath]}));
    return {file,audit:path.join(home,name+'-audit.jsonl'),binding:(id:string)=>path.join(state,'bindings',id+'.json'),
      state:(id: string)=>{const at=path.join(state,'bindings',id+'.json');return fs.existsSync(at)?JSON.parse(fs.readFileSync(at,'utf8')).state:undefined;}};
  };
  const open=async(file: string,sessionId: string)=>{
    const transport=new StdioClientTransport({command:process.execPath,args:[server,'--claude','--config',file],stderr:'inherit',
      env:{...process.env,CLAUDE_CODE_ENTRYPOINT:'cli',CLAUDE_CODE_SESSION_ID:sessionId,CLAUDE_PROJECT_DIR:workspace} as Record<string,string>});
    const client=new Client({name:'claude-recovery',version:'1'});clients.push(client);await client.connect(transport);
    const text=async(name: string,args={})=>((await client.callTool({name,arguments:args})).content as Array<{text:string}>)[0].text;
    let reads=0;
    const status=async()=>{
      const number=++reads,started=Date.now();
      try {return await readBridgeStatus(client);}
      catch(cause){
        throw new Error(`Claude ${path.basename(file)} status read ${number} failed after ${Date.now()-started}ms`,{cause});
      }
    };
    return {client,pid:transport.pid!,text,status};
  };
  const until=async(done: ()=>boolean|Promise<boolean>,ms: number,failure: string)=>{
    for(const end=Date.now()+ms;!await done();await new Promise(resolve=>setTimeout(resolve,50)))if(Date.now()>end)assert.fail(failure);
  };
  const recover=async(argv: string[])=>JSON.parse(await commandOutput(argv));
  const recoveryCommand=(value: unknown,id: string,file: string): string[]=>{
    const expected=[process.execPath,server,'--recover-claude-binding',id,'--config',file];
    assert.deepEqual(value,expected,'recovery must target the original bridge, session and profile');
    return expected;
  };
  // A bridge is killed while its adapter runs. Another session starts meanwhile and leaves that enrollment alone.
  const usual=install('usual'),sessionId=randomUUID();
  const killed=await open(usual.file,sessionId);
  await until(()=>rows(recoveryJournal).some(row=>row.method==='_sudocode/a2a/agent_list'),20000,'the adapter lists agents');
  const other=await open(usual.file,randomUUID());
  assert.equal(usual.state(sessionId),'provisioning','another session\'s start leaves a running enrollment alone');
  process.kill(killed.pid,'SIGKILL');await killed.client.close();
  const bridge=await open(usual.file,sessionId);
  try {
    await until(async()=>(await bridge.status()).notifications==='recovery-required',10000,'the status says that recovery is required');
    const {recovery:command,outcome,error}=await bridge.status();
    const recovery=recoveryCommand(command,sessionId,usual.file);
    assert.ok(typeof error==='string');
    assert.equal(outcome,'not_submitted');assert.match(error,/outcome of this session's enrollment is unknown/);
    const refused=await bridge.text('scode_agent_list');
    assert.ok(refused.includes('--recover-claude-binding')&&!refused.includes('continues in the background'),refused);
    assert.ok(refused.includes(BRIDGE_STATUS_URI)&&!refused.includes(usual.file)&&!refused.includes(server));
    // The killed bridge's adapter still hangs in agent_list when the command runs beside it.
    const lists=()=>rows(recoveryJournal).filter(row=>row.method==='_sudocode/a2a/agent_list').length,before=lists();
    const checkPending=async()=>{
      try {
        await until(()=>lists()>before,20000,'the command resumes the operation beside the first adapter');
        // Require a live status response before the blocked CLI can exit.
        assert.equal((await bridge.status()).notifications,'recovery-required');
        console.log('PASS Claude status: answered while the original recovery command was pending');
      } finally {fs.writeFileSync(release,'');}
    };
    const [recovered]=await Promise.all([recover(recovery),checkPending()]);
    assert.equal(recovered.state,'ready');assert.equal(recovered.sessionId,sessionId);
    await until(async()=>(await bridge.status()).closed===false,20000,'the running bridge attaches without a restart');
    const attached=await bridge.status();
    assert.equal(attached.acpSessionId,recovered.acpSessionId);
    assert.equal(attached.recovery,undefined);assert.equal(attached.notifications,'recovering-same-session');
    assert.deepEqual(await recover(recovery),recovered,'recovering again changes nothing');
    assert.equal(rows(path.join(home,'mint.jsonl')).filter(row=>row.threadId===sessionId).length,1,'recovery issues no second credential');
    assert.equal(rows(usual.audit).filter(row=>row.phase==='attach_error'&&row.recovery).length,1,'a wait for recovery is logged once');
  } finally {fs.writeFileSync(release,'');await bridge.client.close();await other.client.close();}
  // A successor can only adopt the operation its delivery journal belongs to.
  // Replay a frozen claim in a private two-tool profile, with no old owner.
  const original=JSON.parse(fs.readFileSync(usual.binding(sessionId),'utf8'));
  const resumed=install('resumed',[],{},2),record=resumed.binding(sessionId);
  fs.mkdirSync(path.dirname(record),{recursive:true});
  const claim={version:original.version,origin:original.origin,threadId:sessionId,actor:original.actor,
    operationId:original.operationId,workspace:original.workspace,canonicalWorkspace:original.canonicalWorkspace};
  fs.writeFileSync(record,JSON.stringify({...claim,state:'recovery_required'}));
  const live=await open(resumed.file,sessionId);
  try {
    await until(async()=>(await live.status()).notifications==='recovery-required',10000,'recovery exposed on the resource');
    const tools=async()=>(await live.client.listTools()).tools.map(tool=>tool.name).sort();
    assert.deepEqual(await tools(),['scode_agent_list','scode_send']);
    const before=minted(),drift=JSON.stringify({...claim,state:'pending',operationId:randomUUID()});
    fs.writeFileSync(record,drift);
    await until(async()=>String((await live.status()).error).includes('previously frozen binding'),15000,'reject a different operation before enrollment');
    assert.equal((await live.status()).closed,true);
    assert.equal(fs.readFileSync(record,'utf8'),drift);
    assert.equal(minted(),before);
    fs.writeFileSync(record,JSON.stringify(original));
    await until(async()=>(await live.status()).closed===false,20000,'adopt only the original verified result');
    assert.equal((await live.status()).acpSessionId,original.acp.sessionId);
    assert.deepEqual(await tools(),['scode_agent_list','scode_send']);
    assert.equal(minted(),before);
    console.log('PASS Claude two-tool recovery: changed operation held, original session reattached, no issuance');
  } finally {await live.client.close();}
  // The previous bridge stops in the usual way and still waits for its adapter, whose
  // outcome is resumable. The next bridge adopts that instead of asking for a recovery.
  const held=path.join(home,'held'),refusedList=path.join(home,'refused'),overlapId=randomUUID();
  const overlap=install('overlap',[],{SCODE_DIRECT_FIXTURE_LIST_GATE:held,SCODE_DIRECT_FIXTURE_LIST_REFUSED:refusedList});
  fs.writeFileSync(refusedList,'');
  const listed=rows(recoveryJournal).filter(row=>row.method==='_sudocode/a2a/agent_list').length;
  const previous=spawn(process.execPath,[server,'--claude','--config',overlap.file],{stdio:['pipe','ignore','inherit'],
    env:{...process.env,CLAUDE_CODE_ENTRYPOINT:'cli',CLAUDE_CODE_SESSION_ID:overlapId,CLAUDE_PROJECT_DIR:workspace}});
  const previousExit=once(previous,'close');
  try {
    await until(()=>rows(recoveryJournal).filter(row=>row.method==='_sudocode/a2a/agent_list').length>listed,20000,'the first adapter lists agents');
    previous.stdin.end();
    const next=await open(overlap.file,overlapId);
    await until(async()=>(await next.status()).notifications==='recovery-required',10000,'the next bridge does not know the outcome yet');
    fs.writeFileSync(held,'');await previousExit;
    await until(async()=>(await next.status()).notifications==='recovering-same-session',30000,'the next bridge adopts the resumable outcome');
    fs.rmSync(refusedList);
    await until(async()=>(await next.status()).closed===false,30000,'the next bridge finishes the operation without a command');
    assert.equal(rows(path.join(home,'mint.jsonl')).filter(row=>row.threadId===overlapId).length,1,'two bridges issue one credential');
    await next.client.close();
  } finally {fs.writeFileSync(held,'');previous.stdin.end();await previousExit;}
  // The command settles the session while its previous bridge still waits. That bridge's
  // older outcome arrives afterwards and does not undo the completed enrollment.
  const lateHeld=path.join(home,'late-held'),lateRefused=path.join(home,'late-refused'),lateId=randomUUID();
  const late=install('late',[],{SCODE_DIRECT_FIXTURE_LIST_GATE:lateHeld,SCODE_DIRECT_FIXTURE_LIST_REFUSED:lateRefused});
  fs.writeFileSync(lateRefused,'');
  const calls=()=>rows(recoveryJournal).filter(row=>row.method==='_sudocode/a2a/agent_list').length,called=calls();
  const slow=spawn(process.execPath,[server,'--claude','--config',late.file],{stdio:['pipe','ignore','inherit'],
    env:{...process.env,CLAUDE_CODE_ENTRYPOINT:'cli',CLAUDE_CODE_SESSION_ID:lateId,CLAUDE_PROJECT_DIR:workspace}});
  const slowExit=once(slow,'close');
  try {
    await until(()=>calls()>called,20000,'the previous adapter lists agents');
    slow.stdin.end();
    const next=await open(late.file,lateId);
    await until(async()=>(await next.status()).notifications==='recovery-required',10000,'the next bridge does not know the outcome yet');
    // The launch policy is not part of the operation: the command's own scode answers at once.
    const lateGrant=path.join(home,'late-grant.json'),policy=JSON.parse(fs.readFileSync(lateGrant,'utf8'));
    delete policy.scode.env.SCODE_DIRECT_FIXTURE_LIST_GATE;delete policy.scode.env.SCODE_DIRECT_FIXTURE_LIST_REFUSED;
    fs.writeFileSync(lateGrant,JSON.stringify(policy));
    assert.equal((await recover(recoveryCommand((await next.status()).recovery,lateId,late.file))).state,'ready');
    fs.writeFileSync(lateHeld,'');await slowExit;
    assert.equal(late.state(lateId),'ready','a late outcome cannot replace a completed enrollment');
    await until(async()=>(await next.status()).closed===false,30000,'the next bridge attaches');
    await next.client.close();
  } finally {fs.writeFileSync(lateHeld,'');slow.stdin.end();await slowExit;}
  // The Node may have issued a credential and its answer was lost: the command changes nothing and submits nothing.
  const lost=install('lost',['lost']),lostId=randomUUID(),unknown=await open(lost.file,lostId);
  try {
    await until(async()=>(await unknown.status()).notifications==='recovery-required',20000,'a lost answer requires recovery');
    const before=minted();
    await assert.rejects(()=>recover([process.execPath,server,'--recover-claude-binding',lostId,'--config',lost.file]),
      error=>/original issuance may have committed/.test(String((error as {stderr:string}).stderr)));
    assert.equal(lost.state(lostId),'recovery_required');assert.equal(minted(),before,'an uncertain issuance is never resubmitted');
  } finally {await unknown.client.close();}
}
/** Codex threads whose enrollment outcome is unknown, with a real shared owner
 * over a private native fixture: the answer of the Node was lost, and its receipt turns up later. */
async function codexRecovery(version: 1|2){
  const home=path.join(root,'codex-recovery-'+version);fs.mkdirSync(home);
  const entry=path.join(sdk,'dist/server.cjs'),threads=[randomUUID(),randomUUID(),randomUUID()];
  const nativeServer=new WebSocketServer({host:'127.0.0.1',port:0});
  nativeServer.on('connection',socket=>socket.on('message',bytes=>{
    const call=JSON.parse(bytes.toString());if(call.id===undefined)return;
    const result=call.method==='initialize'?{userAgent:'fixture'}:call.method==='thread/loaded/list'?{data:threads,nextCursor:null}
      :call.method==='thread/read'?{thread:{id:call.params.threadId,cwd:workspace,status:{type:'idle'},
        parentThreadId:null,threadSource:'user',ephemeral:false,canAcceptDirectInput:true,turns:[]}}
      :['thread/queue/list','thread/turns/list'].includes(call.method)?{data:[],nextCursor:null}:{};
    socket.send(JSON.stringify({id:call.id,result}));
  }));
  await once(nativeServer,'listening');
  const reservation=createServer();await new Promise<void>(resolve=>reservation.listen(0,'127.0.0.1',resolve));
  const nativeAddress=nativeServer.address(),ownerAddress=reservation.address();
  assert.ok(nativeAddress&&typeof nativeAddress!=='string'&&ownerAddress&&typeof ownerAddress!=='string');
  await new Promise<void>(resolve=>reservation.close(()=>resolve()));
  const grantPath=path.join(home,'grant.json'),runtime=path.join(home,'runtime.json'),auditLog=path.join(home,'audit.jsonl'),state=path.join(home,'bindings');
  fs.writeFileSync(grantPath,JSON.stringify({...grant,stateDirectory:path.join(home,'operator'),nexusArgv:[...grant.nexusArgv.slice(0,2),home,'lost'],
    scode:{...grant.scode,env:{HYDRA_DIRECT_FIXTURE_JOURNAL:path.join(home,'acp.jsonl')}}}));
  const env=Object.fromEntries(Object.entries(process.env).filter(([key,value])=>key!=='CODEX_THREAD_ID'&&value!==undefined)) as Record<string,string>;
  const enrollmentArgv=[process.execPath,entry,'--enroll-codex','--config',grantPath];
  fs.writeFileSync(runtime,JSON.stringify({version,mode:'codex-autojoin',stateDirectory:state,auditLog,peers:[],peerInputVersion:3,enrollmentArgv,
    native:{codexArgv:[process.execPath,path.join(sdk,'test/fixtures/codex-stdio-proxy.mjs'),String(nativeAddress.port),'normal'],
      socket:'fixture-native.sock',env:{...env,SCODE_NATIVE_ENV_SENTINEL:'owned-proxy'},closeTimeoutMs:600},
    endpoint:{port:ownerAddress.port,token:'0'.repeat(64)}}));
  const rows=(file: string)=>fs.existsSync(file)?fs.readFileSync(file,'utf8').trim().split('\n').map(line=>JSON.parse(line)):[];
  const binding=(id: string)=>JSON.parse(fs.readFileSync(path.join(state,id+'.json'),'utf8'));
  const run=async(argv: string[])=>JSON.parse(await commandOutput(argv));
  const observed=async(id: string)=>(await run([process.execPath,entry,'--observe-codex-owner','--config',runtime]).catch(()=>undefined))
    ?.agents.find((row: {threadId:string})=>row.threadId===id);
  const until=async(id: string,wanted: string)=>{
    let row;for(const end=Date.now()+40000;(row=await observed(id))?.state!==wanted;await new Promise(resolve=>setTimeout(resolve,200))){
      if(Date.now()>end)assert.fail(`${id} is not ${wanted}: ${JSON.stringify(row)} ${JSON.stringify(rows(auditLog).slice(-5))}`);
    }
    return row;
  };
  // The answer that was lost: the Node did issue the credential.
  const receipt=(id: string)=>{
    const {actor,operationId}=binding(id),credentialDirectory=path.join(home,actor);fs.mkdirSync(credentialDirectory);
    fs.writeFileSync(path.join(credentialDirectory,'credential.json'),JSON.stringify({version:1,agent:actor}));
    fs.writeFileSync(path.join(home,'operations',actor+'.receipt'),JSON.stringify({version:1,actor,operationId,credentialDirectory}));
  };
  const start=()=>{
    const child=spawn(process.execPath,[entry,'--config',runtime,'--codex-owner'],{stdio:['ignore','ignore','inherit'],env});
    const exited=once(child,'close');
    return {child,stop:async()=>{if(child.exitCode===null&&child.signalCode===null)child.kill('SIGTERM');await exited;}};
  };
  const client=new Client({name:'codex-recovery',version:'1'});
  let owner=start();
  try {
    const [first,second,third]=threads;
    const row=await until(first,'recovery_required');
    for(const id of [second,third])await until(id,'recovery_required');
    assert.deepEqual(row.recovery,[process.execPath,entry,'--recover-codex-binding',first,'--config',runtime]);
    await client.connect(new StdioClientTransport({command:process.execPath,args:[entry,'--codex','--config',runtime],env,stderr:'inherit'}));
    const tools=async()=>(await client.listTools()).tools.map(tool=>tool.name).sort();
    const expected=version===1?['scode_agent_list','scode_inbox','scode_send']:['scode_agent_list','scode_send'];
    assert.deepEqual(await tools(),expected);
    const refused=JSON.stringify(await client.callTool({name:'scode_agent_list',arguments:{},_meta:{threadId:first}}));
    assert.ok(refused.includes('--recover-codex-binding '+first)&&!refused.includes('runtime.json'),refused);
    assert.ok(!refused.includes('server.cjs')&&!refused.includes('grant.json'),'only the observer may expose local recovery paths');
    await assert.rejects(run(row.recovery),/original issuance may have committed/);
    assert.equal(binding(first).state,'recovery_required','without a receipt the binding stays as it is');
    receipt(first);
    const recovered=await run(row.recovery);
    assert.ok(['ready','completed'].includes(recovered.state),JSON.stringify(recovered));
    const attached=await until(first,'connected');
    assert.equal(attached.recovery,undefined,'a connected owner no longer suggests recovery');
    assert.equal(attached.actor,row.actor);
    assert.deepEqual(await tools(),expected);
    assert.equal(owner.child.exitCode,null,'the owner attached the thread without a restart');
    assert.equal(binding(first).acp.sessionId,recovered.acpSessionId);
    assert.equal((await run(row.recovery)).state,'ready','recovering again changes nothing');
    const waits=rows(auditLog).filter(entry=>entry.phase==='attachment_error'&&/missing its completed SDK result/.test(entry.error));
    assert.equal(waits.length,threads.length,'an unchanged wait is logged once for each thread');
    await client.close();await owner.stop();
    // Without an owner the command settles the binding itself.
    receipt(second);
    assert.equal((await run([process.execPath,entry,'--recover-codex-binding',second,'--config',runtime])).state,'ready');
    assert.equal(binding(second).state,'ready');
    // The operation was completed while no owner ran, and nobody settled it: the next owner does.
    receipt(third);
    const {actor,operationId,threadId,workspace:cwd}=binding(third);
    await commandOutput(enrollmentArgv,JSON.stringify({version:1,actor,operationId,threadId,workspace:cwd}));
    assert.equal(binding(third).state,'recovery_required');
    owner=start();
    for(const id of threads)await until(id,'connected');
    // A ready thread whose operator records are gone is refused, not enrolled again.
    const settledBytes=fs.readFileSync(path.join(state,first+'.json'));
    const starts=()=>rows(path.join(home,'acp.jsonl')).filter(entry=>entry.method==='initialize').length,started=starts();
    for(const [name,reason] of [['result.json',/missing its completed SDK result/],['operation.json',/no operation record/]] as const){
      const record=path.join(home,'operator',binding(first).actor,name);
      fs.renameSync(record,record+'.away');
      try {
        await assert.rejects(run(row.recovery),reason);
        assert.ok(!fs.existsSync(record),'the refused command reserves and completes nothing');
      } finally {fs.renameSync(record+'.away',record);}
    }
    assert.equal(starts(),started,'the refused command starts no scode');
    assert.deepEqual(fs.readFileSync(path.join(state,first+'.json')),settledBytes);
    assert.equal(rows(path.join(home,'mint.jsonl')).length,threads.length,'every thread is issued one credential');
    console.log('PASS Codex binding recovery profile='+version+' tools='+expected.length+' owner=live,stopped,restarted');
  } finally {
    await client.close();await owner.stop();
    for(const socket of nativeServer.clients)socket.terminate();
    await new Promise<void>(resolve=>nativeServer.close(()=>resolve()));
  }
}
void Promise.allSettled([main(),slowClaudeEnrollment(),claudeRecovery(),codexRecovery(1).then(()=>codexRecovery(2))]).then(results=>{
  const failed=results.filter(result=>result.status==='rejected').map(result=>result.reason);
  if(failed.length)throw failed.length===1?failed[0]:new AggregateError(failed,'Several enrollment journeys failed');
}).finally(async()=>{
  for(const socket of server.clients)socket.close();await new Promise<void>(resolve=>server.close(()=>resolve()));
  // All owned children have closed. Allow finite filesystem cleanup retries for
  // transient Windows ENOTEMPTY/EPERM; exhausting them still fails the journey.
  await fs.promises.rm(root,{recursive:true,force:true,maxRetries:3,retryDelay:100});
}).then(()=>{
  console.log('Operator enrollment process integration PASS: distinct same-project actors, private ACP bindings, original SID resume, Unknown/no retry, refusal retry, post-issuance resume, slow Claude enrollment, Claude recovery command, Codex recovery with and without an owner, operation identity over operator policy, launch policy refresh, refreshed executable and ready binding reconnect; protocol fixture only');
}).catch(error=>{console.error(error);process.exitCode=1;});
