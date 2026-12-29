import { z } from 'zod';

const ownerObservation = z.object({
  mode: z.literal('codex-autojoin'), state: z.string().min(1), ownerPid: z.number().int().positive().optional(),
  agents: z.array(z.object({
    actor: z.string(), threadId: z.string().min(1), state: z.string().min(1),
    receiverAttached: z.boolean().optional(),
    receiver: z.object({
      input: z.object({inputOwner: z.enum(['client', 'session']).optional()}).optional(),
      build: z.object({version: z.string().min(1), gitSha: z.string().optional()}).optional(),
    }).optional(),
  })),
});

/** Project status from the existing owner into the operator's read-only report.
 * `recovery` is the exact command for a thread that needs one. */
export function codexOwnerObservation(raw: unknown, recovery?: (threadId: string) => string[]) {
  const status = ownerObservation.parse(raw);
  const agents = status.agents.map(row => {
    const attached = row.receiverAttached ?? (row.state === 'connected' && row.receiver ? true : null);
    const receiver = attached === true ? row.receiver : undefined;
    return {
      actor: row.actor,
      threadId: row.threadId,
      state: row.state,
      receiverAttached: attached,
      inputOwner: receiver?.input?.inputOwner ?? null,
      build: receiver?.build ?? null,
      ...(recovery && row.state === 'recovery_required' ? {recovery: recovery(row.threadId)} : {}),
    };
  });
  return {observedAt: new Date().toISOString(), state: status.state, ownerPid: status.ownerPid ?? null, agents};
}
