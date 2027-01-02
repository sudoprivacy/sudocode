# Agent Communication Protocol

`scode acp` starts an **Agent Client Protocol (ACP) server**. Editors,
Sudowork, and other frontends act as its clients. The stdio and WebSocket
transports use the same request handler and agent engine.

## TypeScript client and MCP bridge

The [shared TypeScript package](../sdk/typescript/README.md) provides the ACP
connection, direct A2A helpers, a standalone stdio MCP bridge and the Codex
and Claude Code attachments. It can be installed independently of Hydra and uses
the full scode executable. The package guide owns installation, config,
source/checksum receipts and existing-thread handoff limits.

## Transports

```bash
# stdio — for editors, IDE plugins, and CLI orchestrators
scode acp

# WebSocket + embedded Web UI — for browsers and service backends
scode acp serve --port 8080
```

`scode acp serve --port 8080` exposes:

- JSON-RPC over WebSocket at `ws://localhost:8080/ws`
- An interactive Web UI at `http://localhost:8080/`

Both transports share streaming, tool use, elicitation, and permission
prompting.

### Server composition

```mermaid
flowchart TB
    Client["ACP client: editor or Sudowork"] --> Transport
    subgraph Server["One scode ACP server process"]
        Transport["stdio or WebSocket adapter"] --> Handler["Shared ACP request handler"]
        Handler --> Engine["engine-core → SessionEngine"]
    end
```

The adapter calls the handler directly in Rust; there is no additional socket
or server between them. Pipes and WebSockets connect the external client to
this server.

Nexus cohost reuses the same handler over its managed ACP transport
(`SessionMailbox`), inside the Nexus process. This transport uses Nexus A2A
conversation records for protocol messages; those frames are distinct from peer
text delivered to the model. Cohost prepares a hosted engine rather than
launching `scode acp` inside itself. Transport adapters own their shutdown rules:
stdin EOF ends a standalone stdio server process; closing a cohost mailbox ends
that managed session.

The native `scode` terminal UI consumes `engine-core` commands and events
directly. It shares the engine with ACP without sending terminal input through
an ACP client/server round trip.

### Managed hosting

Nexus `ManagedAgentService` supports three placements through the same managed
session endpoint:

| Placement | Start request | ACP connection |
| --- | --- | --- |
| Engine inside `nexusd-cohost` | `managed_agent.start_session_v1` without `spawn_spec` or `local_host` | The shared handler reads the managed session transport directly. |
| Independent scode process | The same method with `spawn_spec.cmd` naming scode and `spawn_spec.args` including `acp` | The service bridges the child's private ACP stdio to the same managed session transport. |
| Native CLI in an existing terminal | `scode managed` submits a one-use `local_host` offer to the same method | The same terminal-owned process completes admission and runs the CLI; a private connection carries ACP prompts, answers and management. |

For the first two placements, the controller uses the returned `session_endpoint` for ACP initialization,
session creation/loading, prompts, notifications and turn cancellation. The
child's stdio belongs to that protocol; it is not a terminal stream. An ACP
frontend connects through its Nexus transport adapter and provides its own UI,
so this placement needs no PTY, terminal forwarding or scrollback replay service.

The development `scode managed` path explicitly requests `session_protocol:
"acp-live/1"`; it refuses a daemon that returns another protocol. The returned
endpoint has no transcript path. The authenticated controller submits ACP
objects through `managed_agent.session_submit_v1` and reads ordered batches
through `managed_agent.session_read_v1`. Both calls name the original managed
session and channel generation. Access requires the admitted controller identity,
owner and zone. Thread and process hosts share the same transport implementation.
These live calls go to the daemon that admitted the attachment. Its buffer is
not replicated; reconnecting to another daemon or restarting the admitting
daemon requires explicit session recovery, not transparent delivery replay.

For a native terminal session, concatenate `agent_message_chunk` text in
delivery order. The terminal receives each engine delta directly. The ACP
observer gets the first delta of a burst immediately. The reader combines up
to four consecutive plain text deltas, stopping at 4 KiB or 110 ms from the
first buffered delta. A larger individual delta passes through intact.
Later deltas cannot extend the deadline. An intervening event
flushes the text first, including a tool call, a question, a cancellation or
the end of a turn. Text with evidence metadata keeps its original boundaries.
Replay sequence numbers identify delivered frames, not model tokens.

Live delivery retains at most 1,024 frames and 8 MiB per attachment. Read after
the last observed sequence to reconnect within that window. `accepted_sequence`
means transport admission, not engine execution or success; never automatically
resubmit a prompt after an uncertain result. `resync_required` means the cursor
fell outside retention and no complete replay is available. Content/state
restoration uses the separate snapshot described below. Retired delivery buffers
remain readable for up to 60 seconds, with an eight-channel service
limit, so the last response can outlive host registry removal. This does not
attest process exit. Callers omitting protocol selection retain `acp-mailbox/1`.

#### Recovering a surviving engine

`initialize` advertises `_meta.sudocode.sessionRecovery.version = 1` when the
shared handler supports `_sudocode/session/recover`. After a replay gap, explicitly
start live delivery after the returned `latest_sequence`, retain the confirmed
`accepted_sequence` for subsequent submissions, and request:

```json
{"method":"_sudocode/session/recover","params":{"sessionId":"<ACP control address>"}}
```

The response has `display: "separate_snapshot"`, `livePrefixAvailable: false`
and `inputReplay: "never"`. Show the persisted conversation in a separate history
section from live events received after the cut. Historical streaming fragments
and the uncommitted prefix of an active response are not reconstructed. The
first page also returns current engine input/runtime state and republishes its
unanswered permissions/questions with fresh client RPC IDs. The original
terminal interaction and engine request remain the same; the first valid answer
still wins. A replaced RPC cannot answer a later question.

`history` contains `sessionId`, `format: "sudocode-conversation-jsonl/1"`,
`revision`, byte `offset`, `nextOffset`, `totalBytes` and UTF-8 `text`. Concatenate
pages before parsing JSONL: a page can split a record but never a UTF-8 character.
Request subsequent pages with the same control `sessionId`, `offset: nextOffset`
and `revision`. Each text page is at most 128 KiB. A changed conversation or native
clear/resume/fork invalidates the revision; discard partial history and restart
at offset zero. Subsequent pages do not reissue approvals. History is read on
demand from the existing store, with no additional per-token history cache.

This operation requires the original engine to be alive. If the admitting daemon
or process is gone, use explicit session load in a new host; pending in-memory
approvals and uncertain input execution cannot be reconstructed as successful
delivery. Never automatically replay those inputs.

Keep process and conversation identities separate:

- The managed response's `session_id` is the handle for
  `managed_agent.get_session_v1` and `managed_agent.cancel_v1`.
  `os_pid`, when supplied, identifies the actual child process.
- ACP `sessionId` addresses the engine session for control. In a native managed
  host this address stays stable across clear/resume/fork; use the current
  `durableSessionId` from status to identify the persisted conversation. Cancel a turn with the
  `session/cancel` notification; this leaves the process available for further
  requests. Ending the managed session closes its control transport and retires
  the management handle. A daemon-owned subprocess is killed and reaped; a
  terminal-owned host performs cooperative cleanup. Retain the current durable
  conversation ID separately for recovery in a later host.
- Independent scode recovery supplies the saved conversation ID in
  `start_session_v1.resume_session_id`, then sends ACP `session/load` with that
  exact ID and its available session store. The service binds the transcript
  only after the correlated load succeeds. A fresh start instead uses
  `session/new`; a failed load never silently creates a new conversation.
  Loading restores model context without replaying earlier chat updates.

`spawn_spec.env` replaces the child's environment. The caller supplies its
required executable search path, home, scode configuration root and provider
configuration; it must not assume the daemon's environment is inherited.
This placement retains standalone scode's host filesystem and provider setup;
it does not implicitly adopt the cohost's kernel filesystem or model mount.

#### Native terminal control

`scode managed --controller-agent-name <agent-name> -- [native options]` keeps
native terminal I/O local while ACP clients can interact with the same engine.
Its `initialize` response advertises
`_meta.sudocode.nativeTerminalControl = { "version": 1, "inputOwner": "shared", "answers": "firstValid" }`.
Use `session/list` to discover the existing session. `session/prompt` queues a
turn; `_sudocode/session/input` uses the same engine-owned queue for steering,
explicit queueing, recall and flush. Terminal key editing and rendering stay
local. Neither frontend owns another copy of the conversation or scheduler.

Both frontends may answer a permission or question. The first valid answer for
the engine's request ID wins. The terminal dismisses only the matching field;
ACP sends the optional, currently unstable `$/cancel_request` notification
with the original JSON-RPC request ID to dismiss
the other client's prompt. Clients that ignore this optional notification may
keep showing a stale dialog, but its late reply cannot answer another request.
A failed or malformed ACP response leaves the terminal's prompt available.
An ACP client that initializes while the terminal already awaits an answer
receives that unresolved question or permission request. This synchronizes the
current interaction only; it does not replay completed turns or terminal history.

Status, cancellation and close use the existing handlers. Session creation,
loading and configuration changes remain terminal operations in this placement;
regular `scode acp` serves those operations for an external frontend.
Native `/model` and `/effort` changes made during a turn apply after that turn,
before queued terminal or ACP inputs start. An open picker retains that boundary
until it closes. ACP configuration changes are refused in this placement, so the
terminal and external client cannot race to apply different settings.

The control `sessionId` remains valid across native clear/resume/fork commands.
The current transcript is reported separately as `durableSessionId` in
`_sudocode/session/status` and `durable_session_id` in the managed-service snapshot.
Use that current durable ID with native `--resume` in a later host. The logical
managed instance ID is neither this transcript ID nor a daemon-attested OS PID;
the invoking shell owns the OS process and observes its actual exit. Managed
admission and native execution share that one scode process; there is no resident
launcher or terminal relay. Terminal bytes never travel through ACP. Management
EOF requests normal CLI shutdown and terminal restoration; it is not proof of
OS exit and cannot forcibly kill a suspended or deadlocked host. This placement
provides no terminal attach or history replay service.

ACP output retains its message order under backpressure. Management state and
the current durable transcript ID are bounded projections of the engine: when
the writer falls behind, their latest values replace unsent intermediate values.
The initial ready receipt always precedes later state and ACP output. A full ACP
output queue alone does not terminate the native CLI.

## Use cases

- **Editor plugins (Zed, VS Code, JetBrains)** speak ACP over stdio.
- **Web apps and dashboards** connect to the WebSocket endpoint or point
  a browser at `/` to use the embedded UI.
- **Automation pipelines and microservices** run `scode acp serve` as a
  long-lived process behind a load balancer.
- **Sub-agents and orchestrators** fan out work to multiple `scode`
  instances over the wire.

## Binding

For local-only use, bind to `127.0.0.1`. For team access, expose the port
behind your own auth proxy.

## Sessions

One `scode acp` process serves **many sessions**. Requests are ordered per
session and independent across sessions:

- Legacy requests on the **same** session (`session/prompt`, `session/setModel`,
  `session/setPermissionMode`, `session/close`) run strictly one at a time,
  in arrival order. Two prompts sent to one session never interleave.
  If the preceding turn's completion delivery scan is the only outstanding
  control, a management request such as `/compact` waits for that scan to
  finish before checking whether the session is idle. The command runs at
  most once. The engine can still process status requests and cancellation
  during this wait.
- Requests on **different** sessions run concurrently. In particular, a
  session that is waiting on the user — a pending `session/request_permission`
  or `_scode/ask_user_question` — does not hold up `session/new` or prompts
  on any other session.
- Within one model turn, independent tools and their notifications continue
  while a question or permission request awaits its reply. Those interactions
  share one input queue; they do not serialize independent tool execution.
- `session/cancel` is never queued; it reaches a session mid-turn.
- Model turns resolve paths within their session's workspace scope, including
  on hook workers, so sessions in different directories can run concurrently.
  Setup and legacy slash operations that use the process working directory
  acquire a directory lease while they run.

Managed cohost activity comes from the shared engine event stream, including
direct A2A calls and management turns. Nexus reports `ready` when no foreground
operation is in flight, `busy` while one is executing, and `awaiting_input` with
reason `permission` or `question` while a prompt owns input. Waiting for input
does not imply that independent tools have stopped. Likewise, `ready` does not
imply that the session's background tasks have finished; their shared task
registry owns that lifecycle. These states follow operation and prompt events,
not output silence or spinner timing.

