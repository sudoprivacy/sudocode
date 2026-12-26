import type { CodexConnection } from './codexConnection';
import type { MailboxScodeUpgrade } from './codexBindings';
import { mailboxSubmissionTextBudget, openCodexMailboxWake } from './codexMailboxWake';
import { mailboxTextBudget, openScodeMailbox, scodeMailboxHeads, type ScodeMailbox } from './scodeMailbox';
import type { ScodeConnection } from './scodeAcp';

/** Admission of one mailbox receiver: both presentation bounds and a check of
 * the actual server connection, run before every mailbox call. The production
 * provider is `codexMailboxAdmission`. */
export interface CodexMailboxAdmission {
  encodedResultBytes: number;
  encodedSubmissionBytes: number;
  /** Adopt one already bound session. Other loaded roots and their enrollment
   * operations stay outside this owner's scope. */
  existingBinding?: Readonly<{ threadId: string; actor: string; acpSessionId: string; scodeUpgrade?: MailboxScodeUpgrade }>;
  qualified(native: CodexConnection, threadId: string): Promise<boolean>;
}

/** Compose one already verified mailbox receiver under the shared owner's
 * lifetime fence. `wakeJournal` holds the binding's durable submission budget. */
export async function openCodexMailboxOwner(options: {
  actor: string; threadId: string; connection: ScodeConnection; native: CodexConnection;
  wakeJournal: string; admission: CodexMailboxAdmission;
}) {
  const { actor, threadId, connection, native, wakeJournal, admission } = options;
  let closed = false;
  const qualified = () => closed ? Promise.resolve(false) : admission.qualified(native, threadId);
  const requireQualified = async () => {
    if (!await qualified()) throw new Error('native_unqualified: actual owning server and queue/tool presentation settings require qualification');
  };
  await requireQualified();
  let raw: ScodeMailbox | undefined;
  let wake: ReturnType<typeof openCodexMailboxWake> | undefined;
  try {
    const maxTextBytes = Math.min(mailboxTextBudget(admission.encodedResultBytes),
      mailboxSubmissionTextBudget(actor, threadId, admission.encodedSubmissionBytes));
    raw = openScodeMailbox(connection, threadId, admission.encodedResultBytes, maxTextBytes);
    const mailbox: ScodeMailbox = {
      async inbox(input) {
        await requireQualified();
        const result = await raw!.inbox(input);
        void wake?.evaluate();
        return result;
      },
      async inspect() { await requireQualified(); return raw!.inspect(); },
      async close() { await close(); },
    };
    wake = openCodexMailboxWake({ actor, threadId, native, qualified,
      encodedSubmissionBytes: admission.encodedSubmissionBytes,
      journal: wakeJournal,
      async offer() {
        const offer = await mailbox.inspect();
        const heads = scodeMailboxHeads(offer);
        if (offer.unread && !heads.length) throw new Error('Unread mailbox has no offered head');
        return { heads, text: offer.text };
      },
    });
    let closing: Promise<void> | undefined;
    const close = () => closing ??= (async () => {
      closed = true;
      // Prevent new tool calls, then drain the wake reader and all ACKs. The
      // outer owner separately joins its ACP child.
      const results = await Promise.allSettled([wake!.close(), raw!.close()]);
      const failed = results.find(result => result.status === 'rejected');
      if (failed?.status === 'rejected') throw failed.reason;
    })();
    return { mailbox, evaluate: wake.evaluate, notify: wake.notify, status: wake.status, close };
  } catch (error) {
    await wake?.close(); await raw?.close(); throw error;
  }
}
