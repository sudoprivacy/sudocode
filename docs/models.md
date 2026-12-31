# Models

`scode` is model-agnostic. This page describes the model aliases that
ship with `scode` and the provider-specific request handling.

## Model selection

A session runs the first model named by:

1. `--model <name>`
2. `ANTHROPIC_MODEL`
3. `model` in settings (local, then project, then user)
4. the compiled-in default

An explicit `--model` wins over `ANTHROPIC_MODEL` and the configured `model`,
including when it names the compiled-in default model. The same selection
applies to interactive sessions, resumed sessions, `-p` and every `scode acp`
session.

The selection is made when a session starts or resumes, in that session's
workspace. It does not change a running session. A long-running `scode acp`
process picks up a changed default for its next session.

`--model` uses the selected account's credentials and quota. It does not change
accounts or replenish an exhausted quota. Use `--account <profile>` to select a
configured account for this invocation, for example:

```bash
scode --account sudorouter --model gpt-6-luna
```

### `auto`

`auto` names no model. The place that says it behaves as if it had named none.

| Where | Result |
|---|---|
| `--model auto` | same as no flag |
| `ANTHROPIC_MODEL=auto` | same as unset |
| `"model": "auto"` in a settings file | that file names none; a lower file's model applies |
| `/model auto`, ACP `session/set_model` | the session returns to steps 2 to 4 |
| sub-agent `model: "auto"` | same as omitted: the parent's model |

`auto` is reserved. A configured model or alias with that name is not used.

## Aliases

