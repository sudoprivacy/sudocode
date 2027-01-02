# Mailbox layout: one log per sender

Status: layout decided on 2027-01-02. Everything else here is a proposal.
Nothing is implemented. See [Approval](#approval).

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

Each log has its own order. Across the two logs there is no order that delivery
depends on. History shows the frames by time, and that is a display choice only:
clocks of two machines can disagree.

Messages carry no read position. Read progress belongs to Nexus, which stores it
under the receiving lease and does not hand it to applications. A field filled in
by the sender would be a second, unchecked copy of it.

If a dependable order is wanted later, Nexus can provide it: an agent's log and
its read positions share one home zone, so Nexus could record the position
together with each append. That is an [open question](#open-questions).

## What a sender can know

| State | Proof | What it does not mean |
|---|---|---|
| Written | The append is committed in the sender's home zone | It is stored on one machine only |
| Accepted | Nexus reports the peer's read position past the frame | The peer understood it or will answer |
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
the old machine returns, it learns from the control zone that the name has moved.
It then refuses further writes under that name and closes the old log. Readers
deliver the rest of the old log once. Each of these messages names the old machine
and the time it was written, and none is mixed into the new log.

**A machine removed from the cluster,** for example because it was stolen, can
deliver nothing any more, late messages included.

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
- Move a name with the old machine present, and with it lost. When the lost one
  returns, its late messages arrive once, marked, and it accepts no new ones.
- Remove a machine from the cluster with unread messages in its log: none of them
  is delivered afterwards.
- Start the same name on two machines: the second is refused.

## Approval

Approved on 2027-01-02: one machine per name with an explicit command to move it,
the cutover with downtime, and late messages delivered with a mark.

Still needed: the date of the cutover, and the stored format of the recipient
index.

## Open questions

1. **How long logs are kept.** Nobody else can shorten A's log. Proposed: keep
   everything at first, and decide limits with real sizes.
2. **Paths of read position and lease,** and how the old read positions are read
   out at the cutover.
3. **Order across the two logs.** Whether Nexus records the sender's read position
   with each append, or showing frames by time is enough.
4. **Reply link.** Whether a frame should name the message it answers. Without it,
   nothing tells an answer from an unrelated later message.
5. **Groups.** A sender's log could serve several readers. Not part of this step.
