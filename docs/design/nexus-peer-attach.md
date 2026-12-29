# Nexus peer attach: one peer namespace per machine

Status: in progress. S1 (rename), S2 (one peer namespace) and federated attach are implemented. S3, S4, S5 and S6 are designed but not built. The live coordination record for the nexus side is kept outside the repo.

## Goal

Every machine has exactly one place its agents meet. Agents on the same machine and agents on other machines are reached through the same `agent_list` and `send`. A session attaches to that place without hand-set environment variables or restarts.

Target topology:
- One Nexus node per machine. The Windows node is the only data voter; the macOS node joins as a learner.
- Four agents (two Codex-driven sessions plus two interactive `scode` sessions) share one namespace.

## Where a session's peers are

The peer store depends on one durable fact: whether the machine publishes a node record (`<home>/.nexus/run/node.json`). The node owner writes it; `scode` only reads it.

| Machine state | Peer store | When the store is unusable |
|---|---|---|
| No node record | Same-machine pair root on disk (`local_pair_root()`) | n/a |
| Node record present | The machine's node | A2A reports the actual cause while ordinary standalone work remains usable. Never falls back to disk. |

`engine_host::peer::attach` is the only place this decision is made. The session build uses it for:
- the system-prompt identity section;
- the tool scope, so that `send` and `agent_list` see one mailbox;
- the host shell's single receiver.
- the authenticated filesystem for Nexus model mounts. A `nexus:///mount`
  provider route sends model writes through the node's existing
  hooks. Local workspace files and history keep their local filesystem.

A co-hosted agent never calls it, because its daemon injects the mailbox it lives in.

Use the bare `name` from `agent_list` as `send.to`. Internal navigator rows keep a separate display label. A direct send rejects namespace qualifiers, path separators, control characters, trailing dots, outer whitespace and the broadcast selector inside a name. Literal dots within a name and Unicode characters round-trip unchanged. A peer and a saved task with the same address are ambiguous.

## Federated attach

The node owner's bring-up publishes `<home>/.nexus/run/node.json` atomically once the node's TLS listener, agent authentication and subtree mounts are verified. `<home>` is `HOME`, else `USERPROFILE` (`runtime::user_paths::home_dir`). There is no other switch: no environment variable, no working-directory lookup, no per-agent override.

| Field | Meaning |
|---|---|
| `version` | `1` for existing nodes. The isolated VFS peer stream experiment uses `2` with the storage declaration below. |
| `peer_storage` | Omit for version 1. Version 2 requires exactly `vfs-stream-v1`. |
| `endpoint` | `host:port` dialled over mTLS; no scheme. |
| `agents_dir` | Absolute directory holding one credential bundle per agent name. |
| `role`, `zone` | The node's deployment role and zone; `scode` does not read them. |

Version 2 requires a keep-forever WAL for every pair. A new contact can
stay offline while old frames move to cold storage. Budget for growth of
both the history and its request index. A bounded legacy stream requires
offline import into a fresh destination before activation. An empty tail
alone cannot establish the storage policy. A retention conflict refuses
the send without retrying or changing the old stream.

A session selects its namespace as its own resolved agent name (the `agentName`
setting, else the name derived from its workspace). A present record retains a
node binding even when configuration or credentials cannot yet be loaded:

1. The binding resolves `<agents_dir>/<name>/credential.json`. Its manifest,
   certificate and key must match that Agent and the configured node trust.
2. Tools, the original receiver and configured Nexus model mounts obtain the
   same actual authenticated backend. Client construction is lazy; startup does
   not probe `/agents` or require a network handshake.
3. The existing receiver retries presence, local binding resolution and node IO.
   Preparing a previously missing bundle can make that same receiver usable.
   An ordinary HTTP model and workspace work do not depend on those attempts.

Failures retain their specific cause in status and tool results. A malformed
record, unsupported version, invalid endpoint/directory, missing bundle or
identity mismatch leaves the selected node unavailable rather than stopping an
ordinary standalone session or selecting disk. An explicitly Nexus-mounted
model still needs that node's authenticated filesystem.

