# Mailbox layout: one log per sender

Status: layout decided on 2027-01-02. The rules below are a proposal under
review. Nothing here is implemented.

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
| How far B has read A's messages | in B's home zone; exact path open | B only |
| B's receiving lease | in B's home zone | B only |

Applications keep seeing `/conversations/<cid>/transcript`. The `a2a` crate
composes that view and is the only place that builds or parses these paths.

## Rules

1. **One writer.** Only the node bound to A accepts an append to A's log, and
   only from A. A reader also checks that a log comes from the zone A is bound
   to. Nexus provides both checks.
2. **A read position names the exact log.** Its key is the source zone, the
   canonical path and the stream's generation. A new generation starts at zero.
3. **One name, one machine.** The receiving lease is now local to a machine, so
   it cannot stop a second machine from receiving under the same name. Only the
   binding of the name can. This layout must not be enabled without it.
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
| Reached the peer's machine | The peer's node has applied the log up to this frame | No agent has seen it |
| Accepted | The peer's read position is past the frame | The peer understood it or will answer |
| Peer wrote afterwards | A frame from the peer whose `seen` covers this message | It answers this message: frames carry no reply link today |
| Done | Only what the peer writes in a message | The mailbox never derives this |

`send` returns "written" at once, also when the peer is offline. The local
outbox, its retries and its 24-hour limit go away for conversations on this
layout: the log is the queue. A message that has not reached the peer's machine
stays visible as such, with the time it was written.

"Reached" needs a new answer from Nexus: up to which offset a given node has
applied a given stream.

## Migration

Each direction of a conversation moves on its own. Moving is per agent and not
per machine, because one machine runs several scode versions at a time.

**Before A may move A→B**

- Both nodes have home zones, and both names are bound.
- B has published in its home zone that it reads sender logs.
- Every earlier send from A to the old transcript has a known outcome. One
  unknown outcome postpones the move.

**The move**

1. A creates its log.
2. A appends `moved` to the old transcript, with the new log's zone, path and
   generation. This is A's last record there. It needs the old zone's majority;
   without it, A stays on the old layout.
3. B reads the old transcript up to `moved`, then A's log from zero. The old
   transcript has one order, so nothing is skipped or delivered twice.

**After the move**

- B keeps watching the old transcript until both directions have moved and both
  read positions are past both `moved` records. It is then read-only history and
  is shown before the two logs.
- A downgraded scode could still write to the old transcript. B delivers such a
  record and reports the late writer. It does not drop it.
- Before step 2 the move can be abandoned at no cost. After it, A needs a
  version that knows sender logs.

## When a name moves to another machine

**The sender moves, and the old machine is reachable.** It appends `closed`. The
new log's first frame names the old log and its end. Readers finish the old log
and then start the new one.

**The sender moves, and the old machine is lost.** Readers deliver what their
replicas hold, mark the old log as unfinished and start the new log at once. If
the old machine returns, its remaining frames are delivered late and marked with
the old binding.

**The reader moves.** Its positions are in the old machine's zone. The new
machine copies those it can read from its replica. They stay valid, because
they name the same source logs and generations. Where no position can be read,
messages are offered again with `redelivery: true`.

## Who changes what

| Part | Owner |
|---|---|
| Home zones, binding of names, write rule, paths, "reached" | nexus-vfs |
| Read positions and lease in the reader's home; `mailbox.rs`, outbox, offers, SDK adapters | `nexus-win-codex` |
| This document, the migration, review | `sudocode-4` |

Order: names are bound; Nexus gets paths and the write rule; read positions move
to the reader's home before their format reaches production; scode reads both
layouts; then directions move one by one.

## Checks before production

Two real nodes, real scode processes, no mocks:

- Cut the link, send both ways, restore it: every message arrives once, and both
  sides show the same history.
- Cut one machine off: two agents on it keep talking.
- Kill the sender between steps 1 and 2, and between 2 and its first new frame.
- Kill the reader after acceptance and before its position is committed.
- Run an old and a new scode for the same pair, in both directions.
- Move a name with the old machine present, and with it lost.
- Start the same name on two machines: the second is refused.

## Open questions

1. **Lost machine returns with unread messages.** Proposed: deliver them late and
   marked. The alternative is to ignore everything from a replaced binding,
   which is safer if the machine was stolen.
2. **How long logs are kept.** Nobody else can shorten A's log. Proposed: keep
   everything at first, and decide limits with real sizes.
3. **Where the read position lives,** and whether its stream generation is
   already exposed to scode.
4. **Reply link.** Whether a frame should name the message it answers. Without it,
   nothing tells an answer from an unrelated later message.
5. **Groups.** A sender's log could serve several readers. Not part of this step.
