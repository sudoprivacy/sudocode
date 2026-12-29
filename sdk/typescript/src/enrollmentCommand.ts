import { spawn } from 'node:child_process';
import { CodexEnrollmentError } from './codexAutojoin';
import type { CodexAgentClaim } from './codexBindings';

/** The Node operator command may take this long to answer for one claim. */
const ISSUANCE_LIMIT_MS = 30_000;
/** After the credential is issued, the adapter's remaining stages share this
 * limit. The adapter reports its expiry itself, as `resumable`. */
export const COMPLETION_LIMIT_MS = 60_000;
/** The longest the adapter waits for its own scode to close, whatever the launch
 * policy allows a running bridge. */
export const ADAPTER_CLOSE_LIMIT_MS = 5_000;
/** The bridge's limit for the whole adapter: both stages, plus its start and the
 * close of its scode. A kill here cannot tell whether a credential was issued,
 * so the adapter's own limits have to expire first. */
export const ADAPTER_LIMIT_MS = ISSUANCE_LIMIT_MS + COMPLETION_LIMIT_MS + ADAPTER_CLOSE_LIMIT_MS + 5_000;

/** The installed operator command receives one public claim, with no shell,
 * bounded output and no retries. Only a typed pre-submission refusal is safe
 * to repeat; every post-spawn transport failure remains Unknown.
 */
export function runEnrollmentCommand(argv: string[], claim: CodexAgentClaim,
  limitMs = ISSUANCE_LIMIT_MS): Promise<unknown> {
  return new Promise((resolve,reject) => {
    const child = spawn(argv[0],argv.slice(1),{stdio:['pipe','pipe','ignore'],shell:false,windowsHide:true});
    let bytes = Buffer.alloc(0);
    let failure: Error | undefined;
    const kill = (error: Error) => {failure ??= error;child.kill('SIGKILL');};
    const timer = setTimeout(()=>kill(new Error('Enrollment response timed out; recover the original operation')),limitMs);
    child.on('error',error=>{failure ??= child.pid===undefined
      ? new CodexEnrollmentError('not_submitted',`Enrollment adapter did not start: ${error.message}`) : error;});
    child.stdin.on('error',error=>{failure ??= error;});
    child.stdout.on('data',(chunk: Buffer)=>{
      bytes = Buffer.concat([bytes,chunk]);
      if(bytes.length>8192)kill(new Error('Enrollment response exceeded its bound'));
    });
    child.once('close',(code,signal)=>{
      clearTimeout(timer);
      try {
        if(failure)throw failure;
        if(bytes.length===0)throw new Error(`Enrollment command exited (${signal ?? code}) without a response`);
        const result = JSON.parse(bytes.toString('utf8'));
        if(result && ['not_submitted','resumable','unknown'].includes(result.outcome) && typeof result.detail==='string') {
          throw new CodexEnrollmentError(result.outcome,result.detail);
        }
        if(code!==0)throw new Error(`Enrollment exited ${code}; recover the original operation`);
        resolve(result);
      } catch(error) {reject(error);}
    });
    child.stdin.end(JSON.stringify(claim)+'\n');
  });
}
