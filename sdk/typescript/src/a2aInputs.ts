import { z } from 'zod';

// Use the same strict shapes for the public helpers and both MCP hosts.
// Check whitespace without trimming any bytes from the audited request.
const nonblank = z.string().min(1).refine(value => /\P{White_Space}/u.test(value));
export const scodeSendInput = z.object({
  to: nonblank,
  message: z.string().min(1),
  summary: nonblank,
  delivery: z.enum(['steer', 'queue']).optional(),
}).strict();

export const scodeAgentListInput = z.object({}).strict();
export type ScodeMessage = z.infer<typeof scodeSendInput>;
