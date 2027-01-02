# Peer reception: mailbox offers through each client's input queue

A peer message enters the receiving agent's own input queue, the one human
input uses, as scode's own sessions receive it. The model decides whether and
how to answer, and only its own send reaches the peer. Delivery into a queue
does not retire a frame. The receiver must return a token bound to the exact
frame. Codex and Claude Code can return that token from verified durable
session input. Prior installations keep their explicit recovery path.

## Attachment profiles

The private Codex or Claude Code autojoin file selects one contract at startup.
It also determines which tools Codex setup can approve. Both profiles use ACP
`peerInput` version 3, the original actor and session binding, the same wake
journal, and the same verified host receipts.

| File version | Model tools | When the offer lacks verifiable body metadata |
|---|---|---|
| 2, new setups | `scode_agent_list`, `scode_send` | Keep the frame unread and report `mailbox_recovery_required` before logging any submission or presenting any manual instructions. |
| 1, existing setups | The same two tools plus `scode_inbox` | Retain the original window and explicit acknowledgement path. |

A caller cannot request the recovery tool by adding a thread ID, token or
role to a tool call. The version comes from the host's private configuration.
Updating an installed bridge preserves that version. Each bridge opens the
original session's input history. Incomplete or ambiguous history cannot
supply missing evidence. An automatic submission already made still counts
toward its budget.

Setup and update check that each managed attachment still points at its
original sessions directory and the operator in its config root. A move
may replace the bridge program. It preserves the profile version, audit
location, binding and receipt history. The setup report names the tools
selected by that file. A running session can still have the previous set
until it restarts.

Before switching an existing private profile from 1 to 2, finish any manual
windows on the original attachment and let the host drain queued inputs.
Stop the attachment, keep a private copy of its configuration, then change
only its top-level `version` to 2. Keep Codex's `peerInputVersion` at 3.
Resume the original session and check its tools and a complete host receipt.
If the Claude hook encounters an old manual presentation during the switch,
it reports `mailbox_recovery_required` before claiming or printing that
presentation. Stop the attachment before restoring the previous profile
and handling the remaining delivery there.

For a blocked delivery, check the owning Codex bridge's status or the Claude
bridge status resource. Verify that the owned scode supplies structured
body or window metadata and that the native input history is accessible.
Restore the compatible producer or history and let the same receiver
reconcile its unread head. If manual recovery is needed, stop the owning
attachment and use a version 1 recovery profile with the same bindings and
state directory. Never start two owners, edit the journal, or resend the
original message to clear a blocked delivery. A completed ACK retires only
the original frame. Only a new send can wake its sender.

## Delivery into host sessions

| Client | Delivery into its input queue | Acknowledgement |
|---|---|---|
| scode session | the session's input queue, as `InputSource::Peer` | the session commits on consumption |
| Codex thread | bounded peer input via `thread/queue/add` or a targeted `turn/steer` | complete native input, or explicit `scode_inbox({ack})` in profile 1 |
| Claude Code session | a spool entry carrying the offer, handed to the session by its `FileChanged` hook | complete native input, or explicit `scode_inbox({ack})` in profile 1 |