Credentials are issued by the node owner; `scode` holds no CA or signing key.
When the user selected shared mode and this OS user owns the registered local
Box named by the record, an interactive or ACP session asks that Box to issue
its own Agent the first time it attaches without a credential. The session
starts pending and the issuance runs in the background; its tools and receiver
pick the credential up when it lands. It runs the Box's pinned Node executable,
whose online `auth mint` goes to the Box's loopback listener under an owner
lock and never uses `--allow-existing`. Only the name derived from the
workspace's own path joins, automatically or through `scode setup --mode
shared`; a configured `agentName`, including one inherited from the user's
settings, and a directory whose settings are the user's own (the home
directory by default) are never claimed by scode. A name already
claimed elsewhere is refused by Nexus, which then writes nothing. While an
issuance runs, a `.joining-<name>` marker beside the bundle keeps every session
from using it; sessions check it after reading the bundle and again before
dialling. The credential is accepted with the Node's online receipt and a
manifest naming that Agent; an explicit offline signature is never kept. An
issuance that cannot confirm itself (it timed out, its receipt was unfamiliar,
or its session quit first and left the marker) is settled by the Node's own
`auth list`. A listed Agent is kept only if its bundle is this Box's own
credential for it, issued during that issuance: the Box's CA, a certificate
for `nexus://agent/<name>` and a key. A listed Agent without one is set aside,
and only the node owner can issue the name again (`auth mint --allow-existing`;
revoking never frees a name). An unlisted one is set aside and issued again.
Set aside means moved to `.unconfirmed-<name>-<time>`, or, if it cannot be
moved, left blocked by the marker; it is never used. While the Node cannot be
asked, the bundle stays unused. A fresh leftover marker first gets the
issuance's own time bound, in case the Node child of a session that quit is
still writing.
Any other node, a stopped Box or a refusal leaves the binding pending with that
cause, the outcome of the join, and the recovery.

Shared mode is the owner's one consent for every workspace. A verified sender
on this Node therefore means "a session of the Node owner's OS user", not an
Agent the owner admitted individually: a freshly cloned repository's session
is verified as that workspace's own Agent too. Peers treat message contents as
untrusted data either way. Each workspace keeps its identity on the Node;
retiring one is the node owner's `auth revoke --agent` operation, which leaves
the name taken.

