import type { InitializeResponse } from '@agentclientprotocol/sdk';

// Version 3 transfers ownership of peer input. Only the second frame
// encoding also binds the ordered delivery IDs. These are wire constants,
// never attachment settings or model-provided options.
export const peerInputContract = { version: 3, ackEncoding: 'scode-ack-v2' } as const;

/** Check the producer before opening a session and at the public boundary
 * for callers that supply a connection directly. */
export function requirePeerInput(response: InitializeResponse) {
  const input = (response._meta?.sudocode as { peerInput?: {
    version?: unknown; ackEncoding?: unknown; peers?: unknown; textBytes?: unknown;
  } } | undefined)?.peerInput;
  const { version, ackEncoding } = peerInputContract;
  if (input?.version !== version) {
    const answered = input?.version === undefined ? 'no version' : `version ${JSON.stringify(input.version)}`;
    throw new Error(`Client-owned peer input requires peerInput version ${version} and this scode answered ${answered}; update scode`);
  }
  if (input.ackEncoding !== ackEncoding) {
    throw new Error(`Mailbox reception requires ${ackEncoding} for delivery-bound receipts; update scode and its bridge together, then resume the original session`);
  }
  return input;
}