The Codex and Claude Code attachments share this document's offer, token,
acknowledgement and budget contracts. Every delivery is a numbered submission,
recorded before it is sent, against a fixed budget. The native methods used
are part of the stock app-server API and of Claude Code's hook contract;
each attachment admits a thread or session as [Native admission](#native-admission)
describes.

## Roles

| Component | Holds | Does |
|---|---|---|
| Nexus mailbox | Conversation transcripts and each participant's durable position | Stores messages and conditionally advances consumption under the Agent's receiver lease |
| Owned scode session | The mailbox reader, its credentials and the Agent's acknowledgement key | Offers whole frames, verifies acknowledgement tokens and commits contiguous prefixes. Starts no turn (`peerInput` version 3) |
| Codex attachment (shared owner) | Per bound thread: the binding and its delivery submission log | Submits budgeted deliveries into the thread's queue; verifies native history and commits the frame |
| Claude Code bridge | Per session: the binding, its delivery submission log and its spool | Appends budgeted deliveries to the spool; verifies the session transcript and commits the frame |
| Native Codex / Claude Code | The thread or session, its turns and its input queue | Runs the thread or session |

## Cohost control

`nexusd-cohost` supplies the embedded SudoCode runtime to
`nexus_cluster::service_decls`. The cluster retains its managed child
profile checks and the authenticated authority for revocable ACP control.
Only the original host can decide a pending request. Sending text between
the same two actors leaves the request pending. Revocation closes the
request and leaves the ordinary transcript intact.

## Outbound writes during migration

Nexus A2A defines the message encoding. The runtime re-exports
`a2a::PeerEnvelope` as `MailboxEnvelope` and `a2a::PeerDeliveryMode` as
`InputDelivery`. JSONL adds a newline to the same bytes. Both the history
view and the delivery reader decode each original line. Neither substitutes
text for an invalid UTF-8 sequence. Keep field order and the omission of
default values stable because the delivery ID covers the encoded envelope.

Rust callers use `runtime::agent_mailbox::to_prompt(&envelope, verified)`
in place of the former envelope method. Only the receiving host supplies
`verified` and decides how to render a message. This does not change ACP
or add a model tool.

Nexus A2A's `ConversationLayout` validates both names, derives one address
for the pair and publishes the transcript after both contact indexes.
If the second index fails, either participant can finish setup on retry.
The receiver can see a contact before any message exists. It derives the
transcript from the pair and treats the contact as a discovery hint.
The host backend supplies its namespace and storage operations. On disk,
concurrent setup creates the log exclusively and reuses an existing
regular file without truncating a first append.

The model makes one `send` call. ACP and native tools both use the runtime
mailbox. For an ordinary peer message the sender stamps one timestamp and one
send ID before encoding the frame. The selected backend determines the write
protocol before submission.

| Local pending record | Retry rule |
|---|---|
| No backend resolved | Bind the path and protocol before the first write. |
| Legacy envelope | Use the existing reconciliation path on a legacy backend only. |
| Fresh stream send queued offline | Reserve a local outbox name. After reconnecting, bind the first observed stream tail and fresh nonce once, under the local queue lock. |
| Submitted stream request | Reuse the stored frame bytes and issued ID on the same transcript with the same sender. Only a VFS receipt confirms the append, including offset zero. |

### Reconciling a frozen legacy outbox

After a successful offline pair restore, keep both stores isolated. Preserve
the original outboxes. On a staging copy from the same namespace, call
`SendOutbox::reconcile_restored` with the original sender's authenticated
embedded backend and the peer name. This explicit step can settle a lost
legacy reply without submitting a write to either transcript.

The check examines only the oldest pending send to that peer. It looks up
the writer's receipt in the restored WAL and checks the frame at that exact
offset against the queued envelope, including its timestamp. A match returns
the send ID and records the normal delivered report with the original
attempt count. Repeat for the next head only after a match. No reader
position advances. A send may have reached the WAL and still be unread.

`None` leaves any remaining work pending. A missing receipt cannot justify
a resend. A changed message, a wrong identity or a read error stops the
check. Reconcile every unresolved entry before admitting traffic. Keep
keyed and never-submitted entries on their original recovery paths. The
normal retry worker cannot use this offline step to cross protocols.

### Retry order and recovery

Before the first keyed call, the outbox stores the exact frame and its
VFS ticket. The local reservation stays the same for reporting even if
the sender was offline at creation. A caller-supplied ID is always opaque
to the mailbox. Reopening or retrying never replaces an existing wire ID.
The lock covers local file transitions and is released before each RPC.
Two sessions may have observed the same pending send before either received
a reply. A retry can update only the request it observed. A successful
receipt for the exact request can still settle it after another timeout.
A late timeout or expiry cannot recreate an entry, replace a newer request
or overwrite a result that another session already reported.

Pending records in one sender's local outbox carry their insertion order.
Admission and retry read the same locked snapshot. A send to a peer with
an unresolved predecessor waits without spending an append attempt. A
fresh nonce gets its wire ticket only at the head. Other peers can still
send. No outbox file lock spans a network request. The sequence can restart
when the outbox drains. It has no role in the VFS transcript order.

Each send resolves the connection once. It uses that connection to retry
older sends to the same peer, append the new message and classify failures.
An independent retry pass resolves only if it has work. Replacing the
connection invalidates cached contact provisioning. The replacement must
still address the same namespace. This does not migrate outstanding sends
or consumer positions between stores.

Records written before this change form a prefix in their historical
order. Their original same-second order cannot be reconstructed. Drain
the queue before rolling back to a version with a strict older decoder.
Only regular `.json` files participate. A non-regular entry with that
extension, a failed inspection or an invalid record prevents a complete
snapshot. Staging files ending in `.json.tmp` are outside the queue.
Assigned sequence numbers must be positive and unique, with gaps allowed.
On recovery, the VFS ticket of a submitted offline reservation must carry
its original nonce. A caller-supplied opaque ID has no reservation.
An inconsistent snapshot blocks admission and retry for that outbox.
Sending health reports `fail` with an unknown count and age. Receiving
health is independent. Restoring the original records allows the next
scan to proceed without replacing a request or discarding an older one.
An unknown outcome can still represent a late commit. Local scheduling
does not impose a total order across machines or concurrent legacy calls.

The sender first replaces the pending file with the small final report,
then moves that report to the existing `settled/` directory. After an
interruption, a report in either place is ready for collection. It carries
no payload to retransmit. Sessions sharing the outbox serialize collection.
An exit after collection can still lose the on-screen notification. The
authoritative append and consumption records remain in VFS.

If VFS explicitly reports `StreamReceiptExpired`, retire the queued
request and report delivery unknown. Never sample a new tail, mint a
replacement ID or retry as a plain append. Receipt retirement cannot
prove that an earlier submission failed. A lost transport reply without
this verdict may still be retried with the exact request.

An unsupported or refused keyed write cannot fall through to plain append.
A lost reply leaves delivery unknown. A different protocol, actor or path
holds a keyed record until recovery or expiry. Expiry in that state reports
unknown and gives no instruction to resend. Older readers require the legacy
envelope field and skip newer records they cannot interpret. Pending sends
remain in the existing local outbox during a link outage. VFS alone retains
the durable record of successful keyed writes.

Each broadcast recipient gets an independent send ID. The sender resolves
the directory before writing and stops at the first error. The error
names the affected recipient, preserves the storage or retry diagnostic
and separates confirmed appends from addresses still untried. A confirmed
append proves storage only. Repeating the broadcast would issue fresh IDs
to every recipient. Send individually to the untried addresses and let
the host retry any queued request with its original ID. A lost bridge
response leaves the outcome unknown even if the host wrote some messages.

The [node record and client opt-in](nexus-peer-attach.md#vfs-peer-streams-on-an-isolated-node)
select the storage contract for both sending and receiving. The attachment
profile independently selects the host's recovery tools. Changing a profile
does not convert the mailbox.

This candidate needs the paired VFS source to build. The released dependency
pin lacks the stream receipt and receiver APIs. Keep the stream experiment
on isolated nodes until a compatible release is qualified, old writers have
drained and legacy history has been reconciled. An append receipt proves
storage only. The host must independently confirm consumption.

For a frozen legacy VFS pair, Nexus A2A's `FrozenStream::capture` takes
the two reader contexts and an independently established tail. It reads
the old evidence under each original identity. The host supplies no file
names for progress or recent deliveries. The migration test feeds it a real
native commit, a pull acknowledgement, a retransmission and a pending send.
It checks the two positions against the unique sends after closing the
source. With the test-only `a2a_restore` cfg and the stream experiment
enabled, the same test restores that capture twice to an isolated Raft
WAL. The cohost retries the outstanding send using its original ID.
A replacement receiver must read the same input with the same delivery
identity before it can commit. A subsequent restore must refuse to move
either reader backwards. This offline check grants no authority to
switch a live mailbox or promote unauthenticated history.

## One receiving instance for push and pull

The native worker and the ACP offer loop acquire the same kind of
`MailboxReceiver`. It owns the receiving right through discovery, delivery
and commit. The background worker shares that instance with all its tails.
Each tail rechecks it before entering the consumer, including after waiting
for another offer to finish. Loss of ownership stops further handoffs.

On a legacy mailbox, a new contact link can arrive before the transcript.
Native discovery, ACP inventory and pending-message scans defer that contact
if the first lookup of its canonical transcript returns `NotFound`. Other
contacts remain eligible. The next scan checks again. A successful lookup
avoids repeated metadata calls on the same connection. It confers no
write authority and cannot replace the sender's check of both links.
Permission errors, transport failures and reader errors still surface.
Durable streams use the receiver service's existing missing-head result.

If a native consumer is still running, a successor waits for its answer.
If it unwinds before answering, the interrupted offer becomes eligible for
retry. The next discovery pass replaces only workers that have exited.
It keeps the same receiver and leaves other contacts running. A failure
to start one worker also waits for the next discovery pass.

Within this process, the mailbox remembers earlier acceptances in the
same uncommitted batch. After a process exit, delivery resumes from durable
progress. A host that performed a side effect before confirming an input
must tolerate seeing that input again.

The stream adapter keeps each participant's position on the transcript.
Both push and pull take the same authenticated head and commit the same
proof. Neither needs a separate register or a history of recent send IDs.
Nexus returns the half-open interval and a local receipt for each delivery.
The host passes both back unchanged after consumption. Nexus checks the
receipt and both bounds against the retained head. A replacement receiver
must read again and match the stable delivery identity against host evidence.
Even an identical frame at the same position has a fresh local receipt.
The receipt never enters the journal, ACP token or model input.

For byte logs, Nexus A2A owns the legacy register format, conditional
claims, commit reconciliation and the native receiver's best-effort
history of recent sends. The runtime supplies filesystem operations and
confirms the receiver lease. A present JSON register must include its
offset and contain only recognized fields, just as for offline import.
Invalid records stop the claim without overwriting progress. A missing or
empty legacy register still represents an uninitialized reader. The old
history write is separate from the position update and cannot guarantee
deduplication across a crash.

Native push and ACP use one VFS wait for contact discovery and the
streams observed empty in the scan. The wait checks for changes across
registration and carries no message bytes or commit authority. A hint,
timeout or failed wait leads to another scan. An incompatible head holds
only that contact. A new owner must recover the durable position before
accepting more input.

The remote A2A service defines the receiver lifetime. A claim names that
exact interval so that an older client cannot keep using a shorter grant.
The current lease is 30 seconds. The worker renews every 15 seconds from
the start of the previous request. After 20 seconds without fresh proof
this host stops using the seat. An unconfirmed renewal invalidates it
immediately. A standby waits for the authority to grant ownership and
never takes over based on its local clock. No release is forced on a crash.

At the pending-proof limit, keep previously offered inputs available and
defer new contacts. If the inbox has room but the service reports
`pending_limit`, the inbox returns `Lost`. Release that receiver, acquire
a new one and check the durable position against host history. The reader
and the service must both support this response before cutover.

## Engine-owned ACP input

The default ACP receiver takes its identity from the mailbox record.
Two byte-identical legacy records at different positions enter as two inputs.
Retries of one record reuse the same engine admission while the session lives.
The session keys admissions by input source and client ID. A human may submit
and recall a draft with the same ID without taking ownership of a peer input.

Peer and completion delivery share one wait inside the adapter. The waiter
subscribes before admission and ignores older queue revisions. Once the input
leaves the pending set, the adapter asks the same engine to check the existing
admission. The engine records consumption there only on a matching
`InputCommitted` callback. This check adds no model tool or ACP wire action.
A missing match leaves delivery unconfirmed.

### Recovery after session storage and before mailbox commit

The engine writes the session ID and opaque mailbox delivery ID in the same
input as the peer prompt. They stay out of model text. A cold load of that
session can return the existing `InputCommitted` event without a second
prompt append or model call. The original input must have peer origin and
the full current rendering must equal both the stored display and a complete
text block in the actual user message. An ambiguous match or a storage
error leaves the record unconfirmed. A fork has its own session ID.

The shared session log indexes original message records and its initial
history, including messages outside the active view. A later projection
cannot introduce a receipt. Legacy sessions check the live view for a
candidate and reload the persisted transcript to confirm a hit. If an
older build discarded the metadata or legacy compaction removed the
message, the input may be delivered again. This adds no mailbox file,
separate persistent deduplication table or new model operation.

The queue isolates a recoverable peer input from unrelated initial inputs.
Steering checks each input separately. A recovered input can still generate
host notifications. Recognition proves durable input, never a model response,
completion of a task or exactly-once effects.

## Native CLI after a failed turn

The initial peer input and its receipt stay together in the existing input
queue until terminal handling. A provider failure after prompt persistence
puts the input back at the front of the paused queue. The poller still owns
the same outstanding handoff. It cannot start another turn for that record
while the queue is paused. Esc retries the queue. A new human submission can
also resume it. Shutdown releases the pending handoff without moving its
cursor. Explicit cancellation of an admitted turn retains its existing
terminal behavior. Steering receipts still transfer at input commitment.

### Native CLI recovery

The disk and node receivers pass the same mailbox record into the queue.
A matching engine event checks the queue ID, origin, delivery identity,
display and paste ranges. For an initial CLI input, the stored peer echo
also identifies the engine turn. A terminal receipt requires that exact
turn to finish in the same session.

* Shared history pairs the original input with its context's existing
  `CommitTurn` and matching trace ID. A projection or a sibling context
  cannot manufacture a terminal acknowledgement.
* Legacy history writes `completed_peer_turn` in the existing terminal
  checkpoint. Recovery follows the physical ancestry of the selected
  transcript, including earlier checkpoints behind a replacement view.
* An interrupted or rejected turn can run again. The unanswered part of
  the transcript can contain the original peer prompt followed by human
  additions or engine reminders from failed retries. When only a reminder
  is added, its background echo references the original session, delivery
  and turn. The echo cannot acknowledge the message on its own. A retry
  still needs the complete original input. The engine checks each message ID,
  role, input and content block against the live view, including the
  attachments. A mismatch stops the retry. Esc can then retry a matching
  prompt without copying the peer or earlier human additions into history.
  Another human submission contributes only its new input. The session
  seals the original admission only on terminal handling. Each attempt
  keeps its own execution ID.
* Recovery of a confirmed delivery never consumes unrelated queued text.
  Scheduled jobs keep their existing origin. An assistant reply, tool
  result, input of unknown origin or another peer ends the eligible
  suffix. Delivery can require a new append across such a boundary or
  when a shared context resumes from an earlier completed turn.
* Restoring a confirmed delivery in the same session can retire its
  unread mailbox record without another model call. A fresh session has
  its own identity. An identical message with a new send ID is new work.

The CLI can still show a restored input while the engine checks it.
A missing original, format migration without its terminal proof, or
legacy compaction can cause redelivery. The transcript separator
`No response requested.` is generated when a new prompt follows an
unanswered input. It supplies no evidence of terminal handling.

### Diagnosing repeated input

Compare the same conversation across the transcript, the receiver and
the bound host session. Use the frame range and ordered `deliveryIds`
when available. Identical text and timestamps alone cannot identify a send.

* If the same sender and `send_id` appear at two transcript positions,
  check the append receipts and the sender's outbox.
* If the receiver keeps offering one position, check whether it confirmed
  the complete input and advanced its durable position.
* If one position produced multiple stored prompts in a session, check the
  host's retry path. For the CLI, compare the pending turn with the terminal
  record. For Codex, match each journal submission's `clientId` to the
  native history. Count all parts of a large frame before deciding it was
  submitted twice.

If the original history lacks these identities, leave the cause open.
Never advance an unread position based on a text match.

## Delivery contracts

| Contract | Guarantee |
|---|---|
| Retirement | scode commits an acknowledged prefix of each conversation. Missing confirmation leaves recovery to the authoritative unread set, including after `delivery_exhausted`. |
| Acknowledgement | A token authenticates the offered frame. A manual ACK declares handling. An adapter ACK establishes durable acceptance of the complete input in the intended session. Neither proves comprehension, a reply or task completion. |
| Presentation | A frame is offered again until it is acknowledged. A repeated offer carries `redelivery: true`. Records keep their `deliveryId` |
| Actions | The model decides what to do with each record. Its sends keep their own outcome semantics; these contracts make no claim about the model's side effects |
| Cost | At most three owner submissions per budget key, under the single-writer log rules (see Delivering). A submission can produce zero native turns (a lost request, or a logged slot never sent), one, or more (native start/delete recovery). New unread heads and new epochs make new keys. The design sets no cap on native turns, model calls, tokens or spend |

Ordering is per conversation, in transcript order. There is no order between
conversations. The initial inventory uses scode's directory order.

### Fairness across bounded inventories

The receiver checks storage capacity before the presentation budget.
An outstanding proof stays with its contact until commit or handoff.
If there is no room for a fresh proof, the next serial scan begins with
the first deferred contact. A busy contact with a second message cannot
immediately take the slot that its first message just released. Results
still follow directory order. The original snapshot also remains intact
for the next watch. Hints, offers and post-commit scans share one name
in memory on the receiver. This hint grants no permission and records
no consumption. A new route releases the previous receiver so that
proofs for now-excluded senders cannot fill the new route's inventory.
If all slots remain occupied, a new contact still waits for capacity.

On the durable stream path, the host selects eligible contacts before
asking the authenticated inbox for empty positions. Both the ACP inventory
and native discovery use the same inspection. Each batch releases the
dispatcher before requesting the next one. Native discovery excludes
workers that already own a conversation. The inbox excludes outstanding
proofs, including unconfirmed commits. All remaining names without a
positive empty result take the normal head path, also when an older
service cannot answer the advisory query.

An empty position is valid for this scan only. It cannot authorize a
commit or suppress the armed watch recheck. An append between inspection
and registration is visible at that recheck. Direct reads always use the
normal head path. Legacy byte logs retain their own framing and reads.

Native push hands each nonempty head directly to a worker for that
conversation. A slow consumer keeps its worker while other conversations
proceed. A drained worker exits. The next scan checks its stream again
before adding it to the shared wait. A confirmed idle contact needs no
worker. If proof capacity prevents inspection, a worker can still wait
in arrival order on the receiver's condition variable. A new scan cannot
take a vacancy ahead of that queue. Parking releases the dispatcher for
renewals, commits and retries of retained heads. A worker rechecks capacity
under the same mutex when woken. Shutdown wakes the waiters without
committing input. These scheduling decisions never change durable progress.

Two peers' heads may each fit alone, yet exceed the budget together. If
the first peer has an unresolved receipt, repeating that same inventory
can hide the other peer indefinitely. A plain inventory can therefore name
the first omitted conversation in `nextConversation`. The shared host
adapter remembers that name in memory for its next evaluation. It sends
`firstConversation` on that evaluation and keeps the choice fixed through
the fresh reads before submission and commit. The short Claude receipt
check revisits the current choice. No extra timer or persistent cursor is
needed. A restart begins in directory order.

scode rotates the already authorized groups at that peer's first unread
frame. A large preferred head gets window zero even if a different
peer could fit whole. A missing peer falls back to the original order.
No hint identifies a message, selects an offset or authorizes a commit.
A suffix of the same conversation cannot become a new starting point.
The selection applies only to automatic inspections. Explicit inbox reads,
window continuations, ACKs and legacy handoffs keep their original behavior.
An old client ignores the optional response field. An old server never
supplies it, so the host sends the original request on that connection.

## Offers and acknowledgements

A frame is the mailbox's commit unit. On a stream backend it is one committed
append, which may hold several records. On a file backend it is one line.
The durable position marks the start of the next unread frame. The `frameId`
combines conversation, start and end. A message's `deliveryId` resolves to the frame
that contains it, and every read and acknowledgement is of whole frames.
An accepted frame can span multiple presentation windows. A window alone
cannot advance the position through a partial frame.

Profile 2 reads and confirms frames inside the adapter. The following manual
recovery protocol applies to profile 1. After delivery, the model can use
`scode_inbox` to acknowledge, read a window, or ask for the
next frames. It selects its binding from the native host's thread or session,
like every attachment tool. It takes an optional `ack` list of tokens and does
two things:

1. It commits what `ack` covers. For each conversation, scode advances over
   the longest run of frames starting at the durable position whose tokens
   are all in `ack`.
2. It offers the next frames. For each conversation with unread frames, it
   returns whole frames from the updated position while the whole encoded result
   stays within `maxBytes`: every conversation, header, token, record field
   and escape counts. If the first peer frame would require windows, scode
   checks the first unread frame of each conversation in directory order.
   It returns the first such frame that fits alone, or window zero of the
   original head if none fits. A small suffix never passes its own head.
   The unread count still includes all omitted frames. This scheduling rule
   leaves legacy entries and targeted reads unchanged. A continuation
   remains valid across a different conversation's commit.

A bounded offer can omit an entire conversation. For Claude Code an unclaimed
hook from that conversation remains pending while the offer is partial.
Only a claim, a different current head for that peer, or absence from a
complete inventory allows another peer to replace it. A hook claim alone
cannot advance the unread position.

Claude Code can delay a `FileChanged` notification until after an explicit
ACK or an automatic confirmation. The owner serializes manual ACKs with
delivery. Before it sends an ACK it reserves any unclaimed bytes in the
existing hook claim at that start offset. `pending:<end>` keeps the hook
silent, including while no owner is running. A decimal end is final. The
cursor never advances over a reservation. A hook that won the claim
before the ACK can still finish.

If only A has been acknowledged in a mixed A+B entry, discard that pending
presentation as a whole and request a fresh offer for B. Keep the original
spool bytes and submission budget. On a verified response that retired
none of those heads, release the reservation and signal the original
entry again. The hook never parses message text to decide what was read.

An interrupted ACK leaves the reservation intact. The next owner reads
its current offer and compares the original heads and delivery identities.
For an omitted head it asks ACP to read the original frame ID at window
zero. Only the typed `frame_acknowledged` result at presentation proves
that the consumer position passed the frame. A deferred contact, missing
target, unread count or error text cannot supply this proof. If every
original head is still present, release the original bytes without another
submission. Never replay an ACK from the reservation. Older spool entries
lack exact frame IDs. If one of their heads cannot be verified after an
interruption, keep the entry held and surface a recovery error.

In Codex profile 1, a manual ACK advances the mailbox cursor but leaves
any pending native input in place. An interruption can leave a thread
idle with that input still queued. The owner serializes manual recovery
with wake submission and checks all native queue pages against the
binding's journal, including submissions from before an owner restart.
An exact match returns `mailbox_input_queued` before any manual read or
ACK. Even an ACK can return another batch. Other users' queue items and
a wake-like prefix alone cannot trigger the hold. An incomplete queue
observation fails the check.

Let the queued input arrive. If the queue is stopped, the user can resume
it in Codex. Once the native queue releases the input, manual recovery is
available again. Removal from the queue alone never advances consumption.
The bridge does not start the queue or edit or delete any item.

Each offered frame is presented as:

```
⟦message <i>/<n> · frame <frameId> · <bytes> bytes · <records> record(s)[ · redelivery]⟧
<mailbox-message …> blocks of its records, each with from, verified, kind, summary, deliveryId
⟦ack <token>⟧
```

The frame's body is its record blocks joined by newlines. Tokens and windows
are computed over the body, so a frame shows the same token in every offer
while its position in the offer changes.

The result ends with the number of frames still unread and this instruction:
acknowledge a message with its `ack` token only after reading and handling it
in full. If a message shows a truncation or omission notice, or its text
seems shorter than its stated size, read it alone with `scode_inbox({read:
frameId})` instead of acknowledging it. The token follows the content, so
an output cut at its tail or replaced as a whole carries no token. That
message then stays unread and is offered again.

The client budgets `maxBytes` after reserving the transport envelope. In
Codex, explicit reads keep the small window cut used by the original 8192-byte
admission. This keeps outstanding continuation tokens usable. A frame that
does not fit can be read in windows.

- `scode_inbox({read: frameId})` returns a frame that fits whole, as in an
  offer (`window: null`, `complete: true`).
- A frame that does not fit is presented as its header with
  ` · window <k>/<count>`, the window's part of the body, and a line
  `⟦continue with scode_inbox({read: "<frameId>", window: <k+1>, after: "<token>"})⟧`
  that carries the `next` token. The offer, or `scode_inbox({read: frameId})`,
  returns window 0 this way, with no `ack` token. An offer windows only its
  first frame; when a later frame does not fit, the offer ends before it.
- `scode_inbox({read: frameId, window: k, after: <next token of window
  k-1>})` returns window `k` once window `k-1`'s `next` token is presented.
- The last window carries the frame's `ack` token instead of a `next` token.
  A frame is therefore acknowledged by one token after all its windows were
  read in order.
- Each window's result, header included, stays within `maxBytes`. The window
  count is computed from the frame's size when the frame is read, so any
  stored frame has a finite count.
- Windows cut the frame's body on UTF-8 character boundaries, never inside a
  character. Window `k` covers a byte range of the body, and the token binds
  the range and its SHA-256. The window size is computed against the largest
  header, token and footer a window can carry, so the same frame and
  `maxBytes` always produce the same windows in an offer and in a read.
- A `maxBytes` too small for one window of at least one character, plus its
  header and token, is refused with `max_bytes_too_small`, which names the
  minimum. A larger `maxBytes` reads the frame; nothing limits what was sent.

A token is the first 80 bits, base32-encoded, of
`HMAC-SHA256(acknowledgement key, encoding)`. A frame ACK or continuation
starts with `scode-ack-v2`, kind (`ack` or `next`), actor, ACP session ID,
thread ID, conversation, frame start, frame end, record count, the ordered
delivery IDs and the body SHA-256. A continuation also binds its window
index, count, start, end and SHA-256. Strings carry a big-endian u32 byte
length. Counts and offsets are big-endian u64 values. Digests use 32 raw bytes.
The separate `legacy-ack` for a version 2 inbox entry retains `scode-ack-v1`,
the original binding, event ID and digest of the full entry JSON.

Two independent sends can have the same rendered body and range after an
offline store change. A token for one cannot advance or continue the other.
The offer and commit formats stay at `peerInput` version 3. The handshake
requires both parties to confirm the frame encoding. Before changing token versions
or relocating unread records, reconcile outstanding submissions and finish
any manual windows on the original owner. A prior frame token cannot be
upgraded from its text or range. Reopen an unresolved window at part zero
and verify the new offer. An unresolved host submission can be redelivered
if its evidence cannot be reconciled before the move.

- The acknowledgement key is a random 256-bit secret in the Agent's private
  scode state and never leaves scode.
- Verification is stateless. It holds across scode and owner restarts that
  resume the same ACP session, and a re-offered frame shows the same token.
- A binding resumed in a new ACP session gets new tokens; its frames are
  offered again.
- Peers never see a token, and tokens of another thread, session or Agent never
  verify.

The native receiver and the ACP v3 worker contend for the same Agent seat.
The worker acquires it before reporting unread mail or offering a body and
holds it across windows and ACKs. A standby process emits no unread hint and
its offer fails with `mailbox_unavailable`. An explicit empty sender list
selects no incoming mail and needs no seat.

One live session handles offers for an Agent. The first successful offer
binds its host thread. A different session, transport or thread cannot use
that binding. Disconnect removes only that connection's routes. When the
session closes, another eligible session can take over. With no eligible
session the worker releases the seat. A replacement checks durable progress
even when the unread count has stayed the same. An in-flight presentation
can be repeated after ownership changes.

Under that same seat a commit advances the position only from the start of the
acknowledged run. A position at or beyond the end already covers the run.
Another position or loss of ownership refuses advancement. Each conversation
commits independently. If ownership lapses during a call, the response must
withhold the body and preserve any confirmed conversation outcomes.

Calls run in sequence per Agent. A second call before the first call's
frames are acknowledged offers the same frames, marked `redelivery: true`.
The Codex and Claude Code bridges serialize reads and ACKs. A timeout blocks
further calls while the original request is outstanding. A late, valid offer
allows a fresh call. A timed-out caller still has an unknown outcome.
The bridge never resends a request on timeout.

Before releasing an ACK, the bridge checks its result against the refreshed
inventory. Each conversation can report one nonempty range, backed by at
least one distinct submitted token. Unmatched tokens can yield no report.
The first unread frame of a conversation must start at or beyond its
`committed` or `already` end. A refused range can still appear unread.
The count can exceed the number of frames shown when the budget hides
more mail, but a positive count must present at least one frame. These
checks apply to manual and automatic ACKs, including late replies.
A contradictory result leaves the owner blocked and cannot clear host input.

Some conversations may already have advanced when an ACK returns an error,
even without commit reports. For example, an ACK combined with a read of
the same frame can commit it and then fail with `frame_acknowledged` during
presentation. After a structured `mailbox_unavailable`, a rejected input
at preparation or a recognized target or budget error at presentation,
only a fresh inventory read may proceed. This rule applies before and after
the caller's deadline. A failed scan keeps this restriction.
A successful scan returns the current heads. The automatic adapter must
reconcile those heads with durable host input before sending any new ACK.
The error itself proves no consumption. An ACK with no terminal reply, a
malformed response, an identity mismatch or an unrecognized error keeps
that owner blocked. A closed connection cannot resume.
The redelivery flag describes an earlier offer on this route. Even an
adapter inventory can set it before a model sees the message. scode forgets
a frame ID when the observed position for that conversation covers its end.
Omission from a scan, a window or a rotated batch cannot retire the hint.
The first offer after a scode restart shows `redelivery: false`. The token
is the same either way.

A conversation is named by the peer it is with: `conversation` and the first
part of a `frameId` are the mailbox peer name.

## Delivering

A budget key is `(conversation, start of its first unread frame, epoch)`.
The first part of a split frame uses that same key. Each later part adds
its zero-based window index so advancing to a new part spends no retry on
the previous one. Attempts for each part share the same three-slot limit
within the epoch. The consumer position still advances by a whole frame.
On Codex the epoch is the native ID of the latest completed non-delivery turn
on the thread, or `none`; a non-delivery turn is any turn whose input
`clientId` lacks the `scode-wake:` prefix, from a person or other automation.
On Claude Code the epoch changes when an attached session calls `scode_send`
or `scode_inbox`. Directory lookups and reads of the status resource leave it
unchanged. An epoch change alone never acknowledges a frame.
The epoch only renews the delivery budget and grants no authority. Each new key
has a budget of three submissions.

Delivery submission `n` of key `k` comes from a fresh `peer_offer`. The
host labels the input as peer data carrying no new authority. Automatic
delivery requires a verified body span and structured token on every
frame. The adapter selects a prefix from one conversation per automatic
submission. It joins those bodies with LF in offer order. The slot, submitted
text and saved proofs cover the same conversation. A fresh slot for another
peer cannot replay an exhausted head. The adapter preserves peer-authored
bytes, including text resembling tokens. Renderer headers,
receipts and recovery instructions stay out of the submitted input.
Codex requires verifiable, persistent input history. Claude Code allocates a
unique submission ID. The automatic header tells the model that no ACK
is required. In profile 1, the explicit inbox receives the original text.
Its manual path handles mixed batches, unstructured windows and older servers.
Profile 2 keeps those offers unread until it can verify receipt.

On Codex it is a queued or turn-targeted input with
`clientUserMessageId = scode-wake:<actor>:<hash of k>:<n>`. On Claude Code it
is one entry appended to the session's private spool, carrying
`delivery = <hash of k>:<n>` and the selected head. A manual offer retains all its
heads. The session's
`SessionStart` and `CwdChanged` hooks name the spool in `watchPaths`; Claude
Code rebuilds the watch list from the `CwdChanged` output on every
working-directory change, so both register it. On each change Claude Code
runs the session's `FileChanged` hook (`asyncRewake`), which claims the
complete entries no earlier run claimed, each exactly once, and exits 2 with
the newest entry's text. Before appending an automatic entry, the writer
checks whether the newest unclaimed entry belongs to a different head
that is still unread. It waits for that hook claim to avoid losing a
presentation when changes coalesce. Claude can receive it in the current turn or wake
from idle. Only a durable input match can retire a frame. An entry skipped
by the hook leaves the original message available for reconciliation.

A spool record becomes readable only at its terminating LF. Hooks leave a
partial last record alone. Before charging a new slot, the current writer
can remove an unfinished append from its private spool. The available
prefix must agree with the last delivery ID in the synced journal, and
the file must still have the same identity, length and timestamps with
one link. The writer checks ownership again and syncs the repair. It keeps
all complete rows, byte offsets, hook claims and journal slots. A mismatched
prefix, damaged complete record or failed sync prevents the new submission.
Recovery never confirms an input. The next attempt uses its own delivery
number and still needs the complete native input evidence.

A repeated delivery presents the same frames with the same tokens.
Acknowledgement is local to the recipient. It never sends a reply or wakes
the sender.

### Whole-frame delivery and consumption

Storage gives a message an offset. Submission offers an input to the host.
Consumption requires the complete input, its identity and the target session.
Only the last of these states can trigger an adapter ACK.

When the ordinary offer contains only the start of a large frame, the adapter
can ask scode for window zero of that same frame. The first targeted read
uses the native body budget. A still-windowed result can trigger one further
private read to accommodate the renderer's controls and JSON escaping.
The original window already covers the worst-case header and footer. For
the body, each UTF-8 byte needs at most six JSON bytes. A JSON queue also
bounds that estimate by the queue's actual body allowance.

Each read must target the same original frame. The host measures only
the verified body against its own allowance and checks the complete
submission again before sending. The extra room is private to ACP. It
cannot enlarge an MCP result, queue request or hook output.
The existing ACP renderer reads the original record and can return it whole
in one response. This avoids parsing peer-supplied continuation instructions,
joining pieces from different versions or splitting an input across turns.
A small inventory locates candidate slots by head or receipt across epochs.
The head alone cannot authorize a commit. Full reads happen immediately
before submission and when matching a durable input for confirmation.
The response must match the conversation, range, ordered delivery IDs and
original byte count. A mismatch blocks submission. When a complete body
cannot fit, structured windows support automatic delivery across native
inputs. The manual path retains its original continuation boundaries.

### Frames larger than one native input

The bridge reads one window at a time using the existing targeted read and
the native input budget. Renderer overhead leaves room for a stable message
identifier, the part number, and an incomplete or final label. Each part
carries the usual peer-data warning. The bridge never extracts tokens from
display text or uses the larger JSON escaping allowance as a submission limit.

Both adapters walk the frame from its beginning. Each step checks the
conversation, frame range, ordered delivery IDs, byte count, total window
count, whole-body digest, index and contiguous byte offset. It extracts
the exact UTF-8 slice from the current result. The authenticated continuation
is valid only for the preceding window. On the final part, the accumulated
byte count and SHA-256 must match the original frame before submission.

Each journal receipt binds the original actor, thread and ACP session to
the frame identity, the preceding receipt, the current token, range, part
label and exact slice. A non-final receipt has a `more` hint so the owner
can skip an unnecessary commit check. This hint grants no authority.
Tokens and bodies stay out of the submission journal. A fresh check walks
only through the first part missing durable input evidence. This trades
repeated reads of an already confirmed prefix for bounded memory and
recovery without a second persistent cursor.

Only verified native inputs for every part can yield a single frame ACK.
A missing middle input, even with the last input present, cannot retire the
frame. A restart rechecks the original session and its durable inputs.
The host may run several turns. This contract proves durable admission,
not that all parts remain in model context together or that the model
waited to act. A peer that lacks structured window metadata continues to
use the original small presentation and explicit continuation tokens.

### Native input evidence

For a whole frame the owner records two kinds of hashes in the existing
synced wake slot. One binds the entire submitted text including provenance.
The other binds each eligible frame to its actor, native thread, ACP session,
frame ID, delivery IDs, byte count, body digest and structured ACK token.
The journal contains neither the text nor the token. It does not own the
unread position.

### Durable Codex input receipts

On a stable, qualified connection to a loaded, non-ephemeral thread the owner
checks stored input, including earlier epochs and the final budget slot.
The original wake client ID must identify a unique user message with an
item ID in a completed turn satisfying the submission boundary. Its sole text
input must match the recorded hash and the ID must be absent from the
queue and running turns. A submission response, a turn notification or
an ambiguous or deferred input cannot establish consumption.

Paginated threads supply turn headers and item pages. For a legacy thread,
the live list may include events absent from durable storage. The owner
compares the complete descending list with the chronological replay from
`thread/read` with turns included. Both must explicitly return full views
and agree on turn identities, order, status and ordered user items. A
completed continuation with no user input can be passed over only when
both full legacy views contain the same nonempty items with item IDs.
It can delimit a later submission, but supplies no receipt and does not
renew the budget. Missing page boundaries or inconsistent views prevent
a commit. Untagged histories
retain manual recovery. The same receipt rules apply to both projections.
This check supplies no authority to adopt a thread. A resumed legacy thread
with unknown `threadSource` remains ineligible for automatic attachment.

Codex and Claude Code rebuild the same lookup from their existing submission
journals. Each receipt can match several attempts. An earlier attempt can
still establish consumption after a later attempt failed or the owner
restarted. The index holds candidates only. Each host still verifies its
own input and rechecks the current ACP receipt before committing.

Both adapters hold an attempted receipt when the input occurs twice or
the host cannot supply a complete observation interval. Neither case
authorizes another automatic submission or a commit. A later stable read
can confirm the original input, or establish its absence and allow the
normal retry budget to apply. An independently confirmed attempt still
wins for that same receipt. The owner rebuilds these decisions on each
pass from the existing journal and host history.

After a reconnect, a producer may still list the unread frames but omit
their body spans. A manual presentation would include the entire batch.
Both adapters therefore check every conversation and start offset in that
batch against prior automatic attempts, even after a new human turn or a
change in display order. Any match blocks that presentation with
`mailbox_recovery_required` before it spends a slot, queues input or
writes to the spool. The match alone cannot acknowledge a frame. Restoring
the structured offer and host history lets the adapter confirm the original
input and deliver the other conversation separately. Profile 1 still
supports explicit recovery through `scode_inbox`.

For a multi-frame input the journal slot records the later start offsets
alongside the existing receipt hashes. A shorter commit can make any of
them the next unread head. These offsets only prevent a manual replay.
VFS still owns the read position. Earlier automatic batches can have
several receipt hashes but only one recorded start. If such a slot exists,
the adapter withholds unstructured presentations containing that conversation.
Structured input can still match the exact remaining hash. Unrelated peers
and explicit profile 1 recovery remain available. Older manual slots have
no receipt hashes and can never prove consumption.

Other conversations with independently verified bodies can proceed. When
an earlier frame changes, a previously confirmed suffix waits behind it.
The adapter submits only the changed prefix, then commits the contiguous
range once every current receipt has evidence.

After a verified commit, both hosts use the refreshed unread count in the
ACP response. When it is positive, they schedule one fresh inspection under
the current owner. This also covers the next frame of the same conversation,
including a frame that arrived while the previous commit was in flight.
The host rechecks current input and ownership before submitting. It never
uses the response preview or its tokens for the next submission. A follow-up
cannot schedule another follow-up by itself. Further progress requires new
evidence, a host event or the periodic check.

For a turn-targeted Codex submission, the journal stores `inTurn`. Only
that completed turn can supply the receipt. The owner also checks newer
turns for a duplicate ID. A queue submission instead includes
`afterTurn` when the thread already has turns. This is the newest turn
observed before submission, including other wakes. The queued input must
appear in a newer turn. Older journal entries use their existing non-wake
epoch as the boundary. For an initially empty history the owner checks all
turns. If a boundary disappears, its input stays on hold even after another
human turn starts a fresh budget. Other inputs with intact boundaries can
still commit. When the whole stored view is unavailable, a manual inventory
could repeat the unresolved input together with other messages. The owner
defers that offer until it can check the automatic attempt again.

The owner checks every relevant item page up to that boundary, even after
finding an exact input. Two terminal occurrences of the same submission ID
in that interval leave its outcome ambiguous. The owner holds that delivery
unless another attempt independently proves consumption. The checks do not
alter the three-submission limit or reset it on peer activity.

The owner reads a fresh offer and returns only structured tokens for matching
unread prefixes through the existing serialized ACP commit. A changed binding,
a gap or a refusal prevents confirmation for the affected range. On an unknown
outcome the next reconciliation reads authoritative progress again. Older
slots and offers without structured tokens retain the explicit inbox.
Evidence for the last window alone proves only that window.

### Durable Claude Code input receipts

The manual renderer keeps its original 10,000-byte budget including the
header and final LF. Automatic delivery on the FileChanged asyncRewake
path allows up to 98,304 UTF-8 bytes including the header, submission UUID
and final LF. JSON escapes count toward the private ACP rendering only.
A Windows FileChanged check with a local model endpoint preserved all
98,304 bytes of an ASCII hook write. At 131,072 bytes the persisted input
still contained the final marker but lacked part of the body. Only a
full-text hash match can confirm consumption. Truncation or missing
evidence leaves the frame unread.

Each automatic presentation carries a fresh delivery UUID. The existing
budget slot binds the full input hash, including this UUID, to the same ACP
frame fingerprints used by Codex. The bridge checks again on attach, on a
positive unread hint and every minute. A successful automatic spool append
also schedules a single receipt check after three seconds. Only the latest
timer stays armed. The check can commit a verified native input and schedule
one fresh pass after progress. It can also present the next new fragment
after observing its predecessor. Without a verified input it cannot submit,
advance the cursor or renew a budget. Detaching cancels the timer.
Reopening a session recovers the
evidence from its original journal, even after its last budgeted delivery.

Before generating a delivery UUID the owner records the end of the unique
session transcript at a complete line, when available. The existing submission
journal stores only the offset and a digest of the file identity and up to
4 KiB ending there. This bounds the search for a host input. Only the
mailbox owns the unread position.

For all matching attempts, the owner scans from the earliest such boundary
through the observed file end in asynchronous 256 KiB pages. If any attempt
has no boundary, or the earliest boundary no longer matches, it starts at byte
zero. A receipt may span pages. The owner checks every page for duplicates,
including entries far from the current end. It can skip unrelated large
records without retaining them. A tool trace can contain JSON escapes
for terminal colours. For records over 2 MiB the scanner looks for the
whole receipt header, allowing each ASCII byte to appear literally or as
a Unicode escape. It keeps enough overlap for a fully escaped header
split between pages. A possible header in such a record or an incomplete
last line leaves the scan unconfirmed. This filter cannot certify input.

It requires a complete UTF-8 JSONL record with the
session ID, native message UUID, primary session identity and the exact
FileChanged wrapper around the submitted text. It accepts a task notification
recorded as user input or a queued task attachment. The hook's exit, a spool
claim, a queue event, a marker and an API request trace each prove too little.
The adapter checks the current owner and the current unread prefix before
returning any tokens. It never derives an ACK from the peer's text.

Claude Code can change the transcript format. Missing history, unsupported
wrapping or concurrent file changes leave the input unconfirmed. A missing,
ambiguous or unstable transcript holds the attempted receipts across owner
restart. The bridge reports the wait in its delivery status. A first delivery
from a different sender can proceed. A complete read that lacks a matching
input, including one with an unrecognized wrapper, remains eligible for an
ordinary retry. Profile 1 also provides explicit recovery
through `scode_inbox`. No failure renews the budget.

### Delivery ownership

The submission log has one writer. On Codex it is the elected owner, whose
exclusive loopback bind lasts its lifetime. On Claude Code it is the session's
bridge that holds the highest claim generation: a file created exclusively,
holding its pid, whose modification time is a heartbeat renewed every 5 s.
Another bridge of the same session stands by while the claim is under 30 s
old and its process lives, and otherwise takes over by creating the next
generation. Before submission `n`, the writer appends `(k, n)` and syncs. It
then sends that `(k, n)` once, with `thread/queue/add`, `turn/steer` or as a spool entry,
and never again. A restarted writer continues after the highest logged `n`.

Both bridges record `reservedAt` in UTC just before syncing the attempt.
It is diagnostic only. It is outside the key and cannot establish arrival,
acceptance or consumption. Older entries have no timestamp. Reopening a log
preserves those entries and their counts without inferring times from the file.

Codex reports `waiting` with the pending request method until the native
server replies. A successful reply means `submitted`. A lost reply leaves
the outcome uncertain. The next native observation can distinguish input
still in the queue from input in an active turn, using the same client ID.
Neither observation commits the frame. At exhaustion the last reservation
identifies the attempt to check in native history.

The cost contract follows from this:

- Owner submissions per key are at most three. This is the design's only
  hard bound. It is per key, not global.
- A submission can produce no native turn: its request was lost, or it was
  logged and never sent. It can also produce more than one, when native
  recovery starts an item again after a failure between starting its turn and
  deleting its queue item. The native fixture measures what one binary does on
  that path; it is not a general ceiling.
- A submission logged but never sent, because the owner stopped first, still
  counts. Three such stops exhaust the key's budget with no delivery. The frames
  stay unread, and the next non-delivery turn opens a new key.

Requests, distinct submissions, queue items and native turns are counted
separately.

Each submission's state is read from native by its client ID:

| State | Native evidence |
|---|---|
| queued | an item in the `thread/queue` list, across every page, whose `clientUserMessageId` is the ID |
| running | the active turn's input `clientId` is the ID |
| finished | a history turn whose input `clientId` is the ID has a terminal status |
| unresolved | logged and not observed in any of the above |

The bridge checks every inventory through an explicit final page, including
before a manual-profile wake. The journal identifies this binding's own
queued and running inputs for both wake scheduling and manual recovery.
A prefix alone does not hold delivery. A foreign queue entry retains its
place and prevents steering and idle recovery. If a queued or running ID
equals the very next unreserved ID, stop before recording or sending it.
Paginated history and matching full legacy views use the same idle check.
An unfinished input newer than the last completed human turn holds recovery
even when the input has no client ID. Older unfinished inputs retain their
IDs for reconciliation. Only an ID in this binding's journal still holds
recovery after that human turn. Incomplete legacy views cannot establish
this ordering and retain the conservative check.

On Codex, native notifications, unread hints, inbox reads and the follow-up
after a commit can confirm stored inputs and submit a new key. They cannot
retry a key that already has a submission. A wake can itself generate all
three native notifications, even if the model has yet to finish reading a
windowed message.

The initial binding check and the periodic 60 s recovery check can submit
the next number for the current key when all of these hold:

- the key's head frame is still unread;
- no submission of the binding is queued or running;
- the previous submission is finished, or has stayed unresolved while the
  thread was idle with an empty queue for 60 s.

Completing a user turn opens a new budget even if a queue request from the
previous turn is still in flight. For automatic input the owner checks the
latest submission of each selected receipt across all epochs. While any of
these submissions is unresolved, the owner waits for native evidence or
the same 60 s idle recovery check. It can still submit a different
conversation. A retry uses the queue even if a new turn could accept a
steer. Manual slots have no per-frame receipts for this cross-epoch check.

The 60 s is a policy delay, not proof of non-acceptance. A late submission is
one already counted. A snapshot that misses a submission moving from queued to
running to finished produces an unresolved view, which can only spend budget.

On Claude Code the bridge appends the next number for the current key when
the key's head frame is still unread and the bridge has not presented that head
in the last 10 minutes. An automatic entry presents only its selected head.
A manual entry presents all heads in its recovery text.

When the third submission for a key is finished or unresolved and the head is
still unread, the binding reports `delivery_exhausted` with the head's
`deliveryId` and submits nothing more for that key.

An idle Codex thread uses its native queue. On an active thread a new,
complete offer may enter the current turn at the next model boundary.
This requires an empty native queue, a stable active observation, durable
input history and authenticated `delivery: "steer"` metadata on every
selected frame. Only the ACP receiver derives that hint from the original
records. A queued record holds the entire frame for a later turn. A missing
hint, manual read, fragment, retry or over-budget steer uses the queue.
An interrupted queue waits for the user to start it.

The owner synchronizes the expected turn ID and input proof to the wake
journal before calling `turn/steer`. A separate peer may steer a running
wake, subject to the same rules. A lost reply or a stale turn never triggers
an immediate second submission. Only the exact input in the named completed
turn can retire that attempt. Accepting a request, editing a queue item and
replying to a peer cannot supply this evidence. The owner never starts,
cancels, edits or deletes a user's turn or queued input.

The owner evaluates on scode's unread notification, on `turn/completed`,
`thread/status/changed` and `thread/queue/changed`, and on a single recovery
timer. The timer normally waits 60 s between checks. If it fires before a
pending input has had 60 s of observed idle time, it schedules the next
check for the remaining time. Each check rereads native state. A timer
alone cannot authorize submission or consumption.
An unloaded thread's frames wait unread. When the thread loads again, its binding
evaluates. The Claude Code bridge evaluates on scode's unread notification,
when it attaches to its scode session, and every 60 s. The early receipt
check does not change these triggers or the ten-minute redelivery spacing.

## scode `peerInput` version 3

A client sets `clientCapabilities._meta.sudocode.peerInput` to
`{"version":3,"ackEncoding":"scode-ack-v2"}` plus any sender restriction.
The SDK requires both fields in scode's response before `session/new` or
`session/load`. It checks them again when opening a supplied connection's
mailbox. The scode server refuses a v3 client missing this encoding during
`initialize` with error -32602. Earlier v3 peers can count JSON bytes but
cannot establish the same delivery identity. Resolve any pending work on
the original pair of programs before upgrading both together. Keep the
original session, journal, attachment profile and acknowledgement key.
Versions 1 and 2 of ACP peer input and sessions without client-owned mail
do not negotiate frame tokens.

On success scode confirms the client contract with `textBytes: "json"`
and serves the following methods.

| Message | Direction | Shape |
|---|---|---|
| `_sudocode/session/peer_unread` | notification, scode → client | `{"sessionId": string, "unread": integer}` when the unread set changes |
| `_sudocode/session/peer_offer` | request, client → scode | below |

The client can include a `peers` array alongside `version` to restrict this
connection to those sender names. It must verify the echoed set before it
opens or loads a session. Omitting the list selects every conversation. An
empty list selects none. Unread notifications, offers, reads and ACKs all use
the negotiated set. A change of first unread frame in any selected conversation
triggers a fresh hint even when the total stays equal. The in-memory hint
snapshot never advances a cursor.

scode renders the exact text the model reads, tokens included, and enforces
`maxBytes` on its JSON-encoded size: the bytes `text` takes inside a JSON
string, every escape counted and the quotes not, as `textBytes: "json"` says.
Every hop that carries the text (the ACP response, an MCP tool result, a
native queue submission) is JSON, so a client sizes `maxBytes` as its own
encoded bound less its envelope, and refuses a scode whose echo lacks
`textBytes: "json"`. Profile 1 returns `text` verbatim for a manual
`scode_inbox` result. Both profiles use the structured fields for host
receipts and audit. One renderer and one acknowledgement key serve every frame.

Request:

```json
{
  "sessionId": "session-…",
  "threadId": "…",
  "maxBytes": 65536,
  "ack": ["<token>", "…"],
  "read": { "frameId": "<frameId>", "window": 0, "after": "<next token>" },
  "legacy": [
    { "eventId": "<event id>", "message": { "text": "…", "sessionId": "session-…", "sudocode": { "a2a": { "from": "<peer>" } } }, "possiblyDelivered": false }
  ]
}
```

- `ack` (optional) lists tokens to commit. `read` (optional) reads one frame.
  `window` defaults to 0, and `after` is required when `window` > 0.
- `firstConversation` (optional) is a nonempty inventory preference.
  It cannot accompany a targeted read, any ACK tokens or legacy entries.
  Only a plain inventory can return `nextConversation`, and only when the
  budget omitted an entire authorized conversation.
- `legacy` (optional) lists entries the client supplies with the request. Each
  has a non-empty `eventId`, a `message` object and `possiblyDelivered`
  (default false). scode keeps no state for them: it renders the entries of
  each request ahead of mailbox frames, in the order given. An entry's body is
  its message's `text` when that is a string and the message JSON otherwise;
  its header reads `legacy message` and carries ` · possiblyDelivered` when
  set. Its token uses kind `legacy-ack` over the event ID and the SHA-256 of
  the message JSON. When the connection negotiated `peers`, each entry's
  `message.sessionId` must be this session and its `message.sudocode.a2a.from`
  one of those peers; otherwise the request fails with `binding_mismatch`. An
  `ack` that carries an entry's token is reported in `commits` with its
  `legacyEventId` and status `committed`, and the entry is left out of that
  response's offer. Entries appear in `text` and `commits`, not in `frames`,
  and are read alone, or in windows, as `frameId` `legacy:<eventId>`.

Response:

```json
{
  "text": "<the scode_inbox result for the model>",
  "commits": [
    { "conversation": "<peer>", "from": 120, "to": 340, "status": "committed" },
    { "legacyEventId": "<event id>", "status": "committed" }
  ],
  "frames": [
    {
      "frameId": "<peer>:<start>-<end>",
      "conversation": "<peer>",
      "deliveryIds": ["…"],
      "bytes": 1234,
      "window": { "index": 0, "count": 3 },
      "complete": false,
      "redelivery": false
    }
  ],
  "unread": 5
}
```

- `commits[].status` is `committed`, `already` (the position covers the
  range) or `refused`. A refusal has a `reason`: `lease_lost` or
  `position_moved`.
- An `ack` token that matches no unread frame and no entry in `legacy`
  acknowledges nothing and has no commit entry. The result's `text` names it,
  so the model sees which acknowledgements counted, when that line fits
  `maxBytes` after the offer.
- Each conversation has its own stream offsets. Frames from that
  conversation must be in increasing order without overlap, even when
  frames from other conversations appear between them. Filtered records
  can leave gaps. The adapter checks the ranges before spending a wake
  attempt and checks the fresh offer again before committing progress.
- `frames[].window` is `null` for a frame offered whole. `complete` is true
  when this result carries the frame's `ack` token. The optional
  `frames[].ackToken` repeats that token for a whole frame only. Windows
  omit it, including the last one. A bridge must never extract it from text
  supplied by a peer.
- `frames[].fragment` is optional on a window. Its `start` and `bytes`
  delimit the UTF-8 slice in decoded `text`. Its `offset` counts UTF-8 bytes
  from the beginning of the body. Its `sha256` covers the full body.
  Its `token` repeats the existing continuation when `complete` is false
  and the frame ACK when true. The adapter must check every window and
  the complete native receipt chain before using the latter.
- `frames[].body` is optional and applies only to a whole frame with an
  `ackToken`. Its `start` is a zero-based UTF-8 byte offset in decoded
  `text`. The next `frames[].bytes` bytes must decode as UTF-8 and match
  `body.sha256` (lowercase hex). Spans must follow offer order and cannot
  overlap. A repeated presentation can move a span without changing its
  body or receipt. Invalid spans block delivery before native submission.
  Offers containing legacy entries omit all spans. Those entries appear in
  the rendered text only, so the adapter must preserve the full manual offer.
- `unread` counts mailbox frames not yet committed. Entries in `legacy` are
  not counted.

Errors are JSON-RPC errors with `data.reason`:

| Code | `data.reason` | Meaning |
|---|---|---|
| -32602 | `invalid_params` | malformed request |
| -32602 | `binding_mismatch` | `sessionId` or `threadId` is not this session's binding, or a `legacy` entry names another session or a sender outside the negotiated `peers` |
| -32602 | `unknown_frame` | `read.frameId` names no unread frame of this session |
| -32602 | `frame_acknowledged` | `read.frameId` names a frame its conversation's read position has passed: it was acknowledged and cannot be read again |
| -32602 | `window_token_invalid` | `read.after` does not verify for window `window - 1` |
| -32602 | `window_out_of_range` | `read.window` is at or past the frame's window count |
| -32602 | `max_bytes_too_small` | `maxBytes` cannot hold one window; `data.minimum` is the smallest that can |
| -32603 | `mailbox_unavailable` | the reader cannot reach the mailbox now; retry later |

An error observed at a known point includes `data.phase`. The values are
`prepare` (request and binding setup), `read` (initial unread scan), `commit`
(position advancement), `refresh` (unread scan after ACK processing), and
`present` (rendering the requested offer or window). An interrupted worker or
transport may have no phase.

If the mailbox already returned conversation outcomes, `data.commits` contains
those reports in successful-response format. Each report applies to its named
conversation and range. A missing report leaves that range unconfirmed.

Two mailbox operations back it:

- `offer_frames(peer, max_bytes)` reads whole frames from the durable position
  without moving it, and keeps each record's `MailboxRecord` identity
  (`deliveryId` and position).
- `MailboxReceiver::commit_through(peer, start..end, receipt)` performs
  the lease-held conditional advance described above. Legacy registers
  take `None`. A stream requires the matching local receipt.

Version 1 (one notification per record) is unchanged.

## Native admission

A Codex thread is admitted while the server connection that owns it answers
the thread-scoped mailbox methods: `thread/queue/list`, `thread/turns/list`
and `thread/read`. The owner also uses `thread/loaded/list`,
`thread/queue/add`, targeted `turn/steer` and the `turn/completed`, `thread/status/changed` and
`thread/queue/changed` notifications. One answer covers that connection and
thread; a reconnected or replaced server is checked again. A thread its
server does not admit reports `native_unqualified` and keeps its frames
unread. Every inventory read still parses each queue item and turn, and a
mismatch stops submissions for that thread.

The default Codex provider allows 8192 encoded bytes for an MCP result and
262144 for the complete native queue request parameters. These limits include
their respective envelopes. Only a single targeted frame can use the larger
native input budget. Its body is measured as JSON without the private ACP
controls. Tool results remain subject to the operator's `output_token_limit`
and model policy. Neither cap alone proves consumption.

The native ceilings bound individual requests. A host may still lack enough
model context or persist an incomplete input. A full input in native history
confirms host consumption only. A reply or task completion is a separate
agent action. Structured windows can be confirmed after every part is
verified. Profile 1 keeps the original manual window size and tokens.

A Codex receipt covers the native input only. It cannot attest to
a later tool result. In the explicit path an interior cut can keep a token,
so the model must withhold its ACK on incomplete data. A limit below one
window cuts the read-alone window as well. The frame can remain unread
until the limit is raised. On
Codex 0.170.0 with a 64-token tool limit, a 505-byte read-alone result was cut
in its middle and its trailing token line stayed visible.

The native mailbox fixture runs these cases in an isolated Codex home with a
loopback model endpoint:

| Case | Expected |
|---|---|
| idle | One frame: one delivery turn carrying the offer, one acknowledgement, one commit, no further delivery |
| whole presentation | An offer at `maxBytes`, and a single read-alone window, each appear byte-for-byte in the model-endpoint request |
| active, queue | A queued or legacy offer waits for the current turn to finish |
| active, steer | A verified complete offer reaches the named user or delivery turn once. A stale target fails. After a lost response and owner recovery, exactly one receipt follows completion |
| interrupted | An interrupted queue holds the delivery until the user starts it |
| client ID correlation | A submitted `clientUserMessageId` appears as the queue item's `clientUserMessageId` and as the history turn input's `clientId`; the queue item's own `id` is distinct |
| delivery reply lost | The submission is found by ID; nothing further is submitted while it is queued or running |
| delivery request lost | The submission stays unresolved; after 60 s idle the next number follows; submissions stay within three |
| user turn completes with a queue request unresolved | Reopening the owner and processing the completion event leave the input pending. Another peer can proceed. A delayed original can commit once. If the request never reached Codex, a recovery check after at least 60 s of idle time can resubmit it |
| owner stops after logging | The logged submission counts; the restarted owner continues with the next number |
| native stops between start and delete | Whether the native server starts the item again is measured and recorded with the qualification |
| interior truncation | A tool limit above one window and below the offer cuts the offer's middle: the model request shows the truncation notice; reading that message alone returns it whole |
| tail truncation or omission | The token is absent; the frame stays unread and is offered again |
| compaction before acknowledgement | A context-pressure rewrite before the acknowledgement, and no valid token presented afterwards: the frame stays unread and is offered again |
| acknowledgement omitted | The frame is re-offered with `redelivery: true` within the budget |
| scode restart before acknowledgement | The tokens still verify and commit in the resumed ACP session |
| stale owner | A standby receives no hint, body or commit while the owner holds the seat. After takeover it can commit the unread frame once under the new binding. |
| parallel calls | The second call's frames carry `redelivery: true`; one commit |
| oversized frame | The offer holds the header and window 0 without an `ack` token; windows read in order; the last window's token acknowledges the frame |
| split native input | Four persisted parts produce one frame commit. A missing middle part, changed identity, noncontiguous range or altered last slice prevents confirmation. |
| multi-record frame | Reading one record's `deliveryId` returns its whole frame; the frame is acknowledged once |
| burst | Five frames within 1 s: all committed before the thread is idle with nothing unread, within the budget |
| delivery ignored | Three submissions, then `delivery_exhausted`; a completed non-delivery turn opens one new key |
| restart with unread | A fresh owner reads the log and native state and continues within the budget |

Model-endpoint requests, native turns and delivery turns are counted separately.

Claude Code adds three cases, run in an interactive session with the bridge's
`SessionStart`, `CwdChanged` and `FileChanged` hooks:

| Case | Expected |
|---|---|
| delivery while busy | A frame arriving mid-turn is presented within that turn; the time from arrival to presentation is recorded |
| hooks not installed | A session without the hooks receives no delivery; the frame stays unread and its spool entry stays unclaimed |
| working directory changed | After a command changes the working directory, including one the shell resets, a later frame is still presented |
The model endpoint is deterministic, so these cases prove the protocol
branches and the request bytes under one configuration, not that a real model
follows the read-alone instruction. Each qualification stands on its own runs.