### Session-owned input delivery

Hosts check `initialize.result._meta.sudocode.inputDelivery.version == 1`
before using `_sudocode/session/input`. This extension shares the CLI's input
coordinator in `engine-core`; hosts forward intent and project state instead
of maintaining another turn scheduler. Unsupported agents keep the ordinary
`session/prompt` path.

Every request includes `sessionId` and an `action`:

| Action | Behavior |
| --- | --- |
| `submit` | Supply a unique `clientId`, ACP text/image `content`, and `delivery: "steer"` or `"queue"`. Optional `display` is the queue preview; optional `draft` is opaque editor metadata returned on recall. |
| `flush` | Make pending input eligible at the next safe model boundary without cancelling the current tool. |
| `flush_or_cancel` | Flush pending follow-up input; if there is none, cancel the active turn, including while its initial prompt awaits durable admission. |
| `recall` | Return all still-queued human inputs in FIFO order, including content and draft metadata. Peer and task notifications remain queued. |
| `snapshot` | Return the current queue projection without starting a turn. |

`steer` allows delivery at the next model boundary within the active turn.
`queue` waits for the current turn to end. These actions do not interrupt a
running tool to inject text. Idle input starts a new turn automatically.
Background and sub-agent notifications on this path follow the `steer` rule:
one that arrives while a turn is running is delivered at that turn's next
model boundary, and otherwise it is queued and starts the next turn, as in
the CLI. Journaled completions (`taskCompletions`, `subagentCompletions`,
below) still deliver only after the parent turn commits.
Cancellation through `session/cancel` always remains available and pauses
unapplied input; an explicit human steer or flush resumes delivery. Delivery
does not add a mandatory instruction to abandon the model's existing work.

Replies carry `state`, with a monotonic `revision`, nullable `activeTurnId`,
`running`, `paused`, and `pending`. Each pending item has an engine-assigned
`id`, `clientId`, `display`, `source` (`human`, `peer`, `background`, or
`subagent`), and delivery intent. Submission replies also carry `id`; recall
replies carry `recalled`; flush replies carry `cancelled`.

A session scopes `clientId` to the input source. Wire submissions always
use `human`. Reusing a peer's ID in a human request cannot recall or retire
the peer input. Hosts correlate updates by session, source and client ID.
A retry of the same source and ID returns its original admission while the
session lives, unless that admission was recalled or returned.

`_sudocode/session/input_update` notifications contain `sessionId` and `update`:

- `state` publishes the revisioned projection. Ignore older snapshots, including
  those in delayed request replies.
- `committed` identifies the input whose content entered conversation history.
  Admission alone is not consumption; hosts add user transcript bubbles here.
- `turn_complete` carries the turn ID, stop reason, usage and cumulative usage.
- `error` reports a failed automatic turn.

Normal ACP streaming, permission and question interactions still apply,
including turns started by background completion or peer input. Active native
turns reject destructive lifecycle changes such as session reload or model
switching while leaving queue controls and cancellation responsive. Legacy
clients receive no input-delivery notifications until they use this extension.
The subscription belongs to that connection and ends when it disconnects;
ordinary `session/prompt` requests and native terminal input do not opt it in.
Snapshots whose projected contents have not changed are omitted from the wire;
revisions can therefore skip values. Request replies still return the current
revision, and committed-input and turn-end notifications remain distinct events.

Pending drafts and request deduplication live in session memory. A snapshot can
restore a host's view while the engine survives; it is not recovery after engine
exit. On connection loss or an unknown admission outcome, inspect current state
before retrying. Clear request correlation and revision state when the upstream
session is replaced so replies from the old session cannot restore stale input.

The wire types live in `engine-acp/src/input_control.rs`; scheduling and ownership
live in `engine-core/src/session_inputs.rs` and `input_queue.rs`. Acceptance runs
through `cargo test -p rusty-sudocode-cli --test pty_host_input_queue`; setting
`SCODE_TEST_BACKEND=live` exercises the same workflows with the configured model.

### Human takeover of tools

Hosts check `initialize.result._meta.sudocode.toolPause.version == 1` before
offering takeover. Both transports expose the same session extension:

1. Send `_sudocode/session/pause_tools` with `{ "sessionId": "..." }`.
   Admission closes immediately, the current turn is cancelled, and all owned
   background agents and shells receive cancellation. The response is
   `{ "pauseEpoch": 1, "isQuiescent": true }` only after the main turn, child
   producers and actual tool workers have drained. Cancelling a tool's caller
   does not release its worker's operation lease.
2. While the user owns control, new prompts and tools are refused. Reloading the
   live session cannot replace its fence. Prompts queued before the takeover are
   also refused after control changes. A repeated pause retains the same epoch.
3. Send `_sudocode/session/resume_tools` with the same `sessionId` and
   `pauseEpoch`. A stale epoch or unfinished work is refused. The response is
   `{}`. Returning control permits a new turn; it does not restart cancelled work.
4. The host starts a new turn that observes the user's changes before taking
   further action. For browser takeover, retain the same browser/profile/tab and
   use the browser service's own lease to fence browser-side operations.

Pause has a 30-second response budget. A timeout preserves the fence and must
remain a visible stopping state; it never acknowledges human control. The host
can repeat the pause request once slow operations have ended. Closing a session
remains available. This contract covers work owned by this agent session;
external processes and independently connected clients need their own control
lease.

The native terminal regression runs in CI on all three platforms:

```bash
cd rust
cargo test -p rusty-sudocode-cli --test pty_tool_pause -- --nocapture
```

With a configured provider account, the foreground shell journey also runs
against the real model in the same native PTY:

```bash
SCODE_TEST_BACKEND=live SCODE_LIVE_MODEL=your-configured-model \
cargo test -p rusty-sudocode-cli --test pty_tool_pause \
  host_takeover_stops_a_foreground_shell_before_human_edit -- --nocapture
```

The real model journey starts main and background child shells, pauses them,
checks their file writes stop, rejects stale return, and reads a human edit in a
new turn. It requires explicit real API credentials and an empty evidence path:

```bash
SCODE_TOOL_PAUSE_LIVE=1 SCODE_TEST_BIN=/absolute/path/to/scode \
OPENAI_API_KEY=... OPENAI_BASE_URL=https://your-provider.example/v1 \
SCODE_LIVE_MODEL=your-model \
python crates/rusty-sudocode-cli/tests/live/tool_pause.py --evidence /tmp/pause-evidence
```

### Question descriptions and plan approval

