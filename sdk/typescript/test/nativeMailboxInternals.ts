// Test-only access to the production controller. Never exported by the package.
export { openCodexMailboxWake, readCodexMailboxSnapshot, mailboxSubmissionTextBudget } from '../src/codexMailboxWake';
export { MAILBOX_DELIVERY_PROVENANCE, MAILBOX_HOST_RECEIPT } from '../src/mailboxPresentation';
export { openCodexMailboxOwner } from '../src/codexMailboxOwner';
export { openScodeMailbox } from '../src/scodeMailbox';
export { upgradedMailboxProfile, bindProfile, writeBinding, canonicalWorkspace } from '../src/codexBindings';
export { journalHash } from '../src/codexJournal';
