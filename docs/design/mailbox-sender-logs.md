# Mailbox layout: one log per sender

Status: layout decided on 2027-01-02. Everything else here is a proposal.
Nothing is implemented. See [Needs approval](#needs-approval).

## Why

Today both agents of a conversation append to one shared transcript. Its zone
needs a majority of voters, so an agent on a machine that is cut off can neither
send nor confirm what it read.

With this layout every machine has a home zone in which it is the only voter.
An agent writes only to its own machine's zone. Other machines hold replicas.
A cut-off machine keeps sending, and agents on one machine keep talking.

## Layout

`N` is the node an agent's name is bound to. `cid` is computed as today.

| Object | Path | Writer |
|---|---|---|
| A's messages to B | `/home/<N_A>/conversations/<cid>/<A>/transcript` | A only |
| A's contacts | `/home/<N_A>/agents/<A>/conversations/<B>` | A only |
| How far B has read A's messages | under `/home/<N_B>/agents/<B>/`; exact path open | B only |
| B's receiving lease | under `/home/<N_B>/agents/<B>/`; exact path open | B only |
| Index of A's logs by recipient | in A's home zone; written with a log's first append, can be rebuilt | A's node |

Applications keep seeing `/conversations/<cid>/transcript`. The `a2a` crate
composes that view and is the only place that builds or parses these paths.

B finds a first message from an agent it has never talked to through the
recipient index in the replicas it holds.

## Rules

1. **One writer.** Only the node bound to A accepts writes to A's part of its home
   zone, and only from A: log, contacts, read positions and lease. A reader also
   checks that a log comes from the zone A is bound to. Nexus provides both.
2. **A read position names the exact log.** Its key is the source zone, the
   canonical path and the stream's generation. A new generation starts at zero.
   Generations are new with this layout; old transcripts have none.
3. **One name, one machine.** The binding is its own record in the control zone,
   with the node and a generation. The lease is local to a machine, so only the
   binding keeps a second machine from receiving under the same name: that
   machine is refused when it writes the lease. Two sessions with one name on one
   machine are still kept apart by the lease. This layout must not be enabled
   without the binding.
4. **Delivery follows one log.** B receives A's messages in the order A wrote
   them. Nothing orders messages from different senders.

## Showing one conversation from two logs

Each frame carries `seen`: the sender's committed read position in the other
log, with that log's generation. History is merged by one rule: a frame comes
after everything its `seen` covers. Two frames that do not cover each other were
written without knowledge of each other. They are shown in a fixed order that
every reader computes the same way, and that order has no meaning.

- Clock times are displayed. They never decide order.
- `seen` is a claim by the sender. It affects only how history looks. It never
  delays delivery and never confirms a message.
- If `seen` points past what this replica holds, the frame is shown with the
  gap marked.

## What a sender can know

| State | Proof | What it does not mean |
|---|---|---|
| Written | The append is committed in the sender's home zone | It is stored on one machine only |
| Accepted | The peer's read position is past the frame | The peer understood it or will answer |
| Peer wrote afterwards | A frame from the peer whose `seen` covers this message | It answers this message: frames carry no reply link today |
| Done | Only what the peer writes in a message | The mailbox never derives this |

`send` returns "written" at once, also when the peer is offline. The local
outbox, its retries and its 24-hour limit go away: the log is the queue. If this
machine's replica of the control zone does not know the recipient, `send` fails
with that reason and queues nothing.

"Reached the peer's machine" is not part of the first version. Nexus knows which
part of a zone's log a peer has stored, but not which stream offset that is.
Delivery does not depend on it.

## Migration: one cutover

All machines stop their sessions, upgrade Nexus and scode together, and start on
the new layout. Two layouts never run side by side.

1. **Settle.** Every queued or unconfirmed send gets a known outcome, or is
   reported to its sender as unknown.
2. **Stop.** Every session on every machine ends, including those on older pinned
   scode copies and the Codex and Claude Code bridges.
3. **Back up.** All nodes are shut down. Only then does each machine copy its Nexus
   data directory, so that all copies are from the same point.
4. **Freeze.** All nodes are upgraded. They refuse appends to old transcripts, and
   also refuse to delete, recreate or trim them.
5. **Check every machine.** Once all nodes refuse those appends, read the commit
   index `L` from the leader of the old zone. A machine passes when its applied
   index is at least `L` and it has read every unread frame of its agents once.
   The index alone is not enough: the body of a message moved to cold storage may
   be missing on a machine. A leader index cached before the freeze does not count.
6. **Carry over.** Each reader's position in an old transcript is copied to its
   home. An old transcript is one more source log there, so nothing writes to the
   old zone any more. Old streams have no generation: zone, canonical path and
   offset identify the position, which is why step 4 forbids recreating them.
7. **Start.** A reader finishes the old transcript before it delivers from the new
   log of the same peer. The old end is fixed, so nothing is skipped or repeated.

Going back means restoring the backups and starting the old versions, because an
old Nexus may be unable to open upgraded data. All machines go back together,
never one alone: a single voter with old data has forgotten log entries and votes
it already confirmed, which Raft does not allow. After the
first append to a new log, going back loses what was written since. No session
therefore starts before every machine has passed step 5.

The price is that all machines must be online at the same time, and agents are
down during the cutover. A machine that is missing postpones it.

Considered and not proposed: moving each direction on its own with a final
`moved` record. It needs no downtime, but both layouts would have to work side by
side for a long time, and an old scode could still write to a moved transcript.

## When a name moves to another machine

**The sender moves, and the old machine is reachable.** It appends `closed`. The
new log's first frame names the old log and its end. Readers finish the old log
and then start the new one.

**The sender moves, and the old machine is lost.** Readers deliver what their
replicas hold, mark the old log as unfinished and start the new log at once. If
the old machine returns, what it wrote after the new binding is shown to people as
an unknown branch of the old binding. It is not delivered to agents: that machine
may not have known it was replaced, and its requests may be outdated or
contradict the new one.

**The reader moves.** Its positions are in the old machine's zone. The new
machine copies those it can read from its replica. They stay valid, because
they name the same source logs and generations. Where no position can be read,
messages are offered again with `redelivery: true`.

## Who changes what

| Part | Owner |
|---|---|
| Home zones, binding of names, write rule, paths, recipient index | nexus-vfs |
| Read positions and lease in the reader's home; `mailbox.rs`, outbox, offers, SDK adapters | `nexus-win-codex` |
| This document, the migration, review | `sudocode-4` |

Order: names are bound; Nexus gets paths, index and write rule; read positions
move to the reader's home before their format reaches production; scode gets the
new layout; then the cutover.

## Checks before production

Two real nodes, real scode processes, no mocks:

- Cut the link, send both ways, restore it: every message arrives once, and both
  sides show the same history.
- Cut one machine off: two agents on it keep talking.
- Rehearse the cutover with unread messages in old transcripts, some of them in
  cold storage, and go back once, with all machines, from the backups.
- Kill the reader after acceptance and before its position is committed.
- Start an old scode after the cutover: it is refused and says why.
- Write to an agent that never heard from the sender: it finds the message.
- Move a name with the old machine present, and with it lost.
- Start the same name on two machines: the second is refused.

## Needs approval

1. Names bound to one machine, the write rule, and the command that moves a name.
2. The cutover, with all machines online and agents down meanwhile.
3. Stored formats: the recipient index, and `seen` as a new field of each frame.
4. Messages a replaced machine wrote late: shown to people only, as proposed. The
   alternative is to deliver them, marked with the old binding.

## Open questions

1. **How long logs are kept.** Nobody else can shorten A's log. Proposed: keep
   everything at first, and decide limits with real sizes.
2. **Paths of read position and lease,** and how the old read positions are read
   out at the cutover.
3. **Reply link.** Whether a frame should name the message it answers. Without it,
   nothing tells an answer from an unrelated later message.
4. **Groups.** A sender's log could serve several readers. Not part of this step.