`_scode/ask_user_question` keeps `description` as a string and supplies optional
`descriptionFormat` (`"plain"` or `"markdown"`) when a description is present.
Clients can render model questions and plan reviews as Markdown while keeping
configuration and permission text literal. The engine resolves question defaults
before sending this request; clients consume each field's `allowCustomInput`.
The model input contract and terminal behavior are described in
[interactive question behavior](usage.md#interactive-repl).

Plan approval runs through this same question exchange even when the engine
has no terminal. Selecting “Clear context & execute” continues inside the
engine's current turn after clearing exploration history; the client does not
need to submit a replacement prompt. No answer does not approve execution.

### Cancelling a foreground shell tool

Cancelling a turn terminates the running Bash command's process group, including
its descendants. A Bash tool timeout performs the same cleanup and returns a
timeout result to the model. The model can then finish its reply. Unix uses a
process group; Windows uses a Job Object. The session remains available for the
next prompt after cancellation or timeout.

The live PTY regression in
[`pty_bash_process_tree.rs`](../rust/crates/rusty-sudocode-cli/tests/pty_bash_process_tree.rs)
waits for a real grandchild's file marker, cancels or times out its shell, checks
that the grandchild exits, and asks the next turn to copy the marker's token into
a new file. With Node.js and [proxy credentials](authentication.md) configured:

```bash
cd rust
SCODE_TEST_BACKEND=live SCODE_LIVE_MODEL=claude-sonnet-4-6 \
  cargo test -p rusty-sudocode-cli --test pty_bash_process_tree -- --test-threads=1 --nocapture
```

The `Live Bash process tree` CI job runs this workflow on Linux and Windows for
main pushes and manual workflow runs, using `SUDOROUTER_CI_API_KEY`.

Incoming peer `user_message_chunk` notifications carry
`_meta.sudocode.a2a` with `from`, `kind`, `verified`, and the optional
sender-supplied `summary`. `verified` is true only when the session's mailbox
authenticates every writer: a node session's certificate-only mTLS connection,
or a co-host whose daemon arms the stamping hook. A same-machine pair root does
not, so its `from` is self-reported. The model input marks verified senders
with `verified="true"` on the `<mailbox-message>` block; a sender cannot set it. The full summary also accompanies the body in the persisted model
input. Clients can use this metadata for their own message presentation.

When the engine owns peer delivery, it uses `peer:<deliveryId>` as the
input's client ID. The mailbox supplies the same record identity described
below. Treat it as opaque. Queue updates wake the adapter to check the
engine's receipt for that source, client ID and admission ID. Only a matching
durable input callback permits retirement. A rejected prompt can resume with
the original admission.

On a cold load of the same session the engine can confirm an already stored
peer input from its own transcript. It checks the mailbox identity, session,
origin and complete text before acknowledging, without calling the model again.
A fork or fresh session cannot borrow the parent's receipt. Missing history
can cause redelivery. A recovery notification can repeat and does not imply
that the agent replied or completed a task.

### Client-owned peer input (`clientCapabilities._meta.sudocode.peerInput`)

A durable client declares `clientCapabilities._meta.sudocode.peerInput =
{ "version": 2 }` and requires version 2 in the initialize response. scode
sends `_sudocode/session/peer_message` as a **request**, containing `sessionId`,
`deliveryId`, `text`, `body` and `sudocode.a2a` (`from`, `kind`, `verified`,
optional `summary` and `sendId`). For envelopes with a logical send ID,
`deliveryId` remains the SHA-256 of the complete envelope. Legacy envelopes
without a send ID also bind the transcript path and actual committed stream
position (or absolute JSONL byte position). These positions come from the reader,
never sender-supplied fields. Replaying a record after a lost ACK or restart
retains its ID, while two identical legacy records at different positions have
different IDs. Ambiguous framing or non-advancing positions refuse consumption.

The client must durably store the original message before returning
`{ "accepted": true, "sessionId": "…", "deliveryId": "…" }`. Only that exact
matching response advances the mailbox cursor. Timeout, disconnect, refusal or
an invalid response leaves the original envelope unread for receiver retry.
The ten-second request timeout bounds each handoff; it does not expire the
message. A receipt means custody transfer, not a completed model turn.

A client that cannot store the message refuses the request, so the server
retains it.
No scode model turn runs for client-owned peer input. Sender policy remains in
force, and the envelope is peer data rather than user authority.

Version 1 remains available to notification-only clients: its cursor advances
when the notification is written to the transport, with no durable downstream
acceptance guarantee. Hosted sessions do not offer client-owned peer input.

Version 3 uses the same exclusive Agent receiver as native delivery. The
client declares `{"version":3,"ackEncoding":"scode-ack-v2"}` in
`clientCapabilities._meta.sudocode.peerInput`. Both parties must confirm
the same encoding during initialization. Earlier v3 implementations bound
only the rendered body and range within a binding. Current frame tokens also
cover the ordered delivery IDs. A missing or incompatible encoding stops the
attachment before any session is opened or resumed. The
selected session receives `_sudocode/session/peer_unread` on acquisition
and whenever the count or a first unread frame changes. A standby process
cannot offer mail until it acquires the seat. The selected client calls
`_sudocode/session/peer_offer` to commit
acknowledged tokens and read the next offer. A whole frame may carry an
`ackToken` and a `body` span for host receipt handling. The span gives the
start byte in decoded UTF-8 text and the SHA-256 of the original frame body.
The existing `bytes` gives its length. Automatic delivery passes only the
verified bodies and host provenance into native input. The explicit inbox
keeps the renderer's instructions and uses the same commit path. scode renders the offer
within the request's `maxBytes` of JSON-encoded text (echoed as
`peerInput.textBytes: "json"`), with each conversation's
unread frames in windows cut on character boundaries and a token bound to each
frame's exact content. A frame stays unread until its token comes back, and a
large frame is read in further windows. The SDK's Codex and Claude Code bridges
require this v3 contract. A bounded inventory can
name the first omitted peer in `nextConversation`. The next automatic
inspection can prefer that peer with `firstConversation`. Both fields are
optional. They leave sender selection, frame order within each conversation
and the commit rules unchanged.
[Peer reception](design/peer-mailbox-delivery.md#scode-peerinput-version-3)
is the contract.

### Direct A2A requests

Hosts check `initialize.result._meta.sudocode.directA2a.version == 1`. Two
session requests run the session's own A2A tools for the client, without a
model turn. `directA2a.errorOutcomes == 1` means every failure carries a typed
outcome, described below.

- `_sudocode/a2a/send` with `{ "sessionId", "to", "message", "summary" }`
  runs the `send` tool. Use named parameters. Supply nonempty text in
  `message` and a nonblank preview in `summary`, including for broadcasts.
  Omit `delivery` or pass the string `steer` or `queue`. An explicit null is
  invalid. The session binds the sender.
  A sender override, structured message, positional array or unknown field
  produces an invalid-parameters error before tool submission. Embedded
  JSON text has no control semantics. Use `session/prompt` to drive a
  model and the owning session's controls to cancel work.
- `_sudocode/a2a/agent_list` takes only the routing `sessionId` and optional
  protocol `_meta`. It runs `agent_list({})`. Both spellings of the former
  activity filter are rejected before submission. Filter the returned rows
  locally. A successful result contains only `agents`. Each row has a unique
  routable `name`, an optional `description` and a boolean `active`. Listing
  never polls attention or consumes pending send outcomes. The field limit
  applies to the directory in `content`. Preserve the response's separate
  `_meta.sudocode.directA2a.audit` across reconnects and tool adapters.
  [Queued outcomes](usage.md) travel with a subsequent send result.

The capability `directA2a.addressing == 2` identifies the compact directory
and the explicit peer selector together. The method family and audit hashes
remain version 1. An absent addressing field makes no promise about row
shape or peer selection. Neither `peerInput` nor `nodeBinding` identifies
this contract.

For ordinary messages, copy the directory name into `to`. A controller
authorized to contact only a particular peer must require addressing 2
and use `"to": "peer:alice"` for the exact registered name `alice`.
Check the actor and recipient against the controller's own authorization.
A task ID may also occur in the directory. A row and its `active` bit
cannot prove peer identity. Without the capability, refuse this operation
before submitting it. Never retry with the prefix removed.

The executor checks the sender's peer index after hooks and permission
handling. An offline peer can receive. A missing entry, self, wildcard or
nested selector fails. This route never uses a task mailbox, even if a task
appears while approval is pending. The prefix stays in the audited input
and is absent from the envelope, index and conversation ID. Hooks can
rewrite ordinary text. They cannot add, remove or redirect an explicit
peer requirement. A controller requiring unchanged content must still
compare requested and effective input hashes. The index check selects a
mailbox by name. It cannot establish enrollment, prevent a later identity
transfer, or prove delivery. A tool error after submission keeps the
ordinary uncertain-outcome rules.

An owned client can request a Node binding when the host advertises
`directA2a.nodeBinding == 1` and `hostAudit == 1`. On `session/new` or
`session/load`, set `_meta.sudocode.nodeBinding` to `{"version":1}`.
The host checks the actual executor's authenticated mailbox and reads the
actor's own conversation index. It returns the SID even if the check fails.
The response at the same metadata key carries `version`, `sessionId` and
either `binding: {actor, namespaceRoot}` or `error`. Require an exact SID,
the expected actor and the empty Node root. An absent or failed proof on a
capable host blocks admission. An older host still requires its original
successful audited list. A later discovery error leaves a verified binding
intact. Every audited call must still match the bound identity.

Both answer `{ "content": "...", "isError": false }` with the tool's own result,
verbatim. They pass the same gates a model's call does: hooks, the session's
permission mode (a prompt arrives as `session/request_permission`, and a denial
comes back as `isError: true`) and `--allowedTools`. Nothing is written to the
conversation, so the model never sees the call.

A direct request never waits: if the session is in a turn or another request,
or its tools are paused, it is refused before anything runs. `isError: true`
reports a failed call; it does not prove that nothing was delivered, so do not
retry it blindly.

`directA2a.errorOutcomes == 1` adds a typed refusal contract. Only an error with
code `-32602` and `error.data.sudocode.directA2a` containing
`{ "version": 1, "outcome": "not_submitted" }` attests that the host rejected
the request before tool execution. This includes an unknown session, invalid
params, paused tools, a busy session and a session control change. The reason
is carried in `error.data.detail`. A call that arrives while the session is
rebinding its interaction journal, for example right after
`session/setPermissionMode` returned, is not refused: it waits for that binding
and then runs. A call cancelled during that wait never runs and is answered
`not_submitted`. After
admission, driver or response failures use `-32603` with top-level
`error.data.outcome: "unknown"` and matching versioned phase metadata. A
cancelled call never returns a partial tool result as if final. Generic
JSON-RPC errors without the advertised contract, opaque
`isError` results, timeout and disconnect do not prove that no append occurred.
Keep the original request for reconciliation; do not retry or fall back to a
prompt automatically.

`directA2a.hostAudit == 1` adds
`result._meta.sudocode.directA2a.audit`: version, unique `commandId`, native
`sessionId`, actual executor mailbox `actor` and `namespaceRoot`, tool,
`requestedInputSha256`, optional `effectiveInputSha256` and `resultSha256`.
The first hash binds the requested fields before hooks; the effective hash is
present only after the real executor has validated the rewritten invocation.
The result hash binds content and `isError` before adding metadata. The host checks the
effective call after hooks against its actual mailbox and unique command ID;
hooks cannot insert a sender override or structured control message, change
tools or dispatch a shadowing MCP tool. A plain text rewrite still uses the
ordinary scheduler, hooks, policy and real executor.

Audit metadata is returned on this connection, separate from model history; it
is not a durable journal or a delivery receipt. An empty namespace root denotes
the daemon's logical namespace, not proof of a healthy connection or verified
remote identity. The receiving node's authenticated envelope is the independent
identity evidence. Hosts retaining an audit must save the native result and
its call ID themselves, without putting a fabricated model tool call into the
transcript. `hostAudit:1` is specifically metadata on a returned tool result,
including an opaque `isError` result. A driver exception, cancellation without
a result, or transport loss may have no audit receipt; `-32603` still means
Unknown and does not promise command/actor correlation. There is no all-command
provenance claim. Inspect the real node envelope to reconcile an uncertain
append.

Hash encoding is independent of JSON property order and has no Unicode
normalization. `frame(x)` means an unsigned 64-bit big-endian byte length,
followed by UTF-8 bytes. Digests are SHA-256, lowercase hexadecimal:

```text
input:  ASCII("sudocode.direct-a2a.input.v1") || NUL || frame(tool)
        || u64be(number of fields)
        || for each ASCII field name in sorted order:
             frame(name) || type || value
        string: type=1, value=frame(text)
        false:  type=2, no value bytes
        true:   type=3, no value bytes
result: ASCII("sudocode.direct-a2a.result.v1") || NUL
        || one byte (isError ? 1 : 0) || frame(content)
```

The native input for a list has zero fields. A send uses `to`, `message`,
`summary` and optional `delivery`. The hash excludes audit metadata and the
RPC `sessionId`. The native session and actor remain separate
audit fields. The public schemas bound the field count and types. A hook's
effective hash does not disclose its body; the real envelope is needed to
verify the final recipient and text.

Direct calls share the session's operation registry, including the lease held
by an actual blocking Node worker. Cancelling the scheduler does not stop that
worker immediately. `pause_tools` acknowledges quiescence only after the worker
has drained; a timeout keeps the fence. An accepted append can still become
visible at the node after the caller loses its ACP reply.

The normal stdio tests check typed refusals, hook rewriting, mailbox binding
and absence from model history. `e2e/nexus-a2a/run.sh` also runs
`acp_direct_fences::live_direct_a2a_*` against its isolated real TLS daemon:
opaque TCP traffic is held while pause cancels a request, and a post-execution
hook withholds a reply while the node already holds the message. Their model
endpoint refuses every inference request and must record zero calls. This is
not a cross-host idle wake or production deployment acceptance.

### Runtime status (extension v1)

`initialize.result._meta.sudocode.runtimeStatus.version = 1`
advertises `_sudocode/session/status`. Send `{ "sessionId": "..." }` for a
session on this ACP connection. The response contains:

```json
{
  "foreground": { "state": "awaiting_input", "waiting_for": "question" },
  "background": {
    "terminals": 0,
    "agents": 0,
    "execution_unconfirmed": 0,
    "tool_operations": 1
  }
}
```

Foreground states are `idle`, `running`, and `awaiting_input`. `waiting_for` is
present only for `awaiting_input`, with `permission` or `question`. The snapshot
comes from the engine's lifecycle events. It remains queryable during a model
request, direct tool call, or unanswered input request and starts no model turn.
Cancellation releases input ownership immediately; foreground work may remain
`running` while the cancelled turn or its tools finish stopping.
Background counts come from the session task registry without copying outputs
or changing task subscriptions. Terminal and Agent counts include only
background-marked running/stopping tasks. `execution_unconfirmed` counts those
background records separately; `tool_operations` counts actual worker leases,
including workers whose caller has already been cancelled.

This describes the selected engine, not a global online/offline decision.
Several engines may share a SID. The runtime host must retain its instance
identity and authorization when routing this request. A missing session is an
error. Disconnects or unsupported hosts do not establish that an Agent is
offline. Counts and foreground state are observations of independently moving
work, not a grant of human control; use the pause/fence protocol for takeover.

A peer is active when its zone reports at least one fresh registration.
A subagent task needs a live message endpoint. A saved task with no endpoint
cannot receive. An offline peer can still receive durable mail. A failed
presence lookup makes discovery fail without returning false activity bits.
The Node client calls `runtime_directory.presence_v2` in its authenticated
zone. The client allows five seconds for the round trip, including the
node's three-second fan-out. An incomplete response fails discovery. In a
complete response, a missing peer is offline and an explicit `unknown`
means the registration expired without proof of exit. Both remain addressable
with `active: false`. The navigator marks the latter as unknown. Other
addresses and their observed activity remain available.
Use matching node and client versions. Discovery never retries an older
protocol or changes the mailbox selected for sending. Hosts with only a
filesystem mailbox have no observed online peers.

A selected Nexus node answers presence from its registry and its zone's
peers, through its existing authenticated client. Standalone hosts answer it
from a process-owned local directory whose private entries contain routing
and read-only connection material only; native ownership release retires a
crashed process's route. Cohosted engines use their managed registry
instance. The facts behind `_sudocode/session/status` stay with the session
that owns them.

### Closing a peer session

When the last session for an agent closes, the server stops and joins that
agent's real receiver worker before replying to `session/close`. Closing one
of several sessions keeps the shared receiver running. A replacement receiver
waits for a retiring worker rather than treating its stop signal as completed
cleanup. The join includes the worker's lock-release attempts; a failed remote
unlock can still require backend TTL recovery. This changes no lease, cursor,
delivery acknowledgement or retry policy.

### Turn-scoped managed MCP

A trusted controller opts in during `initialize` with
`clientCapabilities._meta.sudocode.managedMcp = {"version":1}`. Check for
the identical object in `result._meta.sudocode.managedMcp` before sending
configuration. Only ordinary ACP sessions can negotiate this extension.
Legacy `session/new.mcpServers` and `session/load.mcpServers` retain their
session lifetime. Keep both arrays empty for managed services.

For one foreground `session/prompt`, send this metadata alongside the normal
session ID and content.

```json
{
  "_meta": {
    "traceId": "run-a:1",
    "sudocode": {
      "managedMcp": {
        "runId": "run-a",
        "promptSeq": 1,
        "traceId": "run-a:1",
        "servers": [{"id": "svc-1", "revision": 3, "alias": "orders"}]
      }
    }
  }
}
```

A missing, empty or invalid list grants no managed tools. Trace IDs must
match. Revisions and prompt sequences are positive integers. Use at most five
distinct IDs, each with a unique ASCII alias of up to 32 letters, digits,
underscores and hyphens. Reserve double underscores for name separators.
Management commands, subagents, automatic continuations and restored sessions
inherit no managed catalog. Each subsequent user prompt needs a fresh binding.

* **Probe** with `_sudocode/mcp/probe` (controller → agent). Send the target
  object below as params. The response has `status` (`connected` or `failed`),
  `tools` (name and description only) and an optional `errorCode`. An empty
  directory is distinct from a failed handshake. Probe performs discovery
  without opening a chat session or making a model or business-tool request.
* **Resolve** with `_sudocode/mcp/resolve` (agent → controller). For each server
  the agent sends `{sessionId,runId,promptSeq,traceId,serverId,revision}` to
  the connection that submitted the prompt. Recheck the binding, identity,
  revision and policy before returning the current target.
* **Authorize** with `_sudocode/mcp/authorize` (agent → controller). The
  resolve fields are joined by `toolCallId`, `toolName`, `connectionId`,
  `policyRevision` and `argsDigest`. The digest is lowercase SHA-256 hex over
  compact UTF-8 serde_json with recursively sorted object keys. Atomically
  check and consume the invocation identity, returning `{"allowed":true}` or
  `{"allowed":false}`. A disabled or removed service can return
  `{"allowed":false,"errorCode":"disabled"}`. No human permission request is
  made. Missing, late,
  disconnected or negative replies cannot trigger a send.

Target example with no credentials. Use `http` for Streamable HTTP and `sse`
for legacy HTTP+SSE. The endpoint scheme and target network are checked
separately. A private endpoint may use plaintext HTTP, which exposes headers
and business data to observers on the network. Prefer trusted HTTPS.

```json
{
  "transport": "http",
  "endpoint": "https://orders.example/mcp",
  "headers": {},
  "policy": {
    "revision": "policy-7",
    "allowedCidrs": ["10.50.0.0/16"],
    "pathPrefixes": ["/mcp"],
    "private": true
  }
}
```

The agent starts discovery concurrently with the first model request. The
process admits three concurrent discoveries. Each has a ten-second deadline
and a five-page, 100-tool, 1 MiB directory limit. The model can call
`WaitForMcpServers({})` to wait up to five seconds for the next request's
catalog. Each request pins its definitions and dispatch map. The model sees
`mcp__orders__lookup` for the original tool `lookup`. Dotted names, long names
and names starting with the reserved `z_` use a stable `z_` digest suffix,
with the original name retained for display, authorization and execution.
Generic MCP wrappers, resource readers and prompt readers cannot access
managed connections. As with session-supplied servers, the static
`--allowedTools` list governs ordinary tools independently of these dynamic
names. Explicit local deny and ask rules on either the original qualified
name or its model alias block automatic execution. The dynamic catalog uses
the remaining slots in a 128-tool request after built-ins and the wait tool.
An empty argument object and JSON null both denote a call with no arguments.

Business requests use an exclusive SSE session or an HTTP request bound to
the discovered session. A grant expires with its invocation. The response
deadline is 30 seconds and the model text limit is 64 KiB. A closed SSE
response stream blocks a new send. Probes and turns release their SSE readers
on drop. A lost response, a JSON-RPC internal error or a contradictory reply
produces `outcome_unknown`, disables the server for the remainder of the
turn and never causes a replay. Reconcile externally before retrying.

In `session/update`, use the standard `toolCallId` and
`update._meta.sudocode.managedMcp`. The latter carries `serverId`, `revision`,
`toolName`, `parameters` (declared names only), `status` (one of `running`,
`success`, `failed`, `blocked`, `unknown`), and optional `errorCode` and
`resultBytes`. Managed updates omit `rawInput`, `rawOutput` and `content`.
Protect the controller connection, provider requests and stored conversation
history. Tool definitions and results may contain business information even
when the displayed events contain only summaries. The provider tracer stops
recording HTTP bodies and response archives when this catalog is attached,
including when debug request bodies were explicitly enabled. A restored
transcript containing qualified MCP calls also disables body capture because
the transcript alone cannot establish the original service's trust boundary.
The restriction follows the transcript through compaction and cold resume.
Restricted requests omit HTTP debug payloads and error chains. Provider errors
become a fixed message before engine and ACP delivery, including retry notices.
Short non-secret header values are matched at token boundaries so an ordinary
region code does not erase parts of a tool name or structured result.

### Per-prompt knowledge and citation receipts

A managed host may additionally offer `knowledgeContext` and
`managedMcpEvidence` under `clientCapabilities._meta.sudocode`, each with
`{"version":1}`. Require the corresponding response capabilities before
using them. Without an offer, managed tools keep their existing behavior.

Send `session/prompt._meta.sudocode.knowledgeContext` with `runId`,
`promptSeq`, `traceId`, `state`, `mode` and `rules`. A mounted context
uses the alias of the managed `site:knowledge` server. A blocked context
has no site, alias or business hints. The legacy mode adds temporary
instructions to provider requests. The `knowledge_v1` mode also requires
negotiated evidence receipts. Optional `guidance` and `topics` are bounded
reference data. These additions are local to this foreground prompt and
are omitted from durable user messages and child-agent prompts.

[The v1 fixture](../spec/knowledge_evidence_v1.json) provides the wire
objects and exact digests. After normal authorization, only structured
results of `search_knowledge`, `grep_chunks` and `read_document` are
eligible. The agent sends `_sudocode/mcp/evidence` to the host. A
`prepare` request identifies the call, connection, coverage and candidates
without their bodies. Text uses LF, FAQ uses the JSON pair of a trimmed
question and ordered unique answers. Digests are SHA-256 over UTF-8 and
offsets are half-open UTF-16 code units. The host binds keys to ranges and
records receipt identity. Each outbound request uses a separate `expose`
sequence for retained rows and approved carry-over keys. Sequential reads
also report `visiblePrefix`. If approval shrinks, the agent revises the
request and confirms again. The provider sees only accepted complete rows.
Requests with an active grant cannot be replayed by the HTTP transport.
A fresh synthesis attempt repeats exposure without rerunning the tool.

A follow-up may include `carried` entries containing `key`, `number` and
optional `anchors`. An anchor binds a UTF-16 `position` to the `digest` of
an earlier assistant block with each private marker replaced by `〔引用〕`.
Only a matching authorized block can recover a previous display number.
The provider does not receive the anchor metadata.

Message deltas identify their origin under
`update._meta.sudocode.managedMcpEvidence` with `requestSeq` and
`segmentId`. The prompt result confirms committed segments under the
same extension in its own metadata. A host must verify the length, digest,
segment, request, prompt and allowed key for each occurrence before
resolving it. A lost acknowledgement never authorizes a new search or
a guessed source. Keep previews under the current reader's authorization.

### Execution-time host context

`initialize` advertises `_meta.sudocode.hostContext = {"version":1}`. A trusted
controller can require it for one session by supplying the same `hostContext`
object in `session/new` or `session/load`. Absent means the existing fixed prompt
behavior. Unsupported versions and malformed values are rejected.

Before each actual model turn, including automatically resumed queued inputs,
the engine emits a request over its existing command/event boundary. ACP maps it
to `_sudocode/session/host_context` with `{"sessionId":"..."}`. The controller
returns `{"appendSystemPrompt":"exact current context"}`. The controller owns
source selection and authorization; the model cannot select a provider or grant
access through this request. This interface performs no model summarization.

The response field retains its v1 name for compatibility. With this capability,
the initial caller append on `session/new` or `session/load` is superseded before
model work. The resolved snapshot is then a native harness record at the current
conversation tail. It does not replace the fixed provider system prompt or
rewrite earlier messages, so a changed revision preserves the reusable request
prefix. Ordinary caller appends without this capability keep their existing
semantics. The session, model, memory mode and execution policy are preserved.
Byte-identical snapshots do not append duplicates or rebuild the runtime. The
latest exact snapshot survives compaction without pinning the old prefix or
relying on an LLM summary to preserve it. A failed, disconnected, malformed, empty or timed
out response fails the turn before model work; it never falls back to a stale
append. The provider has a 30-second response budget and cancellation releases
its pending request. Slash and shell management commands do not call the provider.
Host context uses the same request ID allocator, cancellation lock and request
lease as permissions and questions. It stays queryable as foreground `running`
while waiting for the machine response; only human prompts claim `awaiting_input`.
An answer for a cancelled request cannot satisfy a later turn's request.
The question bridge is installed after context and image preparation, so runtime
rebuilding preserves interactive questions and their human-input status.
CLI and managed cohost sessions use this same execution boundary. A managed
runtime opens once through its controller; restoration uses
`managed_agent.start_session_v1` with its durable session ID. Context refresh does
not require reopening the runtime.
The cohost mailbox acceptance enables the provider when opening a fresh managed
instance, resolves two different contexts, answers a question after each refresh,
and checks both Nexus process state and ACP status against captured model requests.
Context stays fixed during a turn, including in-turn steering. The following
turn resolves anew. The provider mode is transport state, so controllers must
negotiate it again when restoring a session.

Provider cache checkpoint metadata can move as the conversation grows. The
process regression compares the unchanged system prompt, message roles and all
content fields, excluding only content-block `cache_control` markers. That
establishes preserved model input, not a live cache hit; provider usage and the
native cache ledger remain the evidence for actual reuse and cost.

The live `acp_live_smoke` case
`live_host_context_survives_revision_compaction_and_resume` exercises the actual
CLI and provider with isolated project facts: revision A, revision B, unchanged
B, explicit model compaction, B after compaction, and revision C after resume.
It checks exact model answers and the persisted snapshot, and removes its
temporary credentials and history. This is engine acceptance; the controller
must separately verify authorization and bindings against a real project.

The shared native release profile also drives the actual CLI with a pinned Sudograph
compiler installed in a dedicated Python environment. Two turns around a model
edit must receive the exact compiled context for their respective revisions;
the graph must expose the same new revision. Captured provider requests must
retain the exact current snapshot at the conversation tail and preserve both
the system and earlier history prefixes. A synthetic host denial must prevent
another model request. The loopback provider returns
fixed responses: this checks the compiler/engine contract, not model reasoning,
production host authorization or Sudowork's UI. Evidence retains the executable
checksum, compiler identity, revisions, request bodies and ACP diagnostics.
`e2e/compiler-context/source.json` owns the compiler revision for both local and
complementary native CI acceptance. `e2e/compiler-context/run.py` runs the same
check locally with engine and evidence-directory arguments; an optional existing
source checkout must match that clean pinned revision. It does not rebuild Rust.

### On-demand host skills

The engine advertises `_meta.sudocode.hostSkills.version = 1` at initialization.
A host using `hostContext` may include exact `host:<name>` handles in its current
directory. The native Skill tool sends `_sudocode/session/skill` with `sessionId`
and `name` (without `host:`). The host must check both the current offer and
publication state before returning `{"content":"..."}`. Missing, stale and withdrawn
names fail closed. The response carries instructions only. Do not put credentials
or executable payloads in these documents. Local skills retain their native lookup.

### Managing native memory

Offer `_meta.sudocode.memoryManagement = {"version":1}` at initialization and
verify the matching response before making management requests. On an idle,
loaded session, send `_sudocode/session/memory` with `sessionId` and `operation`.
The operation is one of `{"op":"list"}`, `{"op":"read","id":"topic.md"}`,
`{"op":"replace","id":"topic.md","revision":"...","content":"..."}` or
`{"op":"delete","id":"topic.md","revision":"..."}`. Inspect `result.kind` for
`list`, `document`, `deleted`, `conflict`, `missing` or `unavailable`.
Read-only sessions cannot modify documents. Use the revision from the last document read. On conflict, reload and reconcile.
The engine resolves the primary memory root. Operations accept existing Markdown
files up to 256 KiB and never accept a caller-supplied directory. Writers share
an advisory lease. Conditional writes protect replacements on versioned mounts.
Writers that ignore the lease can race a delete or an unversioned save. Management invokes no model.

### Local Vault approval

Configure a trusted local executor socket through `SCODE_VAULT_SOCKET` on the
engine host. Use separate service and agent identities. The controller offers
`_meta.sudocode.vaultApproval.version = 1` at initialization and checks the
matching response. Only hosts with an absolute Unix socket path advertise
this extension. Use a session with `hostContext` enabled. The executor exposes
`vault_list` and `vault_use`. Leave the standalone Vault plugin disabled on that
host to avoid a duplicate tool name. Each use carries a signed challenge in `toolCall._meta.sudocode.vaultApproval` on
`session/request_permission`. Verify the executor and bound subject, render the
signed details and offer only a single approval or rejection. For `allow_once`,
return a signed receipt in `_meta.sudocode.vaultApproval.receipt` on the
permission response. A selected option alone cannot authorize use. The agent
relays the proof on the original local socket and receives the operation result.
The executor owns policy and secrets. Do not persist live proofs in transcripts.

### Per-session system prompt (`_meta.sudocode.*`)

`session/new` and `session/load` accept two optional, orthogonal keys under
the request's `_meta.sudocode` object. Both are plain strings, passed to the
model verbatim — no truncation, no escaping, no size cap beyond the model's
own context window, and no policy about who may use which: that is the
caller's (e.g. a multi-tenant service's) decision.

