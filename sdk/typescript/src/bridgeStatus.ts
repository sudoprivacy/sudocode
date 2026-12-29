import type { Client } from '@modelcontextprotocol/sdk/client/index.js';
import type { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';

/** Single-session diagnostics, or the private, authenticated owner observer.
 * The shared Codex frontend must never register this resource. */
export const BRIDGE_STATUS_URI = 'scode://bridge/status';
const mimeType = 'application/json';

export function registerBridgeStatus(server: McpServer, snapshot: () => unknown): void {
  server.registerResource('Bridge status', BRIDGE_STATUS_URI, {
    description: 'Read the current bridge state without refreshing delivery or starting a session.',
    mimeType, annotations: { audience: ['user'] },
  }, async () => ({
    contents: [{ uri: BRIDGE_STATUS_URI, mimeType, text: JSON.stringify(snapshot()) }],
  }));
}

/** Check the exact resource before accepting a diagnostic from a bridge. */
export async function readBridgeStatus(client: Pick<Client, 'readResource'>): Promise<Record<string, unknown>> {
  const { contents } = await client.readResource({ uri: BRIDGE_STATUS_URI }, { timeout: 5000 });
  const item = contents[0];
  if (contents.length !== 1 || item?.uri !== BRIDGE_STATUS_URI || item.mimeType !== mimeType
      || 'blob' in item || !('text' in item) || typeof item.text !== 'string') throw new Error('Invalid bridge status resource');
  const snapshot: unknown = JSON.parse(item.text);
  if (!snapshot || typeof snapshot !== 'object' || Array.isArray(snapshot)) throw new Error('Invalid bridge status');
  return snapshot as Record<string, unknown>;
}
