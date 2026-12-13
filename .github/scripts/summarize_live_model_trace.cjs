// Retain enough information to correlate a live failure with its gateway log.
// The artifact uses an explicit field list; request bodies and arbitrary
// headers stay out of it. Run after both successful and failed live tests.
const fs = require('node:fs');
const crypto = require('node:crypto');
const path = require('node:path');

const [input, output] = process.argv.slice(2);
if (!input || !output) throw new Error('Usage: summarize_live_model_trace.cjs INPUT OUTPUT');
const { clean, writeEvidence, providerFailure } = require('./live_model_evidence.cjs');
const report = { traceFiles: 0, malformedLines: 0, malformedRecords: [], requests: [] };
const keyFor = (sessionId, requestId) => JSON.stringify([sessionId, requestId]);
const requests = [];
const capturedShapes = new Map();
const replayIds = new Set();
const responses = new Map();
const refusals = new Map();
const usages = new Map();
const streamErrors = new Map();
const failures = new Map();
const progress = new Map();
for (const file of [3, 2, 1, 0].map(n => n ? `${input}.${n}` : input)) {
  if (!fs.existsSync(file)) continue;
  report.traceFiles++;
  for (const [index, line] of fs.readFileSync(file, 'utf8').split(/\r?\n/).entries()) {
    if (!line.trim()) continue;
    let event;
    try { event = JSON.parse(line); } catch {
      report.malformedLines++;
      if (report.malformedRecords.length < 20) {
        // Retain a bounded structural fingerprint, never a fragment of a
        // malformed body/header or JSON.parse's potentially sensitive snippet.
        report.malformedRecords.push({
          file: path.basename(file), line: index + 1, bytes: Buffer.byteLength(line),
          sha256: crypto.createHash('sha256').update(line).digest('hex'),
        });
      }
      continue;
    }
    const data = event.attributes ?? {};
    const sessionId = event.session_id;
    const requestId = data.request_id;
    const key = keyFor(sessionId, requestId);
    if (event.event === 'request_started' && typeof requestId === 'string' && typeof data.initial_request_id === 'string') {
      if (!replayIds.has(key)) {
        requests.push({ sessionId, requestId, initialRequestId: data.initial_request_id });
        replayIds.add(key);
      }
    } else if (event.event === 'response_debug') {
      const ids = {};
      for (const [name, value] of Object.entries(data.headers ?? {})) {
        const header = name.toLowerCase();
        if (typeof value === 'string' && ['request-id', 'x-request-id', 'x-client-request-id', 'x-oneapi-request-id'].includes(header)) {
          ids[header] = value;
        }
      }
      responses.set(key, { status: data.status, ids });
    } else if (event.event === 'response_usage') {
      usages.set(key, {
        inputTokens: data.input_tokens, outputTokens: data.output_tokens,
        cacheReadTokens: data.cache_read_input_tokens,
        cacheWriteTokens: data.cache_creation_input_tokens,
        reportedTotalTokens: data.reported_total_tokens,
      });
    } else if (event.event === 'request_failed') {
      const rows = failures.get(key) ?? [];
      rows.push({ attempt: data.attempt, retryable: data.retryable,
        durationMs: data.duration_ms, error: clean(data.error) });
      failures.set(key, rows);
    } else if (event.event === 'response_stream_progress') {
      const rows = progress.get(key) ?? [];
      rows.push({ phase: clean(data.phase, 64), chunks: data.chunks_read, bytes: data.bytes_read,
        bufferedBytes: data.buffered_bytes, unframedJson: data.unframed_json,
        frames: data.sse_events_read, events: data.normalized_events,
        textDeltas: data.text_deltas, thinkingDeltas: data.thinking_deltas,
        toolDeltas: data.tool_deltas, elapsedMs: data.elapsed_ms, finished: data.finished });
      progress.set(key, rows);
    } else if (event.event === 'stream_error') {
      streamErrors.set(key, {
        chunksRead: data.chunks_read, eventsRead: data.sse_events_read,
        usageSeen: data.usage_seen, streamFinished: data.stream_finished,
        message: clean(data.error_message),
      });
    } else if (event.event === 'provider_refusal') {
      refusals.set(key, {
        model: clean(data.model, 256), category: clean(data.category, 256),
        explanation: clean(data.explanation),
      });
    } else if (event.event === 'request_debug') {
      const body = data.body ?? {};
      const messages = Array.isArray(body.messages) ? body.messages : [];
      const system = typeof body.system === 'string' ? body.system
        : (Array.isArray(body.system) ? body.system.map(block => block.text ?? '').join('\n')
          : messages.filter(message => message.role === 'system')
            .map(message => typeof message.content === 'string' ? message.content : '').join('\n'));
      const environment = system.split(/\r?\n/)
        .filter(line => /^\s*-\s*(Working directory|Platform):/.test(line))
        .slice(0, 20).map(line => clean(line));
      const assistantTools = [];
      const captureCall = (name, args) => {
        if (typeof args === 'string') {
          try { args = JSON.parse(args); } catch { args = {}; }
        }
        assistantTools.push({ name: clean(name, 256), path: clean(args?.path ?? args?.file_path) });
      };
      for (const message of messages) {
        if (message.role !== 'assistant') continue;
        for (const block of Array.isArray(message.content) ? message.content : []) {
          if (block.type !== 'tool_use') continue;
          captureCall(block.name, block.input);
        }
        for (const call of Array.isArray(message.tool_calls) ? message.tool_calls : []) {
          captureCall(call.function?.name, call.function?.arguments);
        }
      }
      for (const item of Array.isArray(body.input) ? body.input : []) {
        if (item.type === 'function_call') captureCall(item.name, item.arguments);
      }
      let origin, route;
      try { const url = new URL(data.url); origin = url.origin; route = url.pathname; } catch {}
      const shape = { origin: clean(origin), route: clean(route, 256),
        model: clean(body.model, 256), messageCount: messages.length, environment, assistantTools };
      capturedShapes.set(key, shape);
      requests.push({ sessionId, requestId, shape });
    }
  }
}
for (const { sessionId, requestId, initialRequestId, shape } of requests) {
  const request = { requestId: clean(requestId, 256), sessionId: clean(sessionId, 256),
    initialRequestId: clean(initialRequestId, 256), ...(shape ?? capturedShapes.get(keyFor(sessionId, initialRequestId))) };
  report.requests.push(request);
  const response = responses.get(keyFor(sessionId, requestId));
  if (response) {
    request.response = { status: response.status,
      ids: Object.fromEntries(Object.entries(response.ids).map(([name, value]) => [name, clean(value, 256)])) };
  }
  const keys = [requestId, ...Object.values(response?.ids ?? {})].map(id => keyFor(sessionId, id));
  const find = map => keys.map(key => map.get(key)).find(value => value !== undefined);
  request.refusal = find(refusals);
  request.usage = find(usages);
  request.streamError = find(streamErrors);
  request.failures = find(failures);
  request.streamProgress = find(progress);
  request.providerFailure = providerFailure(request.streamError ? undefined : request.response?.status,
    request.streamError?.message ?? request.failures?.map(failure => failure.error).join('\n'));
  if (request.providerFailure) {
    console.error(`::error title=Live provider failure (${request.providerFailure})::Request ${request.requestId} could not complete provider acceptance. See the retained evidence.`);
  }
}
writeEvidence(output, report);
console.log(`Live model evidence: ${report.requests.length} requests, ${report.malformedLines} malformed lines`);
if (report.malformedLines) {
  console.error('Live model evidence is incomplete; malformed record fingerprints were preserved.');
  process.exitCode = 1;
}