```json
{
  "cwd": "/work/tenant-a",
  "mcpServers": [],
  "_meta": {
    "sudocode": {
      "systemPrompt": "You are Tenant A's release bot. ...",
      "appendSystemPrompt": "House rules: never push to main. ..."
    }
  }
}
```

| Key | Effect |
|---|---|
| `systemPrompt` | **Override.** Replaces the built-in static system-prompt blocks (the `You are Sudo Code…` identity, `# System`, `# Working`, `# Risky actions`, `# Tools`, `# Git`) with this text as the single static block. |
| `appendSystemPrompt` | **Append.** Added as the last **static** block, after the built-in identity and behaviour blocks and before every dynamic block (environment / project context, `AGENTS.md` instructions, runtime-config summary, auto-memory, plugin inventory, skill listing). A caller preamble is stable for the life of the session, so it belongs in the aggressively cached prefix; the cost is that the workspace-derived dynamic blocks now follow it rather than precede it. |

The two compose: set both and the static blocks are replaced *and* the
extra block is appended after the replacement, still inside the static
prefix. Workspace-derived dynamic blocks (environment,
`AGENTS.md`, memory) are always kept, so an overridden prompt still knows
which directory it is operating in.

Rules:

- A present key must be a non-empty string; an empty/whitespace string or a
  non-string value is rejected with `invalid_params` (`-32602`) rather than
  silently ignored.
