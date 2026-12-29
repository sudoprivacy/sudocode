import type { CodexConnection } from './codexConnection';
import type { MailboxScodeUpgrade } from './codexBindings';
import { mailboxSubmissionTextBudget, openCodexMailboxWake } from './codexMailboxWake';
import { mailboxTextBudget, openScodeMailbox, scodeInboxInput, scodeMailboxHeads, type ScodeMailbox } from './scodeMailbox';
import { bindMailboxConsumption } from './mailboxConsumption';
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
  wakeJournal: string; admission: CodexMailboxAdmission; manualInbox?: boolean;
}) {
  const { actor, threadId, connection, native, wakeJournal, admission } = options;
  let closed = false;
  const qualified = () => closed ? Promise.resolve(false) : admission.qualified(native, threadId);
  const requireQualified = async () => {
    if (!await qualified()) throw new Error('native_unqualified: actual owning server and queue/tool presentation settings require qualification');
  };
  await requireQualified();
  let raw: ReturnType<typeof openScodeMailbox> | undefined;
  let wake: ReturnType<typeof openCodexMailboxWake> | undefined;
  try {
    const { encodedSubmissionBytes, encodedResultBytes } = admission;
    // Keep the original common window size (including the native envelope)
    // so outstanding read/after tokens remain valid on a package upgrade.
    const windowBytes = Math.min(mailboxTextBudget(encodedResultBytes),
      mailboxSubmissionTextBudget(actor, threadId, Math.min(encodedResultBytes, encodedSubmissionBytes)));
    const wholeBytes = mailboxSubmissionTextBudget(actor, threadId, encodedSubmissionBytes);
    raw = openScodeMailbox(connection, threadId, encodedResultBytes, windowBytes, wholeBytes);
    const mailbox: ScodeMailbox = {
      async inbox(input) {
        const request = scodeInboxInput.parse(input);
        const result = await wake!.recover(() => raw!.inbox(request));
        void wake?.evaluate('event');
        return result;
      },
      async inspect() { await requireQualified(); return raw!.inspect(); },
      async close() { await close(); },
    };
    const consumption = bindMailboxConsumption(raw, { actor, threadId, acpSessionId: connection.sessionId }, requireQualified);
    wake = openCodexMailboxWake({ actor, threadId, native, qualified,
      encodedSubmissionBytes: admission.encodedSubmissionBytes,
      journal: wakeJournal, manualInbox: options.manualInbox,
      async offer(phase, target) {
        await requireQualified();
        const offer = await raw!.inspectDelivery(phase, !target);
        const heads = scodeMailboxHeads(offer);
        if (offer.unread && !heads.length) throw new Error('Unread mailbox has no offered head');
        if (phase === 'submission' && target) {
          const selected = await consumption.presentation(offer, target.conversation, target.held, target.confirmed);
          return selected ? { heads, ...selected } : { heads:[], text:'' };
        }
        return { heads, text:offer.text, receipts:consumption.receipts(offer) };
      },
      commit: consumption.commit,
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