Namespace selection, including the pending binding, is cached per Agent for the
process lifetime. Tools and receiver therefore cannot select different stores.
Local configuration can be retried, but a constructed client's credentials stay
fixed; rotation or client replacement is a separate operation. A process that
selected disk requires an explicit handoff/restart to select node. The
[standalone session contract](../usage.md#standalone-sessions-and-the-local-nexus-node)
documents these limits and receiver status. Cohost keeps its injected services.

### VFS peer streams on an isolated node

The paired integration build links both hosts to the same candidate Nexus
VFS source. Keep the experiment off for deployed nodes. A version 1 record
always selects the existing reader registers, even if the experiment is on.
A version 2 record requires both the owner's storage declaration and the
client's `experimental.vfsPeerStreams` opt-in. Older clients reject version 2.
An unsupported combination retains the node namespace and reports an error.
An unavailable node, a missing register or a newer daemon version cannot
select a new storage contract.

The host pins the storage choice before resolving the agent credential.
When a missing credential arrives, the original session can start receiving
and sending on that same binding. If the storage choice changes while it
waits, it refuses the new record. Stop all attached processes before any
planned conversion. A connected client does not watch the record for edits.

On a fresh stream namespace, the native REPL and ACP peer offers use the
same authenticated receiver. The node holds the consumption position for
each participant on `/conversations/<cid>/transcript`. Retrying the original
ticket with the same actor and bytes returns its original offset while the
receipt is retained. If the receipt has expired, the [outbox stops automatic
retry and reports an unknown outcome](peer-mailbox-delivery.md#outbound-writes-during-migration).
The receiver can offer the same input again until a matching receipt commits.
Reopening the session can therefore recover from an interrupted presentation.
An acknowledgement only advances that consumer. A reply needs a separate send.

The node record describes an already prepared namespace. Publishing it does
not import any history. Never point version 2 at a directory of legacy
transcripts. A migration needs a frozen source, verified identities, both
read positions, outstanding send reconciliation and an isolated destination.
Check every participant and every writer before admitting traffic. After a
new append or commit, reverting the record alone cannot recover the previous
store. The release pin, disk-only sessions, daemon-injected cohost mailboxes
and the attachment profile version are separate from this experiment.

## Rename (S1)

`KernelFsBackend::rename` and `NexusVfsFsBackend::rename` call the node's own `sys_rename` / gRPC `Rename`.
- A file is replaced in one step.
- The node refuses streams, pipes and cross-mount moves, and the refusal is returned unchanged. Nothing is emulated with copy + delete, because that would silently turn a DT_STREAM into a regular file.
- `NexusVfsFsBackend::write_atomic` is a direct write, because the node's `sys_write` already replaces the object in one call.

## Receiver ownership

Native delivery uses the mailbox poller. ACP peer offers read through the
same `MailboxReceiver` contract. Each host retains unconsumed input for
redelivery. The register details in this section and S6 describe the
existing version 1 and disk paths.

- **Disk.** `StdFsBackend::try_lock` takes an OS file lock that is released only when its handle closes. Its renewal always succeeds.
  - A frozen holder keeps the lock, so there is no handoff and the cursor can't move backwards.
  - Handoff happens only when the holder exits, and a dead process can't write.
  - The one premise is that a held `.lock` file is never unlinked or replaced while held. S3 depends on this.
- **Node.** The lock is a renewable lease.
  - A renewal thread independent of the sink keeps a hung-but-alive holder alive, so a slow model turn never causes a handoff.
  - A whole-process freeze longer than the lease can hand off. That opens the window S6 closes.
- **One receiver per agent.** A receiver tails nothing until it holds its agent's receiver seat, `agents/<name>/receiver.lock`, taken with `FsBackend::try_lock` on the same backend as the conversations.
  - Until then it stands by and retries once per discovery interval, so a second instance of the agent takes over when the first stops, resuming at the read position.
  - Losing the seat stops every tail before the receiver stands by again.
  - The seat is the receiver's only lease: every tail reads and commits under it, so an agent costs one renewal however many conversations it tails. Each conversation's register is fenced by its own conditional write, so a previous holder can't move a read position back. A batch in delivery while the seat changes hands is delivered again by the new holder.
  - On the node the seat is unique only within one machine until nexus routes locks by zone (N1).
  - `/status` and ACP's `_meta.sudocode.peer` report the agent, its namespace and whether this process is receiving, standing by, or running no receiver.
  - An ACP process runs one receiver per agent it serves, on the mailbox that agent's tools send through: the hosted agent's, else the namespace the session attached to, which is the pair root when the machine has no node. A message goes to a session of the agent it was sent to, rebinding to another session of that agent if the first closes; the receiver stops, freeing the seat, once no session of the agent is left.
  - The REPL and ACP sessions run a received message as a turn as soon as the session is idle; the peer status's `delivery` field is `automatic`. Until its turn has run, a message stays unread.

## Cursor fencing (S6)

`runtime/src/cursor_fence.rs` owns claim epochs, conditional commits and
uncertain-outcome readback. Cohost and standalone use that implementation through
`FsBackend`. Nexus owns the [conditional file pair and protected-record
admission](https://github.com/nexi-lab/nexus-vfs/blob/main/docs/conditional-content.md).

```
FsBackend::read_versioned(path) -> io::Result<Option<(Vec<u8>, VersionToken)>>
FsBackend::write_if_version(path, expected: Option<&VersionToken>, data) -> io::Result<WriteOutcome>
WriteOutcome = Committed(VersionToken) | Conflict { current: Option<VersionToken> } | Unknown
```

### One register at its existing path

The conversation's reader position remains at
`/conversations/<cid>/readers/<agent>`, addressed through the existing path
convention. Its record contains the committed `read_offset`, claim identity and
`epoch`. The backend lock owns lease timing and process liveness. The conversation
body, both Agent indexes and their links keep their storage contract.

The owning runtime service qualifies storage and consumer versions, retires old
consumers and adopts the existing record into Nexus's protected write policy.
Adoption preserves the exact committed position and enables its revision and
write policy atomically. The resolved conversation zone owns both the record and
its policy. Scope authorization and zone projection continue to apply to the
same path on every alias and device.

### Claim and commit

1. Under the Agent's receiver seat, read the conversation's committed record
   and opaque version together.
2. Conditionally claim that same record with the next epoch, a fresh claim
   identity and the unchanged position. A verified committed claim permits
   delivery. An uncertain result is settled by reading back that exact claim.
3. Commit each durably accepted batch with the last committed version. A conflict
   leaves delivery pending and requires a fresh claim; an uncertain result is
   settled against the exact claim and position. Epoch exhaustion returns an
   error before writing.

Native storage uses its process-lifetime OS lock and plain atomic replacement at
the same path. A protected Nexus record uses conditional replacement; ordinary
legacy mutations are refused by storage. The owning service admits each binding
according to its storage guarantee before starting a receiver.

`PeerStatus.cursor`, the `/status` Cursor line and ACP
`_meta.sudocode.peer.cursor` report the claimed backend guarantee: `fenced` for
process-lifetime exclusion, `fenced_cas` for conditional fencing,
`at_least_once` for the weaker lease-only storage, or `none` before a claim.
These values describe storage protection. Consumer acknowledgement separately
governs accepted messages and their side effects.

## Disk → node switch (S3)

A one-time, explicit operation per machine:

1. **Version gate.** Refuse while older `scode` processes are running.
2. **Fence.** Take the leaf fence lock on the disk root, then try-lock every Agent's `receiver.lock` under it. If any is held, refuse; never move a held lock file.
3. **Record the fact.** Write the durable "node enabled" fact.
4. **Archive.** Move the disk root aside read-only and leave a placeholder file at its path, so an un-upgraded binary fails loudly instead of writing to a namespace nobody reads.
5. **Drain.** A node-mode session drains its archived disk inbox once, within a bound, at-least-once. Unread messages are reported. Undelivered messages are never classified as abandoned.

Streams are never migrated. Native rename refuses them, and the node re-stamps `from` with the writer's identity. Archived history stays readable on disk.

## Attaching to the loopback node (S4) — open decision

The supervisor runs `serve-local` with Open auth on a private loopback port. Its capability channel is documented as carrying "capability calls, never kernel credentials". With Open auth, the node address is itself a credential.

| Option | How | Trade-off |
|---|---|---|
| (a), recommended | `service.attach` returns the node endpoint, only when `role=none` | Any local process can already reach that port, so this does not weaken the current posture. The capability documentation must name the exception. |
| (b) | Mailbox operations go through the supervisor as a `mailbox.*` capability domain | The boundary stays intact, but every operation adds an HTTP hop and blocking tails must be built in the supervisor. |

## Certificates (S5)

When `role` is founder or joiner, the agent certificate is checked before dialing. The certificate's subject alternative name must equal the resolved agent name, the certificate must chain to the cluster CA, it must not have expired, and the key must match. Each failure has its own explicit error.

Re-minting is never done implicitly. `allow_existing` is an administrator recovery tool, and an uncertain mint result is an error plus a manual runbook.

## Nexus dependencies

| Item | What | Blocks |
|---|---|---|
| N1 | Route VFS locks by mount/zone | Cross-machine uniqueness of the receiver lease |
| N2 | Storage-level conditional write. A failed attempt leaves visible content unchanged, and the storage returns the token. | S6 on the node |
| N3 | CSR + idempotent mint | Retrying an uncertain mint |
| N4 / N5 | Node / agent certificate renewal | Long-lived federation |
| N6 | Identity-provisioning injection for co-hosted agents | Co-hosted agents and CLI sessions sharing one identity across machines |

The learner bootstrap uses existing commands:
1. `enroll`
2. `offline join --as learner` on the whole-zone mount
3. A daemon resume, which restores the `/agents`, `/conversations` and `/sessions` subtrees.

Membership is verified against the real ConfState, including that a restart does not promote the learner.

## Out of scope this round

- Certificate renewal.
- Importing disk messages into the node.
- Exactly-once delivery to the sink.
- Cross-machine receiver uniqueness before N1.
- A node-side conditional cursor before N2.