- The values are bound to the session for its whole lifetime — a
  `session/setModel` rebuilds the runtime with them re-applied. They are
  **not** persisted with the transcript; a client that wants them on a
  resumed session passes them again on `session/load`.
- They layer on top of the process-wide `--system-prompt` /
  `--append-system-prompt` CLI flags of the `scode acp` process, if any:
  a session `systemPrompt` replaces whatever the process default static
  block is, and a session `appendSystemPrompt` is appended after the
  process-level append.
- The `initialize` response advertises `_meta.sudocode.systemPromptOverride:
  true` and `_meta.sudocode.systemPromptAppend: true` so clients can
  feature-detect.

### Per-session memory (`_meta.sudocode.memory`)

`session/new` and `session/load` accept an optional `memory` key under
`_meta.sudocode` that decides whether **this one session** uses the
persistent memory system (`~/.scode/projects/<slug>/memory/`, or wherever
`SUDOCODE_MEMORY_DIR` points).

```json
{
  "cwd": "/work/tenant-a",
  "mcpServers": [],
  "_meta": {
    "sudocode": {
      "memory": "disabled"
    }
  }
}
```

| Value | Effect |
|---|---|
| *(key absent)* | **The default.** Memory behaves exactly as it always has — the auto-memory block is part of the system prompt and the model may write entries. A client that never sends the key sees no change. |
| `"enabled"` | The explicit spelling of the default. |
| `"disabled"` | This session neither reads nor writes memory: no auto-memory block in its system prompt (so the model is never told the memory directory exists), and the standing permission to write under that directory is not granted. |

Rules:

- **Session-scoped, not process- or user-scoped.** One `scode acp` process
  serves many sessions and each carries its own mode: session A can remember
  while session B, in the same process and the same directory, does not.
- **Disabling stands memory down; it never deletes.** Nothing under the
  memory directory is read, written, moved or removed — a disabled session
  does not even create the directory. Open a later session without the key
  (or with `"enabled"`) and the same entries are back.
- The mode is bound to the session for its whole lifetime: a
  `session/setModel`, an automatic compaction or any other runtime rebuild
  re-applies it. Like the system-prompt keys it is **not** persisted with the
  transcript — a client that wants a resumed session to stay memory-less
  passes the key again on `session/load`.
- A value outside `"enabled"` / `"disabled"`, or a non-string value, is
  rejected with `invalid_params` (`-32602`) rather than silently ignored.
  Trimming aside, matching is exact and case-sensitive: `"off"`, `"Disabled"`
  and `false` are all errors. Silently defaulting a mistyped value to
  "enabled" would leave memory on while the caller believed it off, which is
  the one failure this key must not have.
- Sub-agents a turn spawns keep their own per-agent-type memory
  (`agent-memory/<type>/`, a different directory) and are **not** covered by
  this key today.
- The `initialize` response advertises `_meta.sudocode.sessionMemory: true`
  so clients can feature-detect.

### Model turn usage

The prompt response reports provider token usage when available. Input, output,
cache and cost fields may arrive in separate stream frames; the shared engine
merges those cumulative snapshots before recording the assistant message and
returning ACP usage. Counts are never inferred from answer length. The same
merge rule serves collected responses and the terminal renderer.

A provider may report a nonzero aggregate without allocating it to input or
output tokens. The normalized usage retains this as `reported_total_tokens`,
through saved sessions, resumed sessions and cumulative accounting. Totals use
the larger of the reported aggregate and known allocated counts; allocations
are never guessed. ACP adds `_meta.sudocode.tokenBreakdownComplete: false` when
the allocation is incomplete; complete usage retains its existing wire shape. CLI JSON
exposes `token_breakdown_complete` alongside `total_tokens`. With an incomplete
breakdown, context occupancy falls back to the history estimate, and estimated
cost is unavailable (JSON `null`); an independently reported actual bill remains
usable. [OpenAI prompt counts include cached tokens](https://developers.openai.com/api/reference/resources/chat/subresources/completions/streaming-events), so normalization removes
the cache breakdown from the uncached input count before aggregation.

OpenAI-compatible streams finish at `[DONE]` (Chat Completions) or a terminal
`response.*` event (Responses). A completed SSE message does not wait for the
HTTP connection to close; usage frames before its terminal event are retained.

### Slash commands

A `session/prompt` whose text starts with `/` is a slash command, not a model
turn: it runs on the session's lane like any prompt, streams its result as
`agent_message_chunk` text, and completes with `stopReason: "end_turn"` and
no `usage`. The ACP agent implements a fixed subset of the REPL commands:

| Command | Effect |
|---|---|
| `/help` | List the commands in this table (the REPL-only ones are not shown). |
| `/status` | Model, usage, git and config status for this session. |
| `/cost` | Cumulative token usage for this session. |
| `/model [<model-id>]` | Show the current model, or switch this session to another model. |
| `/compact` | Summarise older messages to free context under the strict compaction contract below. A successful replacement meets both the history-reduction target and the next-request budget, is persisted immediately, and archives the original transcript. An unchanged achieved target or safe history with nothing summarizable can skip. The reply reports the outcome, method, estimated history before / after and target; the structured report also includes request attempts. Failure preserves message history and returns an error; known maintenance usage is still recorded. |
| `/config [section]` | Show the effective configuration (read-only; `/config set` is REPL-only). |
| `/diff` | Staged and unstaged git changes in the session directory. |
| `/doctor` | Local health checks for auth, config and workspace. |

Any other `/command` is answered with a one-line text hint naming the command
and listing this table.

**Discovery.** Right after a successful `session/new` or `session/load`
response, the agent sends one `session/update` notification advertising the
table, so clients can build a command palette without hard-coding it:

```json
{
  "jsonrpc": "2.0",
  "method": "session/update",
  "params": {
    "sessionId": "…",
    "update": {
      "sessionUpdate": "available_commands_update",
      "availableCommands": [
        { "name": "compact", "description": "Summarise older messages to free context (validated LLM checkpoint)" },
        { "name": "model", "description": "…", "input": { "hint": "<model-id>" } }
      ]
    }
  }
}
```

Names carry no leading slash; send them as `/name …` in `session/prompt`.
`input.hint` is present only for commands that take arguments. The
notification follows the response on the same connection, so the client
already knows the session id when it arrives; be ready to receive
`session/update` for a session as soon as its `session/new` response is in,
because this one follows immediately. The same table drives `/help` and the
unknown-command hint, so the three never disagree.

`session/cancel` applies to `/compact`: cancellation before the durable commit
stops the pending call or discards its staged candidate, preserves the original
message history, and ends the prompt with `stopReason: "cancelled"`. The runtime
finalizes any usage already received before returning, so maintenance metadata
can change even though message history does not. A completed durable commit
wins over a later cancellation. The other commands are local and complete
before a cancel could matter.

**Live compaction lifecycle.** Before manual or automatic context maintenance,
`session/update` emits a standard ACP `tool_call` with title `context_compaction`,
kind `other`, status `in_progress`, and a unique `toolCallId`. This is an
engine-owned operation, not a tool registered with the model. `rawInput` carries
`trigger` (`manual`, `preflight`, `in_turn_budget`, `provider_rejection`, or
`post_turn_usage`) and `before_tokens`. Live updates use the same ID with
`tool_call_update`, status and `rawOutput.status` both `in_progress`.
`rawOutput.detail` contains the phase (`waiting`, `thinking`, `summarizing`,
`validating`, or `saving`), request `attempt`, visible `summary_bytes`, and
nullable `section` with `section_count`. A section is an observed heading
position, never a completion fraction. Attempts restart the counters.
A completed report may include `elapsed_ms` through candidate validation.
Completion emits `tool_call_update` with
the same ID, status `completed` or `failed`, and `rawOutput` containing `id`,
`trigger`, `status` (`completed`, `failed`, or `cancelled`), `before_tokens`,
optional `after_tokens`, and an optional structured `report`. Counts are
estimates; summary text is never included. Cancellation uses ACP status
`completed` with `rawOutput.status: "cancelled"`. A skipped run also uses ACP
status `completed`; `report.outcome` distinguishes it from a committed result.
Every terminal update is delivered before the prompt response, including error
responses. A failed compaction ends the prompt with an error; clients must mark
the run failed. The completed operation remains available for client replay.

**Compaction contract.** A replacement is accepted only when the estimated
tokens of the complete resulting history are at most
`min(50% of the original history, safe history budget for the next request)`.
The ideal is 30% of the original history, bounded by that same target. The
complete history includes the checkpoint, continuation framing, Todo state and
protected recent tail. The safe history budget reserves the routed model's
output allowance, actual system prompt and selected tool schemas, pending input
and pressure buffer. These are local estimates, not tokenizer guarantees; a
provider context rejection still requires recovery or a failed prompt.

The visible summary ceiling is computed from the remaining target after
protected history and framing, capped at 12,000 tokens and the model's available
output limit. Budgeted thinking is reserved separately before choosing that
visible ceiling; adaptive thinking adds no manual thinking reservation. The
ceiling can therefore be much smaller than 12,000; fitting
the summary alone is insufficient if the complete history misses the target.
No partially reduced candidate is installed.

All summary paths and retries in one run share limits of two completed model
responses, four actual model HTTP attempts and two transient-error retries.
Local budget checks and token estimates do not consume HTTP attempts. Provider
transport retries do not add a separate allowance. A quality retry starts from
the same frozen source, protected tail and Todo state; it does not summarize a
rejected candidate. Permanent provider errors stop the run. Cache-preserving
compaction can switch to the fallback for a context overflow, a typed
unsupported-path error, or a completed checkpoint whose truncation or visible
ceiling requires a quality retry. A generic authentication or configuration
failure does not qualify.

The report's `outcome` is `target_met`, `skipped`, `failed` or `cancelled`.
`target_met` means the accepted complete history meets the bound. `skipped`
can mean a previously achieved target remains safe with an unchanged
history/context/configuration/tools/budget fingerprint, or there is no
summarizable source and the existing history is safe. A provider-rejection
recovery does not use those skips. Failed and cancelled runs preserve message
history; rejected or cancelled candidates are not installed or archived.

The optional `report` contains:

| Fields | Meaning |
|---|---|
| `run_id` | The same ID as the enclosing progress `id` and ACP `toolCallId`. |
| `before_history`, `after_history` | Estimated complete history before and after the run. |
| `target_history`, `ideal_history` | Acceptance bound and preferred target; null for a skipped run. |
| `source_safe_history_budget`, `safe_history_budget`, `actual_fixed_overhead` | Source and final next-request history budgets, and the final estimated system/tool overhead. |
| `method`, `outcome`, `reason` | Selected method, result and diagnostic reason. |
| `attempts`, `completed_responses` | Actual model HTTP sends and completed model responses in this run. |
| `estimate_source` | Estimator identity, currently `local_history_estimate_v1`. |

Maintenance usage receipts are keyed by run and actual request attempt. Known
usage is counted once in cumulative session usage and cost, including usage
received before a failed or cancelled response. It is persisted as optional
session metadata and restored on load; an unknown receipt remains unknown.
Maintenance usage does not become the current task's usage, add a task turn or
set the context anchor for the next task request. Metadata persistence failures
are reported. If the durable source changes, its newer history is preserved and
any receipts that could not be saved remain in memory.
Capturing a revision also merges durable maintenance receipts from the same
snapshot, so externally added bills survive unchanged-history compaction.
An unreadable or unreloadable source prevents stale persistence during exit or
later operations until a successful reload restores the session.

**Automatic compaction.** When a turn compacts the transcript on its own —
either the pre-turn overflow guard or the in-turn threshold path — the
`session/prompt` response carries `_meta.sudocode.autoCompacted: true`
alongside the existing `contextWindowTokens`, `estimatedSessionTokens`,
cost and `cumulativeUsage` fields. The key is absent when no automatic
compaction happened; `/compact` itself never sets it (its report is the
text reply). Like the rest of `_meta.sudocode`, it rides on the success
response, so a turn that fails after compacting reports the error and no
`autoCompacted`.

The policy borrows rolling checkpoints, token-priced retention and prune-first
pressure handling from [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness/blob/c291e7961a515f6d7af9304e7fd1d257929aef26/docs/subsystems/compaction.md).
Sudo Code retains its model-specific output reservation and pressure buffer.

Compaction stages changes before replacing the live transcript. An empty,
truncated, or non-shrinking summary, or a candidate that misses the complete
history target, is rejected. Failure before or during a turn stops the pending
model request with message history intact. Post-turn compaction
failure also fails the prompt, even if answer text has already streamed; it must
not report a successful run or continue queued work. No automatic
local-statistics fallback is used. The next request cannot proceed when its
history still exceeds the context budget.

Automatic pressure first trims oversized tool text (over 8,192 Unicode code
points) to a 4,096-point head and 1,024-point tail plus a marker. ToolSearch
results are exempt because their JSON also enables deferred tool schemas.
If trimming meets the complete-history target, no summary call is made.
Otherwise the same checkpoint pipeline as manual compaction runs. A checkpoint
rewrites prior summaries
with newer history instead of concatenating them. Recent retention is token
priced: at most 16% of the model window, capped at half the available history
budget and one fifth of current history, with a four-message minimum and
complete tool exchanges taking precedence. File contents are not re-read and
re-injected after compaction.

Main-agent and subagent clients use the same non-streaming text transport in
`api::ProviderClient::complete_text`. Client adapters select only their model
and tool schemas; runtime owns compaction prompts, retry policy and validation.
The shared transport also owns message conversion and cache hints.

Both LLM paths use the dynamic visible summary ceiling above and ask for the
ideal size, up to 8,000 tokens, where possible. The preferred path reuses the
system prompt, tool schemas and older message prefix, with a separate model
thinking reservation where required; the fallback strips thinking and replaces
images with text placeholders. Neither path drops the oldest input to recover
from overflow. Transient failures use bounded backoff within the shared run
limits.

Only the final accepted candidate is committed. Run preparation replays the
durable source and requires its message history to match the frozen source
before capturing that revision. Before any archive or replacement, the
filesystem backend checks the captured revision again. An observed source
change fails the run and preserves the newer transcript. These checks are not
a cross-process compare-and-swap or lock.
On successful replacement, `<transcript>.before-compact-<timestamp>` retains
the original JSONL snapshot through the same filesystem backend. These
snapshots are not listed as independent sessions and are not automatically
pruned. The current transcript is replaced atomically before memory changes;
a subsequent load therefore sees the committed checkpoint. This is snapshot
preservation, not a new event-sourced session format.

### `session/load`

`agentCapabilities.loadSession` is advertised. `session/load
{sessionId, cwd, mcpServers}` re-opens a session persisted by an earlier
process from `<cwd>/.scode/sessions/<workspace-fingerprint>/<sessionId>.jsonl`
and the next `session/prompt` continues the conversation with the full prior
transcript (user turns, assistant turns, thinking, tool calls and tool
results) sent to the model.

What is restored is the **transcript**: message history, the session's model,
compaction state and fork lineage. What is not: in-memory turn state such as
a permission mode set through `session/setPermissionMode` (the loaded session
starts from the configured default again), per-turn "allow always" answers,
running background commands, and MCP servers other than the ones passed in
the `session/load` request.

`cwd` must be the directory the session was created in — a session's store
is keyed by its workspace and the persisted `workspace_root` is validated on
load, so loading a session id from another directory is rejected. Continuing
a conversation in a new directory is a fork, not a load — see `forkFrom`
below.

`sessionId` must be the exact id a `session/new` returned. CLI aliases such as
`latest` and file paths are not ids and fail with `invalid_params` (-32602).
A well-formed id that this workspace never persisted fails with
`resource_not_found` (-32002) and `data: {"sessionId": <requested id>}`; any
other load failure (an unreadable transcript, a workspace mismatch, a
transcript carrying a different id) is an internal error. No failure creates a
session. `session/load` does not currently replay the history to the client as
`session/update` notifications; the client is expected to keep its own copy
of the conversation.

### Forking a conversation (`session/new` + `_meta.sudocode.forkFrom`)

A client that branches a conversation — "continue from here in a new
session" — creates the branch with `session/new` and names the source under
`_meta.sudocode.forkFrom`. The new session starts as a **copy of the source's
transcript** (messages, compaction state, model, prompt history), gets a
fresh id, records the source as its parent, and is persisted under the new
`cwd`'s own session store, so it is a first-class session there (later
`session/load {cwd}` of it works). The source is read, never modified.

