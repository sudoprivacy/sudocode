# Native Codex attachment through the shared ACP bridge

This is the shared implementation contract. The
[source investigation and remaining handoff](codex-network-autojoin.md#reviewed-implementation-and-remaining-handoff)
distinguishes implemented components from composed-artifact and deployment
acceptance. Ownership below follows loaded native roots; retained inventory does
not establish frontend presence. This contract does not qualify an installation.

The intended user workflow is one machine setup followed by ordinary new or
resumed Codex sessions in any trusted workspace. No model prompt is needed to
join. Existing workspace instructions, approvals, model settings, Node ownership
and Agent credentials remain under their existing owners.

## Ownership and routing

Native Codex 0.163.0 starts an MCP process for each root. A real two-TUI test
shows that initialize has neither a thread ID nor `CODEX_THREAD_ID`; same-cwd
roots have identical startup contexts. Binding by cwd, inherited environment,
PID or a static profile therefore cannot distinguish these roots.

All global stdio entries connect to one authenticated loopback owner. Exclusive
TCP binding elects it; a private random token and the exact config hash prevent
an entry from adopting another configuration on that port. Each entry forwards
the standard MCP stream; it has no Agent receiver. The owner reuses
`connectCodex`, `connectScode`, `registerScodeMcpTools`, the direct A2A helpers and
the mailbox owner. There is one native observer and one
scode connection per Agent. No Nexus daemon, CA or credential issuer is added.

Inventory is read through the existing native proxy. A qualifying thread has
`threadSource=user`, `parentThreadId=null`, `ephemeral=false`,
`canAcceptDirectInput=true` and an idle/active status. Missing fields fail closed.
Subagents, guardian reviews and feature workers are excluded. `source=cli` is
not a root discriminator: actual CLI roots can report `source=vscode`.

The selected native endpoint must be discoverable through the shared native
proxy. An explicitly started private server does not qualify other launch modes.
The config initializer prepares commands without installing them; the separate
prepared-machine installer performs native preparation and registration readback.
The [SDK instructions](../../sdk/typescript/README.md#one-installation-command-for-a-prepared-machine)
own those steps and the cold-start/installation fixture variants. Qualify the
actual native package, launch mode and composed artifact before a live migration.

Tools select the binding using native host `_meta.threadId`, never a sender or
thread argument supplied to the tool. Each invocation refreshes native inventory
before selecting the authenticated connection, so a resumed root's first call
waits for its existing binding to load. This does not retry a task or send.
Real-native acceptance deliberately
passes a conflicting thread ID to `mcpServer/tool/call`; the host overwrites it
and each resulting native audit identifies the correct Agent. Outgoing command
audits retain that native-thread correlation. The shared send path keeps its
real output, policy, approvals, actor audit and conservative Unknown semantics.

Ownership follows **loaded native root runtimes**, including work that outlives
a frontend. This does not establish whether a TUI window is currently visible.
An unloaded root closes its owned scode; loading it again uses the saved profile.
After a native transport loss the owner retains each receiver and its ACP SID.
It reconnects to the configured server after the old proxy and its stdio have
closed. If cleanup exceeds the termination grace period, the owner observer
reports `waiting_for_proxy_exit` with the old PID. Calls refused while waiting
are `not_sent`; an RPC already in flight retains its unknown outcome.
On Windows each proxy starts in a private Job. Recovery requires confirmation
that the Job has no live processes. Owner shutdown joins the same cleanup.

After the last MCP frontend closes, the shared owner refreshes inventory and exits
only when no qualified root remains. Unavailable inventory keeps the owner
alive and tools unavailable; it does not establish that roots have exited.
It never stops the native server or the Nexus Node.

Each native frontend keeps its stdio MCP client across an owner restart. The
client authenticates a replacement against the original configuration and
registration, repeats MCP initialization, and checks the negotiated response
before forwarding new calls. A call that lost its response reports `unknown`.
Requests refused before forwarding report `not_submitted`. A changed handshake
(including a connection-specific presentation capability) requires fresh
frontend initialization. Closing the frontend cancels a pending reconnection.

On Windows, the owner is launched by a prepared current-user on-demand Task
Scheduler action. Actual native 0.163.0 field evidence showed the old detached
owner inside the first MCP's non-breakaway, kill-on-close Job; closing that
root terminated the shared owner while another qualified root and TUI remained
open. A detached Node child is therefore insufficient on this platform.
`--prepare-codex-owner` validates the same config and writes the reviewed action
plan; its returned registration command is an explicit machine-setup step.
The MCP entry may request that registered action once, then must authenticate
the real owner endpoint. A task-start reply alone is not readiness. Missing
preparation never selects the old child-spawn path. No task is registered from
an MCP call and no native Job containment is changed. Mac and Linux retain
their existing owner launch; all platforms share the same receiver, inventory,
actor audit, command policy and retirement implementation.

Windows acceptance must exercise actual registration, cold task launch,
first-frontend close with the second frontend still open, the surviving native
send/original SID and distinct inbound wake, then normal owner retirement
and removal of only the private test task. Source or scheduler command success
does not satisfy that installed-native acceptance. Registration and XML plans
are private machine state; upgrade/rollback waits for the selected owner to
exit and preserves every binding and ACP session.

## Existing enrollment capability

`enrollmentArgv` is an explicit operator-owned executable/argv, run without a
shell. Its stdin receives exactly one public claim:

```json
{
  "version": 1,
  "actor": "codex-<random 32 hex digits>",
  "operationId": "<stable UUID>",
  "threadId": "<native UUID>",
  "workspace": "<actual native absolute cwd>"
}
```

It returns one bounded JSON response, then exits:

```json
{"actor":"<same actor>","configFile":"<absolute private ACP profile>"}
```

Before any issuance is submitted it may instead return
`{"outcome":"not_submitted","detail":"..."}`. The bridge can then retry the
**same** saved actor/operation after a bounded delay, allowing an offline node
to recover automatically. `{"outcome":"unknown","detail":"..."}`, an untyped
failure, malformed response or a lost response requires operator recovery.
The adapter must never label a possibly submitted issuance `not_submitted`.

The adapter must use the installation's existing authenticated claim/issuance
authority. The adapter owns authorized enrollment, an explicitly selected Agent
context, and creation/persistence of that Agent's ACP session before returning.
Its profile contains the actual workspace, full scode argv and an **existing**
`acpSessionId`. It must not return Node or CA authority to the bridge. It must not
use `allow_existing`, silently rename/remint after an uncertain request, or treat
directory visibility as proof of successful issuance. Credential files remain
in the existing Agent credential store; the bridge persists only binding and
profile references.

Provisioning and attachment use one identity check. Require native host audit
v1, the intended Agent and ACP session, and the Node namespace root (`""`).
When advertised, `directA2a.nodeBinding` v1 supplies this evidence on session
creation or load by checking the actual executor against the Node. Failed or
absent evidence prevents admission. Only a legacy host uses a successful
audited `agent_list` as its identity check. The binding survives later directory
errors. A direct response with a mismatched actor or root fails audit.

Peer reception defaults to the configured exact-name allowlist, including when
the list is empty. For an explicitly selected network-wide installation,
`--init-codex --peer-policy node-namespace` admits untrusted peer data from that
verified Node namespace. It applies only after the actual owned session's
actor/SID/namespace audit succeeds. Under it the session negotiates no sender
list, so scode offers the unread frames of every sender in that namespace. An
offer stays bound to the owned session and its thread, keeps the same byte
bound, and is committed only by the model's ACK token. The policy does not
grant send/tool authority.
Other authenticated Agents in that namespace can then supply peer context;
this is not a claim that they share an owner or are online. Existing
configs keep their exact-name allowlists. Directory
visibility alone never enables the wider policy.

Legacy responses retain the equal-cwd requirement. A trusted operator can now
select an actor-private ACP workspace by additionally returning `workspaceBinding`:

```json
{"version":1,"actor":"<same actor>","operationId":"<same operation>","threadId":"<same native root>","nativeCanonicalWorkspace":"<original canonical native cwd>","acpCanonicalWorkspace":"<operator-selected canonical ACP cwd>"}
```

This object belongs **inside** the successful response's `workspaceBinding`
field. All six fields must match the original claim and actual profile. It is
a response from the installed trusted local operator, not a peer assertion or
a cryptographic attestation. The version-2 binding freezes both contexts and
the operator response. A changed operation, actor, thread, native cwd, ACP cwd
or ACP SID fails closed. Existing imported bindings retain their original
contexts. Neither form grants access to an additional directory.

### Shared operator adapter

`src/codexEnrollment.ts` implements the operator boundary. It uses the existing
Nexus `ZoneApiService/MintAgent` path through the Nexus operator CLI; it does
not contain a CA loader, signer, registry, Node installer or process owner.
The new **client** command can target an older daemon that implements MintAgent.
Do not substitute the legacy `auth mint` CLI: its peer search/offline fallback
is unsuitable for this exact-endpoint operation.

Prepare explicit Node-side policy using the operator CLI's
`nexus-agent-enroll --initialize --grant FILE --endpoint HTTPS_URI
--workspace-root DIRECTORY` command and the selected Box's `--data-dir`.
The [Nexus operator contract](https://github.com/nexi-lab/nexus-vfs/blob/main/docs/operator-agent-enrollment.md)
owns its Node identity/CA pins, workspace authorization and recovery semantics.
It issues nothing during preparation. Keep its grant and state in private
operator-controlled storage. A broader workspace subtree must be selected
explicitly; there is no implicit all-filesystem grant.

Then prepare the shared ACP adapter's private launch policy:

```text
scode-acp-bridge --init-codex-operator --config OPERATOR_POLICY
  --nexus-operator JSON_ARGV --scode-argv JSON_ARGV [--scode-env JSON_OBJECT]
```

`nexus-operator` names that exact operator-only executable and grant. The
`operator-agent-enrollment` build feature carries this entry without adding it
to the default daemon; CI publishes it separately under the unchanged size
caps. `scode-argv`
is the owner's complete selected scode command ending in `acp`, including its
normal approval/tool policy. Optional environment values select normal scode
configuration and the existing Node record; never put Node/CA private keys in
them. The output contains `enrollmentArgv` for `--init-codex`. These two
initializers prepare private configuration only; they do not issue credentials,
register global MCP configuration or restart Codex.

At runtime, the adapter reserves the original actor/op/grant before invoking
the Node client, creates an actor-private workspace with its own `agentName`,
creates and persists one real ACP SID, verifies the actor, SID and Node
namespace, and closes that creator before returning its profile.
The original native project's `agentName` is never overwritten. No native
project directory is added to the ACP session by default. Any delegated
project access needs a separate explicit owner policy.

Missing/invalid SDK policy is `not_submitted` before reservation. A nested
operator refusal is `not_submitted` too: the operator attests that it submitted
nothing, so the reservation is released and the same actor/operation runs
again once the node is reachable. A Node issuance that may have been sent
without a receipt (a crash or a lost reply) is Unknown and needs explicit
recovery of its original actor/op; it is never resubmitted.

Every stage after the reservation replays its durable record, so running the
same operation again resumes it: the Node operator replays a completed issuance
from its receipt, the workspace settings and profile are published once, and
the one persisted ACP SID is loaded again, never replaced by a second session.
A failure after issuance (the session cannot list agents yet, the scode child
fails) is therefore `resumable`: the binding stays pending and the same
operation runs again. The bridge does not auto-retry `recovery_required`
bindings.

The time limits keep that distinction. The Node operator command has 30 s to
answer; without an answer the issuance is Unknown. The stages after issuance
share 60 s, and the adapter reports their expiry as `resumable`, after at most
5 s for closing its scode. The bridge allows the whole adapter 100 s, so the
adapter's own limits expire first. A kill at the bridge's limit says nothing
about issuance and stays Unknown. Codex threads enroll one after another; a
pending one is retried after as long as its last attempt took, at least 2 s.

An operation is its claim and its workspace and, while it is in flight, the
Node operator command (`nexusArgv`) that may issue for it. The scode launch
policy in the operator record is not part of it. A completed operation replays
its result under any operator record, since nothing further is issued for it.

An actor's `profile.json` is its launch configuration: a ready binding reads it
at every connection and checks its ACP SID and workspace. Its launch fields
(`scodeArgv`, `env`, `startupTimeoutMs`, `closeTimeoutMs`) follow the operator
record, and its workspace, logs and ACP SID stay the operation's own. One
operator-side writer publishes it, at completion, at every completed replay and
on `--refresh-codex-profiles --config OPERATOR`, which republishes every
completed actor's profile and reports one JSON row per actor (`published`,
`unchanged`, `replaced`, `in_flight` or `refused`). A refresh writes profiles
only and issues nothing; a ready binding uses the new policy from its next
connection, and an operation in flight picks it up when it resumes. A profile
whose SID, workspace or logs differ from the operation's records is refused for
operator recovery.

An operation in flight under another Node operator command is
refused for operator recovery, because that command may have submitted it. A
reservation that records `grantSha256` instead (the hash of the whole operator
record) replays when completed and keeps that hash check while in flight.

`test/operatorEnrollmentIntegration.ts` covers actual subprocesses with protocol
fixtures. `NEXUS_OPERATOR_BIN` plus its SHA/source in the common native fixture
selects `test/nativeEnrollment.cjs`, which exercises the operator client against
a private real mTLS daemon, same-project distinct identities, original SID
reload and actual A2A. Mock passes do not establish this real-Node acceptance,
global installation or native Codex new/resume composition. Deployment still
requires the selected binaries, policy and sole-owner migration to be qualified.
The fixture adapter under `test/fixtures` contains no Node/issuer/credential and
cannot fulfill those deployment gates.

## Durable state and recovery

The version-2 private binding file `<threadId>.json` contains the original actor,
operation, origin, native workspace, canonical workspace and state. A ready row
also freezes its original ACP session ID and original/canonical ACP workspace,
plus the optional explicit operator `workspaceBinding` described above.
The original enrollment workspace
bytes stay unchanged; canonical filesystem resolution accepts aliases such as
macOS `/var` and `/private/var` across unload/resume. The frozen canonical path
also rejects an alias redirected to another workspace.
The shared inventory refresh applies the same workspace check to cached
connections before admitting another tool, not only during first attachment.
Older preview bindings require explicit operator migration after verifying the
original identity and both contexts; the bridge never guesses their original
SID or replaces their identity or enrollment operation. Changing a ready
profile's SID or redirecting its workspace is refused even for a cached
connection with the same actor.
A new random actor is independent of the native thread ID,
session ID and profile. The original claim is written and synced before invoking
the adapter. Atomic replacement publishes ready profile references. POSIX also
syncs the containing directory; this does not claim equivalent directory-sync
durability on Windows or power-loss acceptance.

| State | Meaning | Next action |
|---|---|---|
| pending | No completed enrollment: nothing issued (including a typed offline refusal), or an issued operation that resumes | Run the same actor/op again after a bounded delay |
| provisioning | Original operation saved; adapter may be in flight | No second operation |
| ready | Exact existing profile selected | Load its ACP session; never create a replacement |
| recovery_required | A Node issuance may have been sent without a receipt, or an owner stopped mid-provisioning | Operator resolves the original actor/op; no automatic retry or remint |

A restarted owner turns an interrupted provisioning record into
`recovery_required`. A failed ready profile keeps its actor/profile and reports
disconnected. `--recover-claude-binding SESSION_ID --config FILE` finishes the
original operation of a Claude Code session: the Node operator answers from its
receipt, and an operation it may have sent without one stays
`recovery_required`. An operation it never received is issued then, for the
first time. The read-only `scode://bridge/status` resource reports
`recovery-required` with that exact command, and the running bridge
attaches once it has succeeded. A previous bridge of the same session that was
still waiting for its adapter can also settle the record: its `pending` or
`ready` is adopted only for the original operation, actor, workspace and
any already frozen profile. The delivery journal stays with that identity.
A starting Claude bridge settles its own
session's record only, since the directory is shared. Refresh, unload/reload and restart do not replay sends. Logs and
status distinguish attachment from directory visibility; an unavailable native
inventory prevents tool admission. A wake error is reported as
`delivery_blocked`; its frames stay unread in scode's mailbox and a submitted
wake ID is never sent again.

Operators can sample an already listening owner with
`scode-acp-bridge --observe-codex-owner --config FILE`. The command authenticates
with the registered configuration and reads `scode://bridge/status` once.
The local handshake binds both sides to a frontend or observer role. An observer
has no tools and cannot hold the owner open. A frontend cannot read the shared
inventory. If the native proxy disconnects or listing loaded threads fails,
the observer reports `native_unavailable` even when there are no agent rows.
An empty list in that state gives no evidence that the owner can retire.
After a successful refresh the observer returns to `observing`.
Old handshakes are rejected, so use the running owner's package
for diagnosis during a migration. The observation names
each actor, thread, delivery state, verified receiver attachment, input owner and
running build when available. A stopped owner causes the command to exit with an
error. A receiver on an older owner can have unknown attachment or build.

`--recover-codex-binding THREAD_ID --config GLOBAL_FILE` finishes a thread's
original enrollment, whether or not the shared owner runs. It first completes
the operation through the configured adapter, unless a completed result
exists; an operation the Node operator never received is issued then, for the
first time. Then the one writer settles the binding after checking the saved
claim, workspace mapping, actor settings, profile and ACP session: the command
while it holds the owner's exclusive endpoint, or else the running owner. The
owner reads the local records of a loaded `recovery_required` thread every 5 s
and at every start, without contacting the Node, and logs an unchanged answer
once. The command reports `ready`, or `completed` if no owner has settled the
binding within 10 s. Conflicting fields leave the binding in its prior state.
Running it again verifies the ready binding without issuing credentials or
starting ACP. A `ready` binding is final: no writer can replace it with another
state.

A refused tool call names the command and its own thread, without local paths.
`--observe-codex-owner` prints the exact command as `recovery`.

The Codex window tells the user without a tool call. Setup installs a
`UserPromptSubmit` hook (`--codex-notice`) in `$CODEX_HOME/hooks.json`. For a
`recovery_required` thread it returns a `systemMessage`, which Codex shows below
the prompt: it starts no turn and does not enter the model's history. It shows
once per enrollment operation (`<threadId>.notice` beside the binding keeps the
operation ID). `pending` and `provisioning` show nothing, since they can still
finish. The hook reads local files only, and prints nothing for anything it
cannot read. Codex trusts a hook by its whole entry, timeout included, and its
position in the file, so the command names a script at a fixed path, an update rewrites only the
script, and a new hook goes last. An update does not put back a hook the user
removed. Codex skips an untrusted hook without waiting in `codex exec` and for
app-server clients; only its TUI asks. The notice is optional: when it cannot be
installed, setup says so and completes. Measured with native Codex 0.180.0 on
macOS, in its own process and through a shared app server.

On Windows Codex runs a hook in the session's shell, PowerShell or cmd, so the
command starts `cmd.exe` on a batch file, which reads the same in both. Batch
does not parse the input: it starts Node while any stuck thread has no
`.notice` file, and Node decides for the current one. Starting the shell takes
about 0.3 s, so on Windows the hook is a `Stop` hook: it runs after the reply
instead of delaying it. Its timeout is 60 s, because Codex shows an error when a
hook runs out of time and a first PowerShell start can be slow. An `async` hook is no alternative: native Codex 0.180.0
did not deliver its `systemMessage`.

When the issuer has already completed the original operation under a new
Node operator, `--original-grant FILE` lets the same command finish the SDK
stages of a held enrollment while the shared owner is stopped. Both SDK grants must select the same store.
The saved reservation authenticates the original grant (legacy hash or
recorded Node command). The current native operator must return its verified
offline receipt for that actor and operation. Only then can the SDK start or
load ACP using its existing enrollment stages. An already frozen binding
requires the full completed SDK records.

For an existing fixed-session Agent, prepare a private mapping document with
exactly `threadId`, `workspace` (native cwd), `actor`, `configFile` (existing ACP
profile), and `acpSessionId` (original SID). Run the common package's
`--bind-codex --config GLOBAL_FILE --binding MAPPING_FILE` while the global bridge
owner is stopped. This is an offline preparation operation: it starts neither
native nor ACP sessions, performs no enrollment, and returns
`prepared:true, startedAgent:false`. Its exclusive endpoint is the same one
used by the runtime, so it cannot prepare against a running global owner.

The profile may be the fixed-session entry's own config file. Of that file the
bridge takes the scode launch options (`scodeArgv`, `workspace`, `env`,
`acpSessionId`, `startupTimeoutMs`, `closeTimeoutMs`, `protocolLog`,
`stderrLog`); its other keys belong to the fixed-session entry.

An explicit existing mapping can retain deliberately different native and ACP
workspaces. Both canonical paths and the original ACP SID are frozen separately;
new enrollments still require their claimed native and ACP workspace to match.
The same actor cannot be assigned to two threads, and an existing row cannot be
overwritten, including by repeating an import. Preview-state recovery needs
separate operator verification; import never repairs or overwrites it.

Offline preparation does not prove the actor's current credentials or retire a
legacy receiver. At the coordinated window, let the previous fixed owner exit
naturally before the global owner loads its profile. The owner verifies the
actor, SID and Node namespace before allowing sends. Installing the global
entry by itself cannot retire a private
launch-time override or old receiver.

## Mailbox reception

Each owned scode negotiates [peer input version 3](peer-mailbox-delivery.md#scode-peerinput-version-3)
with delivery-bound frame receipts. A new attachment uses
[profile 2](peer-mailbox-delivery.md#attachment-profiles) and exposes only
`scode_agent_list` and `scode_send`. The SDK confirms a frame only after
matching complete, durable input in the bound native thread. A queued item
or an idle event alone leaves the frame unread. Existing profile 1 installations
also retain explicit recovery through `scode_inbox`.
The elected owner journals each wake slot before one ordinary native
`thread/queue/add` request. Complete queue/history observations, the unresolved
delay and the three-slot limit bound resubmission. It never starts an interrupted
queue. On unload or owner exit, it drains an ACK already in flight before
closing its ACP child.

The initializer writes `peerInputVersion: 3`, the marker of a mailbox profile.
Every entry that serves, observes, installs or changes the bridge refuses a
runtime file without that marker and prints how to replace the file. The
launcher of the ordinary Codex command reads only the native command and starts
from any runtime file of valid shape. The
[SDK instructions](../../sdk/typescript/README.md#global-native-codex-attachment)
give the message and the recovery. The default
peer policy admits the names in `--peers`. The SDK checks that scode confirmed
those names before opening the session. An empty list leaves every conversation
pending.

The installer checks connectivity to the stock app server and reports
`checkedAt: "attach"` and `a2aJourneyVerified: false`. At attachment,
`codexMailboxAdmission` checks the mailbox methods on that thread's
actual server. [Native admission](peer-mailbox-delivery.md#native-admission)
defines separate byte limits for MCP results and native queue submissions.
A long message can fit in one native input even when a manual inbox read
requires several windows.

The [native mailbox fixture](../../sdk/typescript/README.md#native-mailbox-presentation-fixture)
records actual PTY, native and scode evidence using a deterministic loopback
model endpoint. These measurements do not establish Node enrollment, installed
receiver ownership, semantic reading, or bilateral idle delivery.

## Validation and activation

`npm test` runs real proxy/ACP processes for root filtering, same-cwd identity
separation, unload/reload, owner restart, ambiguous enrollment, wrong-actor
rejection, original SID/workspace substitution refusal, offline import and owner
retirement, exact direct sends, absence of inner prompts and absence of retries.
Offline package tests verify exclusive private configuration and a global MCP
registration command without installing it.

`npm run test:codex-lifecycle -- --codex /absolute/native --output /private/evidence
--autojoin` uses two actual native TUIs in an isolated Codex home. Their normal
MCP startup elects one owner, creates two fixture-bound Agents, and routes real
native MCP calls independently with zero model requests. Use `--case
cancelled-resume` or `--case completed-resume` for retained-history acceptance.
`--mcp-context` separately records the bounded actual initialize context, without
reading credentials. A loopback mock supplies any explicit seed response.

Add `--managed-package-root /absolute/path/to/@openai/codex` to exercise the
official npm installation's ordinary daemon discovery. The same test first
prepares its private home through official start/stop, then launches ordinary
TUIs without a separately started server. It retains the original listener and
resume deadlines, configures and reads back a fixture-only one-second unload
delay, requires unload before actual resume, and verifies the bridge exits after
root retirement while the native daemon remains alive. The default test mode
continues to use an explicitly started isolated server. Neither mode selects a
production retirement policy or adopts a live daemon.

These tests do not establish authorized Node enrollment, real Node append or
cross-host receipt. Those require the supplied operator adapter and an exact
CLI/daemon pair on Mac and Windows. Keep active sessions and the shared Node
running until the migration coordinator announces a window. Preserve old
versioned files/configuration for rollback; never recreate a global resolver or
per-worktree scode launcher as part of this attachment work.