Short names resolve to the current pinned versions. `auto` is not an alias;
see [`auto`](#auto) above.

| Alias | Resolves to | Provider |
|---|---|---|
| `opus` | The compiled-in default (`claude-opus-5-6`) | Anthropic |
| `sonnet` | `claude-sonnet-4-6` | Anthropic |
| `haiku` | `claude-haiku-4-5` | Anthropic |
| `grok` | `grok-3` | xAI |

```bash
scode --model opus
scode --model sonnet --auth subscription
```

For the canonical live alias list, run `scode --help`.

The aliases are shortcuts. Use `/model` to see models exposed by the current
endpoint and account, or pass a full model ID with `scode --model <id>`.

## Automatic discovery

For Anthropic and OpenAI-compatible connections, scode queries `/v1/models`
(or `/models` below a base URL that already includes `/v1`) using the same
resolved endpoint and credentials as inference. It does not require an account
named `sudorouter`.

CLI and ACP refresh in the background at startup and when active use finds a
catalog older than five minutes. A successful refresh updates the running
session's model picker, completions and capability lookups. Failed or incomplete
refreshes retain the previous catalog; an empty successful response clears it.

Catalogs live under `cache/model-catalogs/` in the config directory, keyed by a
hash of the endpoint and authentication headers. Accounts on the same endpoint
have separate caches. Credentials are never written into these catalog files.
Provider-managed credential-file connections and native Gemini/Codex discovery retain
their existing behavior.

### Tool support

An endpoint can publish `tool_calling_supported: false` for a deployment that
accepts plain chat but cannot run tools. Agent requests to that deployment stop
before inference with an error asking you to select a tool-capable model. The
first request waits for initial discovery when no catalog is cached.

This field applies to the exact deployment ID on the current connection. An
omitted field means unknown and preserves existing behavior; scode does not
infer tool support from a model family name. The live compatibility report lists
a catalog-based rejection as `UNSUPPORTED`, with no inference attempt. It does
not count as a compatibility pass. Wrong answers remain failures.

## Config IDs, display names, and deployment IDs

These fields have different jobs:

- The model registry key and `alias` select a model configuration.
- `name` is a display label.
- `providers.<auth-mode>.model` is the exact model/deployment ID sent to the
  selected provider. Internal deployment IDs can include `/`.

The runtime announces the selected provider ID in conversation context on the
first turn and after a model switch. When asked which model it is, the assistant
uses the latest ID as the session's configured model. Earlier answers can be
stale after switching. This reports the request's routing ID; it does not
independently verify the provider's underlying model implementation.

Compaction uses the active provider's wire model ID for both requests and
capability lookups, including the output-token ceiling and automatic pressure
threshold. It must not size a request using a display name, a config alias, or
an older model recorded in a resumed transcript. Configured token limits match
full deployment IDs before trying the provider-prefix basename fallback.

## Model session affinity

The Anthropic Messages and OpenAI-compatible Chat Completions and Responses
clients send `X-Session-Id` by default, including on streaming requests.
The configured endpoint, including a third-party provider, can use this ID
to correlate requests in the same conversation. The gateway controls routing.
`X-Request-ID` still identifies individual requests.

Tool turns, retries and resuming the same session preserve the model session
ID. Forks and subagents have their own IDs. On SudoRouter, a summary request
uses its separate compaction ID and keeps the existing account affinity header.
Requests without a valid session ID of at least eight characters omit the header.

Use a direct model endpoint. Requests carrying the header follow redirects
only within the original scheme, host and effective port. The header is
omitted for token counting, model discovery, OAuth token requests, MCP,
Nexus mounts and the dedicated Codex and Gemini clients.

## Empty streamed responses

The engine retries a response once when it ends without text or tool content,
including responses with a normal stop frame or cache metadata. The retry stays
streaming and uses the same model and credentials. A second empty response fails
the turn. A completed answer is not regenerated.

An explicit Anthropic `stop_reason: "refusal"` ends the turn with a provider
refusal error, even when HTTP returned 200 or partial text preceded the refusal.
The CLI shows the provider's category and explanation when present, records
reported usage, and never retries that refusal. The live compatibility report
lists these outcomes as `REFUSED`, separately from successful answers and outages.
See [Anthropic's refusal protocol](https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback).

## Provider-specific handling

Anthropic SSE `error` events stop the response with the provider's error
type and message. They are not parsed as answer events or retried after the
stream has begun. See the [Anthropic stream error format](https://platform.claude.com/docs/en/build-with-claude/streaming#error-events).

Translating Claude-style messages to OpenAI-compatible chat completion
requests requires a few model-specific adjustments. Each rule below names
the model family and the request shape the family expects.

All detection strips a leading provider prefix (`dashscope/kimi-k2.5` →
`kimi-k2.5`) before matching.

### OpenAI-compatible reasoning fields

Chat Completions responses accept both `reasoning` (current vLLM) and
`reasoning_content` (older compatible APIs), in streaming `delta` objects and
non-streaming `message` objects. A nonempty `reasoning` takes precedence; if it
is absent, null, or empty, `reasoning_content` is used instead. When both are
present, the text is consumed once. It is emitted as thinking, separately from
the answer's `content`, through both the CLI and ACP.

### Azure DeepSeek inline reasoning

For `deepseek-*` deployment names ending in `-azure`, a leading
`<think>…</think>` envelope is parsed into a reasoning block followed by the
final answer. This follows the [Azure DeepSeek response format](https://learn.microsoft.com/en-us/azure/foundry/foundry-models/tutorials/get-started-deepseek-r1#reasoning-content).
Streaming accepts tags split across frames. An unclosed envelope fails the
response instead of treating unfinished reasoning as an answer. Reported usage
still includes the provider's reasoning tokens.

A nonempty `reasoning` or `reasoning_content` field takes precedence. In that
structured format, literal tags in the answer remain intact. Other model names
keep their existing text handling.

### Kimi family — tool result field shape

Affected models: any model whose canonical name starts with `kimi-`
(case-insensitive — for example `kimi-k2.5`, `kimi-k1.5`, `kimi-moonshot`).

Behavior: the `is_error` field is omitted from tool result messages.
The Kimi backends accept tool results without this field.

### Reasoning models — sampling parameter shape

Affected model families:

- OpenAI: `o1*`, `o3*`, `o4*`
- xAI: `grok-3-mini`
- Alibaba DashScope: `qwen-qwq*`, `qwq*`, `qwen3-*-thinking`

Behavior: `temperature`, `top_p`, `frequency_penalty`, and
`presence_penalty` are stripped from requests. `reasoning_effort` is
included when explicitly set.

### GPT-5 family — completion token field name

Affected models: any model whose name starts with `gpt-5`.

Behavior: the request payload uses `max_completion_tokens` in place of
`max_tokens`.

### Qwen family — DashScope routing

Affected models: any model with a `qwen` prefix.

Behavior: requests route to the DashScope endpoint
`https://dashscope.aliyuncs.com/compatible-mode/v1`, authenticated via
`DASHSCOPE_API_KEY`. Some Qwen models also fall under the reasoning
family above and receive both treatments.

## Per-model extra request body — `extraBody`

Some backends gate behavior on a request-body field that no
Claude-shaped request carries. The canonical case: Alibaba DashScope
turns the Qwen3.x reasoning chain **on** by default and only
`"enable_thinking": false` in the body turns it off — so a "fast" model
spends its latency budget on a thinking pass nobody asked for.

Add the fields to the model entry in `sudocode.json`:

```jsonc
"models": {
  "qwen3.7-flash": {
    "alias": "qwen3.7-flash",
    "name": "qwen3.7-flash",
    "input": ["text"],
    "providers": {
      "api-key": {
        "provider": "dashscope",
        "model": "qwen3.7-flash",
        "api": "openai-completions"
      }
    },
    "extraBody": { "enable_thinking": false }
  }
}
```

- **Per model, not per process.** The setting hangs off the model entry,
  so one running `scode` can serve a fast model with thinking off and a
  deep model with thinking on, switching between them mid-session
  (`/model`, ACP `session/setModel`). A process-wide flag could not.
- **Values are arbitrary JSON** — bool, number (integer or float),
  string, array, object, `null` — and reach the wire verbatim.
- **Additive only.** A field `scode` computes itself is never
  overwritten: `model`, `messages`, `input`, `system`, `instructions`,
  `stream`, `stream_options`, `tools`, `tool_choice`, `max_tokens`,
  `max_completion_tokens`, `max_output_tokens`, plus any tuning
  parameter the caller explicitly set (`temperature`, `top_p`,
  `reasoning_effort`, …). Everything else is inserted as given. The list
  is `RESERVED_REQUEST_BODY_KEYS` in
  `rust/crates/api/src/types.rs`.
- **Anthropic beta headers.** For `anthropic-messages`, `extraBody.betas`
  is an explicit array of beta names sent in the `anthropic-beta` header,
  replacing the default list. Required OAuth authentication is retained.
  For example, `"betas": ["thinking-binding-controls-2026-08-01"]`
  avoids legacy betas that a strict gateway may reject. Configuring
  `thinking.block_binding` also adds its required binding beta. Beta names
  are validated before sending; `betas` never enters the Messages JSON body.
- **Absent means unchanged.** A model without `extraBody` sends exactly
  the payload it sent before this field existed.
- Applies to the `openai-completions` and `openai-responses` wire
  formats and to `anthropic-messages`. Codex and Gemini clients ignore
  it.

## Per-model token limits — `maxOutputTokens` / `contextWindow`

`scode` reads each model's context window and output-token ceiling from a
active endpoint's catalog. Missing capabilities for known models fall back to
the bundled table. A model with no published limits uses the table's `default`
entry — and when the real provider
ceiling is lower, every request fails:

```
<400> InternalError.Algo.InvalidParameter: Range of max_tokens should be [1, 32768]
```

The bundled GPT-4o and GPT-4o mini entries use the documented 128,000-token
context window and 16,384-token output ceiling
([GPT-4o](https://developers.openai.com/api/docs/models/gpt-4o),
[GPT-4o mini](https://developers.openai.com/api/docs/models/gpt-4o-mini)).
This prevents an undocumented gateway entry from receiving the 64,000-token
fallback and rejecting even a short prompt.

Two optional fields on the model entry override the table:

```jsonc
"qwen-flash": {
  "alias": "qwen-flash",
  "name": "qwen-flash",
  "input": ["text"],
  "providers": {
    "api-key": { "provider": "bailian", "model": "qwen-flash", "api": "openai-completions" }
  },
  "maxOutputTokens": 32768,
  "contextWindow": 1000000,
  "extraBody": { "enable_thinking": false }
}
```

- `maxOutputTokens` becomes the request's `max_tokens` for this model, taken
  as written — the usual heuristic cap (32k for `opus`, 64k otherwise) does
  not clamp it.
- `contextWindow` feeds the context meter, the auto-compaction threshold and
  the local preflight check.
- Both are keyed by the **wire model ID** the entry maps to, so the override
  reaches every code path that asks the capabilities table — main loop,
  subagents, preflight — not just the request builder.
- When absent, the endpoint's published limits apply, with bundled defaults
  for missing fields.

### Subagents and compaction

`agent_spawn` inherits the parent agent's current runtime model when `model`
is omitted, empty, or `inherit`. Pass `model` explicitly to use another model.
`pid_fork` follows the same inheritance rule. A call outside a parent runtime
must supply a model; there is no built-in fallback model for subagents.

Subagent result summaries use the subagent's resolved model. Manual and
automatic compaction reuse the current agent's API client and model route;
they do not select a separate summarization model.

In a co-host deployment, subagents also use the parent's Nexus filesystem for
workspace instructions and their own agent-type memory directory. Their prompt
names the VFS workspace and separately identifies the host directory used by
shell commands. The daemon's shell directory is not a source of workspace
instructions. Standalone CLI subagents use their local project context.

### `reasoning_effort` values

`--effort` (alias of `--reasoning-effort`) accepts `none`, `minimal`, `low`,
`medium`, `high`, `xhigh`, and `max`.
`none` / `minimal` are part of OpenAI's own ladder and are what several
OpenAI-compatible backends accept to switch reasoning off; on DashScope
they are the only accepted values that do (`low` still reasons). The
flag reaches the wire on ACP, REPL, `--print` and explicit `--resume` paths,
including resumed `/compact`. For a backend that wants a body field instead,
use `extraBody`.

Claude uses `low`, `medium`, `high`, `xhigh`, and `max`. Opus/Sonnet 4.6
map a saved `xhigh` preference to `high`; switching back to a model that
supports `xhigh` restores it. Unsupported older models receive no effort field.
Opus 4.8 defaults to `high`; Opus 5.5 defaults to `medium`. Effort is sent
under `output_config.effort`, including when optional thinking is disabled.

Use `/effort` to open the picker, `/effort xhigh` to set a level, or
`/effort auto` to restore the model default. `/model` offers effort selection
after the model; Escape cancels both choices. Named levels persist in
`settings.json` as `effortLevel`. `max` applies only to the current process,
so resume restores the saved preference. A CLI flag overrides the saved level.

### Anthropic thinking and prompt-cache continuity

The model-capability table owns the Anthropic thinking mode. Opus 4.8 uses
`thinking: {"type": "adaptive", "display": "summarized"}` when thinking is
enabled, with reasoning effort under `output_config.effort`. Turning thinking
off omits the thinking configuration. Manual `budget_tokens` are unsupported
on this model. See the [thinking configuration table](https://platform.claude.com/docs/en/build-with-claude/thinking#configuring-thinking).

Opus 5.5
requires adaptive thinking; scode sends `thinking.type: "adaptive"` and maps
the session's reasoning effort to `output_config.effort`, not the OpenAI
top-level `reasoning_effort` field. An unset effort uses the model default
above; it is never derived from a request's output-token cap. Existing
budgeted models retain their model-level `budget_tokens` policy.

For Opus 5.5, `thinking: true` requests readable summaries with
`display: "summarized"`. `thinking: false` requests `display: "omitted"`:
it hides summaries, **not the model's mandatory reasoning or its cost**.
No `disabled` or manual-budget request is sent to this model. See the
[provider's thinking contract](https://platform.claude.com/docs/en/build-with-claude/thinking).

Main turns, tool continuations and cache-safe compaction use the same
session thinking and effort settings. Changing those settings or models can
start a different cache prefix; changing only a summary's output cap must
not silently change them. History preserves each signed thinking block,
including empty text, separate adjacent blocks and split signature deltas,
plus `redacted_thinking` ciphertext. Compaction keeps the preserved tail's
blocks unchanged, and saving/resuming does not strip them.

Tool arguments are journaled as JSON objects. Legacy string records remain
readable; fractions, unsigned 64-bit integers, and Unicode survive restart.
Whitespace normalization inside a tool argument does not count as an external
history edit during compaction. Changes to the durable transcript still fail
the revision check.

Cache acceptance compares actual provider-converted requests and real
per-request `cache_read_input_tokens` / `cache_creation_input_tokens`.
HTTP 200, a stable client-side prefix, or the status-bar percentage alone
does not establish a hit. Existing system/tool snapshots, routing metadata,
breakpoints and the five-minute TTL policy are unchanged.

The Anthropic adapter drains the actual `message_stop` after a logical
`stop_reason` instead of closing the response at a network-packet boundary.
If a gateway never finishes that terminal tail, a one-second absolute grace
deadline preserves the confirmed completion and records usage exactly once.
This is not an unconditional delay; normally the terminal event arrives
immediately. Interrupted content before a logical end and explicit refusals
still fail the turn.

The opt-in thinking-binding diagnostic records `input_transformations` from
both `message_start` and the final `message_delta`, including updates after a
server fallback. It records bounded type, reason and path metadata without
logging provider reasoning or signatures. It does not delete blocks merely
because a different serving model could not read them.

Changing effort still uses the top-level setting and restarts the prompt cache.
Native Claude Code can append effort-only system messages instead. A real
Opus 5.5 control through a private transparent copy of the current Bedrock
bridge rejected that form even with the required beta in both the header and
`anthropic_beta` body array. This client does not claim cache-preserving effort
changes on that route. See the [provider's per-message effort contract](https://platform.claude.com/docs/en/build-with-claude/effort#per-message-effort-beta).

## Adding a model

To add a new model that requires special handling:

1. Identify which families above the model belongs to.
2. Extend the matching detection function in
   `rust/crates/api/src/providers/openai_compat.rs`.
3. Add a PTY regression that checks the provider request and resulting answer.
4. Add an entry to the relevant section above.