```json
{
  "cwd": "/home/user/session-b",
  "mcpServers": [],
  "_meta": {
    "sudocode": {
      "forkFrom": { "sessionId": "session-1788512053256-0", "cwd": "/home/user/session-a" }
    }
  }
}
```

`forkFrom` takes `sessionId` and/or `cwd`:

| Given | Source |
|---|---|
| `sessionId` only | A session **open in this process**. Rejected (`invalid_params`) if it is not — after a restart pass `cwd` as well. |
| `sessionId` + `cwd` | The session persisted under `cwd`'s store, validated against its recorded workspace root exactly like `session/load`; an open session of that id must live in `cwd`. |
| `cwd` only | The most recently updated session persisted under `cwd`. Useful for a client that keeps one directory per conversation and does not track scode's session ids. |

An open source is copied from memory when it is idle; mid-turn (a turn holds
the session for its duration) the persisted transcript is copied instead,
which carries every completed message. Offloaded tool results referenced from
the transcript are copied alongside it. The copy is the whole transcript —
there is no point-in-time cut yet.

`forkFrom` composes with `systemPrompt` / `appendSystemPrompt` on the same
request; a present-but-malformed `forkFrom` (not an object, neither field,
empty strings) is `invalid_params`. The `initialize` response advertises
`_meta.sudocode.sessionFork: true` so clients can feature-detect. Older
agents ignore the key and start an empty session, which is the behaviour
the flag lets a client avoid relying on.

### Sub-agent events (`clientCapabilities._meta.sudocode.subagentEvents`)

A sub-agent (`agent_spawn` / `Agent` / `pid_fork`) runs its own conversation
inside the same `scode` process. By default the client sees only the
spawning call (`tool_call` + one `tool_call_update`); in background mode that
update arrives at once with `rawOutput.status: "running"` and no result. A
client that wants to show what the sub-agent is doing opts in at
`initialize`:

```json
{ "protocolVersion": 1,
  "clientCapabilities": { "_meta": { "sudocode": { "subagentEvents": { "version": 1 } } } } }
```

scode then echoes `result._meta.sudocode.subagentEvents = {"version": 1,
"cancel": true}`. **Without the opt-in nothing changes — the `initialize`
result included** (`acp_subagent_events_off_matches_pre_contract_output`
compares the wire against fixtures captured before this existed). The opt-in
is per connection and applies to the sessions that connection creates or
loads.

With it, every sub-agent's text, thinking, tool calls and tool results are
sent as ordinary `session/update`s **on the parent's `sessionId`**, and two
keys under the update's own `_meta.sudocode` tell them apart:

| Key | Meaning |
|---|---|
| `subagent: {parentToolCallId, agentId, seq}` | This update belongs to that agent's stream. `seq` runs from 0 per agent, without gaps, shared with the agent's lifecycle. |
| `agentSpawn: {agentId?, name, description, subagentType, model, color, background, lifecycle?}` | This call spawns an agent. `agentId` is absent on the `tool_call` itself (the agent does not exist yet). |

- A sub-agent's call ids are `<agentId>:<raw id>`, so they never collide with
  the parent's or a sibling's.
- A nested spawn (a sub-agent's own `agent_spawn`) carries both keys; its
  grandchild's `parentToolCallId` is that namespaced call id.
- Each agent gets two **lifecycle** updates on its spawning call — status-less
  `tool_call_update`s with `agentSpawn.lifecycle.phase` `started` and
  `finished`. `finished` carries `lifecycle.status` (`completed` / `failed` /
  `cancelled`), `startedAt` / `completedAt` (the manifest's Unix-seconds
  strings) and, as `rawOutput`, the final agent manifest with the result text.
  A background agent's stream and `finished` may arrive after the
  `session/prompt` response; they go out on the connection that last prompted
  the session, and stop once the session is closed.
- `_sudocode/agent/cancel {sessionId, agentId}` stops one running agent this
  session reported `started` for and answers `{cancelled}`. Its `finished`
  then says `cancelled`. Cancellation does not cascade to agents it spawned.
  Peer messages cannot request this operation. Even historical shutdown or
  approval envelopes are displayed as ordinary peer text.
  Any other agent id, or a session without the opt-in, is `invalid_params`.
- Sub-agents inherit the parent's permission mode. A child tool that requires
  approval sends `session/request_permission` through the parent's controller
  connection and waits for its answer. A missing approver denies the call.

## Durable direct sub-agent completions (extension v1)

One SID can have several concurrent runtime contexts. Transcript appends retain
stable message identities and parent references; each runtime continues its own
context. See the [shared-session storage contract](design/agent-context-storage-matrix.html#shared-session-context).

The v3 completion layout stores the SID binding and deletion tombstone in
`transcript.completions.json`, and each context's journal in
`transcript.completions/<context-id>.json`. A short native OS lock serializes
commits. A separate OS owner lock holds each live context; a new runtime opens
another context while that owner is alive. Cold recovery resumes a journal at
the nearest matching ancestor after its owner exits. Neutral checkpoints retain
that ancestry, so cold recovery preserves completion receipts and context
revisions. Tool sources are keyed by
the originating assistant message identity and provider call ID.

```mermaid
flowchart LR
    SID[SID transcript] --> Binding[SID binding and tombstone]
    SID --> A[Context A journal]
    SID --> B[Context B journal]
    A --> OA[Runtime A owner lock]
    B --> OB[Runtime B owner lock]
```

Opening v2 storage preserves its durable facts before publishing the v3 binding
under the commit lock. An older writer encountering this binding reports a
protocol mismatch. Unversioned v1 journals return `legacy_writer_unconfirmed`
with their original bytes preserved. Protocol negotiation remains extension v1,
independent of the storage version. Backends advertise the extension when they
provide this ownership and commit contract.

A controller opts in on each connection with
`initialize._meta.sudocode.subagentCompletions: {"version":1}`. The server
advertises the same version only on runtimes that implement the journal and
exact-context contract. Without negotiation, existing ACP behavior is unchanged.
`subagentEvents` remains the display stream. This extension covers only children
spawned directly by the top-level ACP session; nested children and background
shell/Monitor jobs do not receive an automatic-continuation guarantee.

Each opted-in `session/prompt` supplies `_meta.traceId`. Before starting a child,
scode durably registers its agent ID, spawning tool call and trace in a journal
beside the parent transcript. Shared CLI/ACP reduction requires actual
`running`/`backgrounded` handoff, a persisted terminal manifest, and the committed
parent turn. A canonical `pid_output` read suppresses an unpublished candidate.
A synthetic abort without terminal evidence cannot publish a completion.
If recording a terminal event fails temporarily, the existing delivery loop
retains its bounded lifecycle data and retries the journal write. Delivery still
waits for the parent commit and honors explicit result collection. A process
restart recovers the terminal evidence from the persisted child manifest.

The agent sends a JSON-RPC **request** `_sudocode/subagent/completed`:

```json
{"sessionId":"session-id","completionId":"64 lowercase SHA-256 hex characters",
 "agentId":"agent-id","parentToolCallId":"tool-call-id","originTraceId":"run:prompt",
 "status":"completed","message":"<task-notification>...</task-notification>"}
```

Status is `completed`, `failed`, or `cancelled`. The message uses the existing
XML-escaped tool-result renderer, bounded to 64 KiB UTF-8 before delivery. It is
untrusted tool output, not a system instruction. Completion identity is derived
from version/session/tool/agent; payload freezes before the first send. Publication
is the deduplication cutoff: a later explicit read cannot retract an in-flight
receipt. This does not promise exactly-once model execution.

`completed` means the child turn ended; it does not guarantee a final answer.
If a provider ends after tool use without final text, the notification explicitly
says no final assistant response was produced and references the saved child
transcript when available. `pid_output` keeps `result` absent, reports
`result_status: "empty"`, and exposes `session_file` only after a successful
initial checkpoint. The worker uses the same session writer for subsequent
input. A failed write or cancelled turn leaves its pending batch available
for replay. A crash between storing the input and committing its read position
may repeat it. Tool output and earlier progress text are never relabeled as
a final answer. Normal results report `result_status: "available"`. Unfinished
retrieval reports `"pending"`.

The controller replies only after committing its durable receipt:
`{"completionId":"…","disposition":"stored"}`. A previously verified binding
whose session has been deleted may instead reply
`{"completionId":"…","disposition":"discarded","reason":"session_deleted"}`.
Delivery is sequential per session in durable publication order, outside
engine/prompt locks. An earlier spawn finishing late cannot overtake an
unacknowledged publication, including after restart. Transient errors
and missing ACKs retry the identical payload with bounded exponential backoff;
invalid requests or inconsistent ACKs quarantine that item. Method-not-found and
authentication-required suspend delivery until a fresh binding. Replies from a
retired binding cannot stop the replacement delivery. ACK persistence failure
leaves the item pending. ACK tombstones retain identity, releasing result text;
journals stop accepting additions at 10,000 registered children or 64 MiB and
report `completion_journal_capacity` rather than silently dropping work.

`_sudocode/subagent/replay {sessionId,cwd}` reads only the exact journal,
transcript and registered child manifests. It does **not** load engines, MCP or
plugins, restart children, scan unrelated cwd results, or run a model. It binds
pending deliveries and returns `{watermark,waiting,pending,unresolved,settled,
blocked,contextRef,unsettledByTrace}`. `unsettledByTrace` maps each registered
origin trace to whether it still owns unsettled, unsuppressed background delivery,
including blocked sources. Verified synchronous or fully settled traces map to `false`. A blocked source
without background-handoff evidence (including an older failed journal) remains
unknown. An absent key never proves settlement. It is an additive
field, absent on older agents. Controllers combine it with their own pending
receipts and continuation state; ACK means stored, not continuation finished.
Auto-background handoff remains recorded if the parent fails: a later human
turn cannot erase the child's unsettled ownership or authorize its publication.
Missing terminal evidence is `execution_unconfirmed`;
uncommitted parent evidence is `source_context_unconfirmed`. After an interrupted
parent, a new explicit human turn may proceed, but cannot retroactively publish
that parent's unproven completions.

An opted-in prompt's committed response and `session/load` expose
`_meta.sudocode.contextRef = {sessionId,revision,digest,lastTraceId}`. The digest
covers the recoverable context projection. Appends by another context preserve
that projection. Live load validates exact cwd and rebinds
without replacing the engine; cold load opens the exact stored session. A
controller sending an automatic input supplies `_meta.sudocode.expectedContext`.
The agent checks it inside that session's prompt lane before any model work;
mismatch returns `-32602` with `context_mismatch`. Transcript edits/compaction that
invalidate the recorded digest cannot be presented as exact recovery. Hosted
factories do not advertise this extension until they implement its storage contract.


## Registered session scheduling v1

Registered scheduling requires a controller that owns the loaded session.
An ACP client attached to `scode managed` can share prompts and approvals,
but the terminal controls which transcript is active. This attachment does
not negotiate `sessionCron` and rejects scheduling requests.

Offer `clientCapabilities._meta.sudocode.sessionCron.version = 1` and require
`initialize.result._meta.sudocode.sessionCron.version = 1`. The controller
authenticates the owner, validates placement, loads the authorized session,
and supplies its own stable registration UUID. The UUID binds a store to a
registration. It is not an access credential. A negotiated connection cannot
call machine-wide `_sudocode/cron/*` methods.

Before the first registered creation, call `_sudocode/session/cron` with
`sessionId`, `bindingId` and `operation: {"op":"provision"}` under the exclusive
registration lease. The response includes those IDs and `journalId`. On a native
filesystem the journal ID is null and the session owns a bounded sidecar snapshot.
On Nexus the engine creates a fresh durable WAL and returns its UUID. Persist
this opaque locator with the registration **before** issuing the first mutation.
Include it as `journalId` on every subsequent request and as
`_meta.sudocode.cronJournalId` alongside the binding on a foreground prompt.
Never accept a locator from the browser. An unprovisioned managed list is empty.
A missing published journal fails closed. Only the first committed successor of
each revision applies, including after concurrent attempts or a lost response.

Example params for `_sudocode/session/cron` on a loaded native session

```json
{
  "sessionId": "the-loaded-session",
  "bindingId": "1b8b6028-05a8-46c0-a0bf-b17c39199588",
  "operation": {
    "op": "create",
    "request_id": "3ef46737-bab6-4094-ae26-29adad72a19e",
    "cron": {
      "name": "Standup",
      "kind": "cron",
      "schedule": "0 9 * * MON-FRI",
      "tz": "Asia/Tokyo",
      "delivery": "queue",
      "prompt": "Summarize the outstanding reviews."
    }
  }
}
```

`list` reads a snapshot. `update` takes `cron_id` and `changes` including
`enabled`. `remove` takes `cron_id`. `trigger` takes `cron_id` and a stable
`request_id` UUID. `pause_all` supports authorized transfer. The controller
sends `tick` at or after `snapshot.next_run_at`. Each tick claims at most
one occurrence. Use the returned deadline for the next wake, including when
several jobs are due. `every` uses integer seconds. `at` and deadlines use Unix
seconds. The only target is this session. Cwd and permission overrides are rejected.

Responses include `sessionId`, `bindingId`, `snapshot.crons`,
`snapshot.next_run_at` and `run`. A non-null run carries its ID, cron ID,
prompt and outcome. A claim is persisted before submitting a scheduled message
to the normal input queue. A crash before confirmation leaves the result
`unknown`. Refresh before retrying and reuse the same request ID. The most
recent 256 creation and trigger keys are retained.

Include `_meta.sudocode.cronBindingId` on a foreground `session/prompt` to
admit a due `steer` message at a safe boundary. Ordinary `queue` messages wait
for the next idle wake. Unattended controllers must deny approval requests.

## Session interactions (experimental v1)

This extension is experimental and disabled by default. When
`nonblockingInteractions` is enabled, initialization advertises
`_meta.sudocode.interactions: {"version":1,"experimental":true}`.

The loaded session owns requests and decisions. A controller projects this
state and sends explicit replies; it must not turn ordinary chat into an
approval or maintain a second request journal. Configure the extension before
starting a turn:

```json
{"method":"_sudocode/session/interactions","params":{"sessionId":"session-id","action":"configure","enabled":true}}
```

If opening the requested interaction route fails because its journal is
unreadable or mismatched, the route remains required. Model turns fail before
inference until the binding opens successfully;
the engine does not fall back to blocking prompts or remove pending approval
gates. Status and input controls remain available. After repairing storage,
retry configuration on the same session. Disabling requires a readable journal
with no outstanding requests.

Interaction controls use one ordered storage worker, with at most 32 admitted
controls including the active operation. Excess controls return a retryable busy
error before storage work begins. A pending reply does not hold chat admission,
runtime status or cancellation. Its RPC still waits for durable persistence;
receiving an input receipt does not mean that input has committed. Configuration
holds execution until its journal binding finishes. Session replacement returns
a busy error while interaction controls remain admitted; retry after they finish.
A delayed reply cannot change the new session. Storage contention can still
delay the model's durable commits.

All actions use this method and require `sessionId`. The action payload keeps
the shared engine contract's snake_case field names:

| Action | Additional fields | Result |
| --- | --- | --- |
| `configure` | `enabled` | Enable or disable the session route. Outstanding requests prevent disabling. |
| `snapshot` | None | Current request snapshot. |
| `reply` | `interaction_id`, `revision`, `reply` | Persist an explicit decision and return the current snapshot. |
| `result` | `interaction_id` | Saved outcome of a direct host operation, when available. |

ACP always uses engine-owned input delivery. `delivery: "host"` is reserved
for the terminal's existing input coordinator and is rejected over ACP.

Snapshots contain `session_id`, a journal `revision`, and `requests`. Each
request has `id`, its own `revision`, `source`, creation/update timestamps in
milliseconds, `origin`, `request`, `status`, and an optional `reply` and
execution receipt. Use the request's revision when answering it. Notifications
arrive through `_sudocode/session/interactions_update` as
`{sessionId,snapshot}` or `{sessionId,error}`. A controller can recover its
projection with `snapshot` after reconnecting.

Reply forms are:

```json
{"kind":"answers","answers":[{"id":"question-id","value":"blue","label":"Blue"}]}
{"kind":"permission","approved":true,"reason":"Allow this exact operation once"}
{"kind":"cancelled","reason":"No longer needed"}
```

A matching duplicate reply is idempotent. A stale revision or conflicting
answer is rejected. Persisted decisions move from `pending` to `resolved`;
`delivered` records leave the active snapshot. Publishing a new plan changes
older pending reviews and undelivered approvals to `superseded`; these also
leave the active snapshot. Their queued replies cannot execute or clear
context, and stale reply attempts are rejected. Dismissing a review grants
no implementation permission. Delivery is not evidence of a successful side
effect. Requests are bounded to 64 outstanding records and 128 retained
closed records, within a 2 MiB journal.

Origins determine the executor:

- `conversation`: questions and plan decisions enter the existing session input
  queue. Approval of a model tool resumes its captured arguments through the
  shared scheduler and current hooks/policy. An exact-document plan gate
  continues to fence writes while the model performs independent reads.
- `direct`: the direct A2A response exposes `pendingInteraction` and releases
  the host lane. A decision resumes the original authenticated operation
  without model inference. `result` returns its status, execution receipt and
  saved result/audit. After an ambiguous interruption it reports uncertainty
  rather than repeating a possible side effect.
- `worker`: the request identifies its `agent_id`. Foreground spawn and
  `pid_output` waits return so the parent can continue. Only that live worker
  receives the decision. Cancelling the worker or closing its parent retires
  unanswered requests. A new parent execution cannot replay an orphaned child
  operation after process loss.

The Mosswork authenticated consumer is not integrated. Advertising this
experimental engine contract does not establish frontend integration or
production readiness.

## Direct background terminal completions (task extension v1)

Controllers negotiate `initialize._meta.sudocode.taskCompletions: {"version":1}`.
When both completion extensions are offered, the server selects task completions
only. This uses the same journal, sender and receipt reduction as sub-agent v1;
sub-agent IDs, frozen messages, order and receipt hashes remain unchanged.
Storage ownership follows the [completion storage contract above](#durable-direct-sub-agent-completions-extension-v1).

`_sudocode/task/completed` is a JSON-RPC request. Sub-agent payloads replace
`agentId` with `kind: "subagent"` and `taskId`. Terminal payloads are:

```json
{"sessionId":"session-id","completionId":"64 lowercase SHA-256 hex characters",
 "kind":"terminal","taskId":"shell-random-id","parentToolCallId":"tool-id",
 "originTraceId":"run:prompt","status":"failed",
 "terminal":{"shell":"bash","scope":"command","exitCode":7,"signal":null,
 "termination":"exit","outputTruncated":false},
 "message":"<task-notification>...</task-notification>"}
```

`shell` is `bash` or `powershell`; `termination` is `exit`, `signal` or
`cancelled`. A terminal source must have been registered before spawn, returned
an actual background handle and supplied observed exit evidence. A parent turn
must commit before delivery. Synchronous commands return their ordinary tool
result and never enqueue a completion. Nested shells do not directly notify the
top-level parent. Explicit result collection suppresses an unpublished result.
The ACK contract is the same as sub-agent v1.

The durable terminal snapshot keeps a UTF-8 output tail of at most 24 KiB. The
entire encoded terminal completion is bounded to 64 KiB, including XML escaping,
JSON escaping, identity and metadata. Rendering truncates only output text and
sets `outputTruncated`; frozen payloads and IDs are stable on retry.
The model-facing message includes a `<terminal>` element with XML-escaped JSON
of that same terminal metadata (`shell`, `scope`, nullable `exitCode`/`signal`,
`termination`, `outputTruncated`), separate from `<result>` output. Any additional
notification truncation updates both copies of `outputTruncated` before freezing.

All control operations require the original absolute `cwd` and `sessionId`.
`_sudocode/task/replay {sessionId,cwd}` without `storageRef` is a read-only binding
probe returning `{sessionId,storageRef,deleted}`. It neither starts a delivery nor
creates a journal. Use that exact reference with subsequent operations:

- `replay {sessionId,cwd,storageRef,afterTaskId?}` rebinds delivery without loading
  an engine and returns the common counters and context plus `storageRef`,
  `running`, `executionUnconfirmed`, `taskSetHash`, `terminalSources` (up to 50)
  and `nextTaskId`. No PID attachment, process restart or command execution occurs.
- `suppress {sessionId,cwd,storageRef,originTraceId}` requires a closed trace. Its
  ACK is `{disposition:"suppressed",originTraceId,storageRef,watermark}`. Repeating
  a no-op suppression preserves the committed watermark. Suppression closes
  delivery eligibility, including sources without a result; it does not kill
  execution or remove unknown execution facts.
- `purge {sessionId,cwd,storageRef,cleanupId}` requires no active prompt. Its ACK
  is `{disposition:"purged",cleanupId,storageRef}` after writing a minimal deleted
  binding. It retires cached results and fences all late protocol writes and
  ACKs. Native storage automatically releases idle Session, completion and
  response handles, drains already admitted I/O, and reclaims owned transcripts,
  backups, response captures and offloaded tool results. OS process exit is not
  required. Independent project files, Agent data and mailboxes remain intact.

Transcript saves, compaction, journal writes, ACKs and deletion use the
[same commit and context ownership contract](#durable-direct-sub-agent-completions-extension-v1).
Purge publishes the irreversible SID tombstone under the native commit barrier.
Actual native locks prove I/O retirement before reclamation; a PID lookup or
lease expiry is insufficient. Idle runtimes observe the same durable tombstone
without waiting for new input. Late callbacks cannot recreate owned files.
Older clients that retain their locks can defer reclamation until those handles
close. Context lock files retain stable paths for exclusion, and the minimal
deleted binding remains permanent. Hosted storage retains its capability refusal
until equivalent storage ownership and drain are qualified.
A temporary storage error retains the bounded exit snapshot for
retry; a process loss before that snapshot was saved becomes
`execution_unconfirmed`, even if its child later exits. Uncertain process creation
or cancellation also cannot be presented as terminal evidence. Never rerun such
a command automatically. Recovery covers reconnects and process restart, not
power-loss durability.

The task extension retains each migrated sub-agent source, frozen payload,
publication ordinal, ACK and context. Protocol capability negotiation controls
which completion payloads the controller can handle; the storage binding
controls writer compatibility.

### Session tasks (v1)

Set `initialize.params.clientCapabilities._meta.sudocode.tasks.version = 1`.
Only clients that opt in receive `initialize.result._meta.sudocode.tasks.version = 1`
and can query an already registered, persistent session on that connection.
Without negotiation the method returns `-32601`. Send
`_sudocode/session/tasks` with only `{ "sessionId": "…" }`. The response
contains the same `sessionId` and one `snapshot` of the native task store.
The request does not load a session, start a turn, or change any approvals.
In a managed terminal the ACP address stays stable across clear, resume and
fork. Each query reads the current transcript's tasks. If the transcript
changes during the read, discard the old view and query again.
An unknown session or an unreadable store returns an error. Clients should
distinguish these errors and an absent capability from an empty snapshot.

- `goal`, `task`, `proposed`, `plan_revision`, `approval_revision` and `todos`
  follow `get_goal`. Use the reported goal status even if all todos are done.
- `plan` includes the current implementation and revision. It can exist
  without a goal. When the plan uses a different definition, `plan_task`
  supplies that definition. Otherwise use `task`.
- `todos` may be null or an entire replacement list, including an empty
  list. Refresh after a turn or reconnect. Preserve the native session ID
  and use the original session for goal changes and plan review.

When a host sets `--allowedTools` without `ToolSearch`, the selected tool
schemas (including `TodoWrite` if allowed) are available on the first model
request. This does not grant any additional tools or bypass permissions.

Progress belongs to the registered session, even without tasks v1. This
includes a native terminal registered through `scode managed`. An ACP
session without progress starts empty. Neither a legacy workspace list nor
the standalone CLI's `SUDOCODE_TODO_STORE` override is a source or destination
for ACP progress. A temporary worker keeps its own list for the duration of
its run. Sharing a working directory does not share a todo list.

### Private host-managed goal turn (experimental v1)

This extension is disabled by default. Start a dedicated `scode acp` child
with `SUDOCODE_EXPERIMENT_HOST_MANAGED_GOAL=1`. The controller owns the
stdio connection, a private configuration home, a working directory and
durable session storage. Isolate all four from ordinary ACP and tools. Give
the process a single model route with a short-lived relay credential and
no provider credentials. The experiment does not sandbox its own process.
An untrusted client, shared home, ordinary transcript, or an unverified
relay cannot serve as this boundary.

1. Send `tasks: {"version":1}` and `hostManagedGoal: {"version":1}` under
   `initialize.params.clientCapabilities._meta.sudocode`. Require both
   in `result._meta.sudocode`. Never fall back to ordinary prompts.
2. Send `session/new` once for an unbound session or `session/load` with its
   original session ID. Use the canonical startup directory, empty
   `mcpServers`, and `_meta.sudocode = {"memory":"disabled"}`. A missing,
   rolled-back or unreadable binding requires reconciliation. Never replace
   it with a fresh session. The host must retain the last acknowledged
   revision and all outstanding dispatches independently of this storage.
   Private v2 snapshots carry a checksum in the same atomic write. Reload
   rejects damaged or unchecked experimental snapshots. The checksum detects
   accidental corruption. It cannot authenticate the writer or detect an
   intact older copy. Ordinary v1 sessions keep their existing format.
3. Mutate through `_sudocode/session/goal`. A first bind takes this shape.

```json
{
  "sessionId": "session-…",
  "binding": {
    "tenant_id":"t", "user_id":"u", "session_instance_id":"i",
    "binding_id":"b", "storage_id":"s"
  },
  "action":"bind", "operation_id":"bind-1",
  "writer_epoch":1, "expected_native_revision":0,
  "spec":{"objective":"Review the report","how_to_verify":"Cite the source"}
}
```

Each control returns `{sessionId,snapshot}`. Preserve the binding and use
a distinct operation ID per intent. Retrying the original operation returns
its saved result. A conflicting payload fails. After retiring an old writer,
bind without a spec at a higher epoch and the observed revision. A bind
advances the revision. Other controls are `replace` (spec), `pause`,
`resume`, `resolveProposal` (matching `proposal_id` and boolean `accept`),
`achieve`, `reopen`, `clear`, and `seal`. A resume does not send a prompt.
The optional spec strings are `context`, `constraints`, and `how_to_verify`.

A bind taking over an unacknowledged terminal dispatch returns a compact
`recovery_only: true` snapshot. It retains the full dispatch, writer epoch,
revision, seal and goal identity, status and task reference. The proposal
fields carry its ID or null. This receipt reserves room to acknowledge even
when the task text is large. Read the current tasks snapshot for full content
before editing or reviewing. If recovery space runs out, reconcile manually.

For a single explicit turn send one trimmed text block via `session/prompt`.
Its `_meta.sudocode.hostManagedGoal` contains the binding, current
`writer_epoch`, `expected_native_revision`, `goal_id`, `not_after_ms` (Unix
milliseconds), `prompt_sha256` (lowercase SHA-256 of the exact UTF-8 text),
`egress_url` and an `execution` object. The latter contains the immutable
`dispatch_id`, `grant_id`, `run_id`, positive `prompt_seq` and original
`writer_epoch`. Only a paused goal without a blocking reason, proposal or
outstanding dispatch is eligible. Model completion pauses for host review.
Only the host can confirm achievement. There is no automatic next turn.

The relay listens on `http://127.0.0.1:PORT` at the exact model path
`/v1/chat/completions` or `/v1/messages`. Model and `/v1/tools` requests
carry the projected bearer or API key, `x-sudocode-dispatch-id` and
`x-sudocode-grant-id`. Model calls also supply `x-sudocode-call-id`,
`x-sudocode-attempt-id` and `x-sudocode-attempt: 1`. The controller checks
current authority and registers each attempt before sending upstream.
Only foreground `read_file` and `write_file` can request remote text file
access. Validate `{dispatch_id,grant_id,tool_call_id,name,arguments}` against
approved paths and permissions. Reply with `{content,is_error}`. There is no
local file fallback. Native tools are limited to `get_goal`, `update_goal`
and `TodoWrite` under the existing tool restrictions.

Read `_sudocode/session/tasks` with `sessionId`, `binding` and optionally
either `operation_id` or `dispatch_id`. The private snapshot exposes the
writer epoch, native revision, proposal, goal and requested or pending
dispatch. Issue `cancelDispatch` or `ackReceipt` through the control method
with the original `execution` and the current writer's credentials. An
early cancellation prevents delivery. A cancellation request is not proof
of termination. Verify the immutable identity, revisions, terminal status
and attempt count, persist the result and settle usage before acknowledging.
If the connection fails, query the original dispatch. Never replay an
uncertain model or file operation. Unknown results remain pending. When
storage cannot reserve terminal receipt space, new work is refused.

### Outstanding request attention (v1)

`initialize.result._meta.sudocode.attention.version = 1` advertises a read-only
projection of the live engine's request table. Query
`_sudocode/session/attention` with `{ "sessionId": "…" }`; updates arrive as
`_sudocode/session/attention_update` with `{ "sessionId": "…", "update": state }`.
Both return the same shape:

```json
{"revision": 3, "requests": [{"id": 7, "reason": "permission", "phase": "presented", "agent": null, "summary": "Bash · {\"command\":\"cargo check\"}"}]}
```

- IDs are unique within the live engine session, including cancelled turns.
  Revisions advance only when the projection changes. Scope caches to the actual
  connection/incarnation and session; discard them on disconnect or replacement.
- `reason` is `permission` or `question`; `phase` is `queued` or `presented`.
  Only one request can own the input surface. Queued requests remain visible but
  cannot be answered ahead of the presented request.
- `agent: null` identifies the current session. A child includes the runtime's
  existing `SubagentIdentity` (including `agent_id`, `name`, and `background`).
  This is runtime provenance, not an identity parsed from message text.
- Full details and answers use the existing permission/question RPCs.
  Permission `toolCall._meta.sudocode.attention.requestId` and question
  `requestId` correlate those RPCs with this list. Reading the list grants no
  authority to approve, answer, or cancel a peer.
- Answer, request cancellation, dropped request futures and session close remove
  the entry. Parent-turn completion or foreground cancellation retains requests
  owned by still-running detached children, including automatic background
  handoff; an idle parent can still present and answer them. Foreground execution
  and attention are separate facts: an idle parent with a waiting child is not a
  running model.
- Older agents or unavailable connections have unknown attention, not an empty
  request list. No output-timing or spinner heuristic substitutes for this data.

The direct A2A capability additionally advertises `directA2a.delivery = 1`.
`_sudocode/a2a/send` accepts optional `delivery: "steer" | "queue"`, matching the
model's `send` tool. Omission preserves the existing default. Neither option
cancels the recipient's turn or overrides its judgement about the message.
Eligible idle inputs already wake the engine; there is no `wake_if_idle` option.
Explicit human pause fences still apply. SDK callers specifying delivery must
negotiate this capability rather than silently dropping their chosen intent.
