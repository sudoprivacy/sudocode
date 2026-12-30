# Standalone nexus-A2A E2E

End-to-end tests for the standalone-`scode` ↔ nexus A2A path: a terminal `scode`
dials a real `nexusd-cluster` as a plain gRPC client and sends/receives over the
replicated `/conversations/<id>/transcript` DT_STREAM each pair shares (`NEXUS_A2A_*` env; off by
default). The transport lives in `runtime::mailbox` +
`nexus-vfs-client`; the send half feeds `CliToolExecutor` via the same
`handle_send_message` the co-host uses.

## Layers

| Layer | Command | LLM? |
|---|---|---|
| Live client round-trip | `e2e/nexus-a2a/run.sh` | no |
| Managed scode subprocess | `e2e/nexus-a2a/run-managed-subprocess.sh` | scripted by default |
| In-process cohost | `e2e/nexus-a2a/run-cohost.sh` | scripted by default |
| Cross-node replication and PTY duet | `e2e/nexus-a2a/run-cross-node.sh` | scripted by default |
| Offline message before first receiver start | `bash e2e/nexus-a2a/run-live-offline.sh` | funded, real model |
| 2-LLM co-host duet | `SUDOROUTER_API_KEY=… SCODE_BIN=… e2e/nexus-a2a/run.sh` | yes (gated) |

The **live round-trip** (`mailbox_nexus_live`, an ignored `runtime` integration
test) is the piece unit tests can't cover: it drives `Mailbox::ensure_inbox` +
`Mailbox::send` + `Mailbox::poll` through a real gRPC server and a real
DT_STREAM. `run.sh` brings the daemon up, waits for a writable single-voter
leader, and runs it; it is deterministic and always safe to run.

The seven independent commit/stall/receiver-seat fault cases run with the
repository's checksum-pinned nextest runner. They overlap the independent CLI
journeys after restart, with one serial CLI lane and at most three fault workers
(at most four test cases at once). `SCODE_ACCEPTANCE_TEST_THREADS=1` runs the CLI
lane and fault batch serially; caps of two or three reserve one worker for CLI.
Before either lane starts, Cargo prepares the same pinned test binaries and the
seven-case inventory. Execution uses nextest's build metadata, so a CLI build
holding Cargo's target lock cannot delay the real lease clocks. The fresh handoff
binds source file contents, binary and metadata hashes, manifest and exact cases;
drift is refused before execution and checked again before a successful result.
Preparation and execution times are recorded separately and included in the total.
Compiler settings supplied by the caller, including unset Cargo defaults, survive
the shared executor boundary; owned desktop checks still explicitly use one job.
They keep their original real daemon, lease clocks, assertions and deadlines;
daemon restart and SIGSTOP remain serial. The batch requires all seven ignored
case names before execution and all seven successful JUnit results afterward.
Retries are disabled. The first failure cancels this independent batch and the
other CLI/fault lane through the shared process supervisor. Both lanes must pass
before the later SIGSTOP probe; the outer harness still closes its owned private
daemon. Cancelled cases are
not passes. This path requires Python 3 and `psutil`, like the acceptance tooling;
the queue installs `psutil==7.2.2` explicitly before starting either lane.
`mailbox_faults_acceptance.py --output FRESH_DIRECTORY` exercises the executor
using real Cargo/native control processes, including both failure directions,
bounded overlap, a real held Cargo lock, caller compiler defaults, explicit
single-worker serialization, invalid inventory/caps and changed prepared inputs.
Stage logs and command receipts are retained under the existing fault artifact's
`stages/` directory. An existing output directory is refused before either lane
starts, preserving previous evidence. These controls add no product daemon coverage.
Harness-only edits are validated by the real Linux queue journey and the
author's realistic harness acceptance. They omit unrelated native workspace
Cargo/PTY reruns; mixed Rust changes still require those native suites.
The shared supervisor and command executor are registered as daemon CI inputs,
so edits to those newly consumed modules also retain real caller acceptance.

The funded offline script uses a private `SUDO_CODE_CONFIG_HOME` containing the
normal proxy configuration, `SCODE_LIVE_AUTH_PROFILE`, and `SCODE_LIVE_MODEL`.
It starts the pinned daemon with mTLS, waits for its writable data plane, and
runs the existing two-CLI PTY journey. The sender's real model stores the exact
message before the receiver first starts; the receiver's real model consumes
it and commits its durable reader position. A skipped journey fails this script.
The live API CI job runs it on main and on authorized workflow dispatches.
Participant fixtures share one live-test permit while keeping separate homes,
configuration and workspaces, so independent tests remain serialized.

The same harness runs `fs_record_log` against four independent mTLS clients,
appends 32 large JSON records to a new WAL with unlimited retention, restarts
its owned daemon, and checks every record and the next committed cursor. It
rejects a regular-file path instead of falling back to read/concatenate/write.
Native record locking and interrupted-write recovery use real subprocesses in
the regular `cargo test --workspace` suite on all three operating systems.

`shared_history_records` uses the same restart to verify two contexts of one
durable SID. A runs a real child tool while B restores the completed prefix and
compacts its own continuation. Restart preserves both completed branches and A's
real tool-result association. The same restart also exercises product Session
and ConversationRuntime persistence, including a real subprocess tool and cold
restore after sibling compaction. CLI/cohost admission, completion ownership
and release adoption retain their separate acceptance checks.

On Linux the harness also uses `strace` to fail the actual native append's
`fdatasync`. Replay must successfully sync that same file before allowing a
real file effect. CI installs the injector; local Linux runs need `strace`.

The cross-node harness boots two authenticated daemons. It checks an idle tail,
a peer write that wakes it, four concurrent tails receiving all 128 ordered
messages, and a reverse acknowledgement. It then runs two real scode processes
and verifies that the receiver displays the sender's message. CI runs this
workflow against the daemon release pinned in Cargo.lock. Failures include
daemon log tails; set `NEXUS_A2A_KEEP_WORK=1` to retain the temporary data and logs.

## Paired VFS peer stream qualification

The Windows integration branch builds a Windows x64 release archive from
one exact Nexus VFS revision. A second runner verifies the archive and
both executables. In disposable checkouts it creates a local Git tag at
that revision, resolves all 11 VFS dependencies against the tag and puts
the preview checksum in the runtime manifest. The regular `fetch-daemon.sh`
reads the archive from a local file URL with `NEXUSD_BIN` unset.

Each journey uses fresh identities. The two-node tests run both authenticated
daemons on one Windows runner. Cross-machine acceptance is separate. Updating
the shipping pins requires a published VFS tag and matching checksums for
all supported platforms.

* `live_migrated_peer_receipt` exercises the receiver directly and checks
  ownership, replay and delivery across a change of receiving instance.
* `live_streams_fair_admission` fills the isolated founder's receiver
  with 130 authenticated senders. A directory-first scan refills the
  same vacancy twice, keeping two contacts waiting. The ACP receiver
  gives the next two openings to those contacts while preserving the
  order and identity of outstanding offers. Another WebSocket on that
  process takes over with just one allowed sender, outside all 128 held
  proofs. A fresh receiver verifies the five positions after shutdown.
* `live_stream_tail_admission` takes over that receiver. It holds 128
  proofs and starts two native conversation workers in a known order.
  An existing head can still retry. Two commits admit those workers
  before a hot successor. Shutdown releases the waiting worker, and a
  new receiver verifies the positions of the five contacts.
* `live_streams_repl_consumes_offline_frame` sends before launching the
  native terminal and waits for its mock-backed turn to answer and exit.
* `live_streams_acp_pending_offer_and_handoff` exercises the real ACP stdio
  server. It checks version refusal, late credential publication, a changed
  storage declaration, an idempotent send, a long offer, redelivery and commit.
  After the first handoff at position 2, the new receiver waits on the contact
  directory and the empty stream together. A delayed append must yield a VFS
  hint. A timeout followed by a successful scan still fails the check. The
  receiver then reads the new input and commits it before handoff at position 3.
  With two nodes it also kills the ACP child after an uncommitted offer.
  The other node waits for natural expiry under the original 60-second
  limit. The successor keeps that exact offer pending beyond the first
  30-second grant. Its worker must renew the lease, exclude a contender
  on the original node and commit the retained proof before the offline
  message can advance the position to 5.
* `live_streams_host_consumption` requires the TypeScript SDK test bundle
  (`npm ci`, then `npm run build` under `sdk/typescript`). Two real ACP children
  exchange messages through the node. The production Codex and Claude adapters
  see scripted native queue/history pages and a fixture Claude transcript.
  Queuing, claiming hook output and storing truncated text must leave the head
  unread. Each adapter closes and its ACP child exits before the native
  fixture records the complete input. A new adapter and child reload the
  same ACP session, verify the same frame and delivery IDs and commit once
  without submitting another wake. Independent receivers then check both
  durable positions at 2. The default case ends here and needs no installed
  Codex or Claude Code application.

Native push and ACP both ask VFS to watch the contact directory and the
streams that returned empty during the scan. The receiver releases its
mutex while waiting so that commits and renewals can proceed. An offered
head never serves as an idle target. A hint, timeout or failed wait leads
to another scan. Only a verified receipt advances a position.

### Native clients on the Windows runner

With `SCODE_NATIVE_PAIR_CONFIG` set, the two-node job continues on the
same two accounts and transcript. It verifies the downloaded executables
and runs each case with private host profiles and local model endpoints.
The endpoints prescribe tool calls and check the input the clients send
to the model. They use no provider accounts.

| Case | What the test observes | Positions after handoff |
|---|---|---|
| `host-pair` | The SDK sends to Claude Code. Claude Code replies through MCP and the Codex mailbox owner wakes its thread. | 4, 4 |
| `host-tools` | The native Codex session calls `scode_agent_list` and `scode_send` with Claude Code offline. A new receiver reads and commits that message. | 5, 5 |
| `host-roundtrip` | Both native clients use their packaged MCP bridges. Claude Code receives the full message before its model is allowed to reply. The original Codex thread must be idle with an empty queue at that point. | 7, 7 |

In the last case the driver starts only the outbound turn. The return must
produce one journal entry and a separate completed turn on the same thread,
with the same receiver process and ACP session. The test checks the client
ID and full stored input against the actual model request. Both clients
must expose exactly the two peer tools. After each handoff independent
authenticated receivers check the positions, empty tails and absence of
legacy reader files.

The two-node run repeats the host cases with one process on the joiner
and the peer on the founder. While the joiner holds the receiver
lease, the same identity must fail to acquire it through the founder.
After release a fresh connection through the founder must observe exactly
the same consumed position and an empty pending prefix. Both daemons run
on the same Windows runner. Cross-machine wakeup and macOS behavior need
separate evidence. Both admit the new WAL format only on their
disposable stores. A keyed append requires every member to opt in. Once a
zone adopts that format, the previous release cannot reopen its data.

## Prereqs

- Rust toolchain and Bash. The harness runs Rust integration tests and real PTYs
  against local daemon processes.
- `run.sh` and `run-cross-node.sh` download the daemon release pinned in
  Cargo.lock. Set `NEXUSD_BIN` to use an existing matching binary.
- `run-cohost.sh` builds the co-host from this checkout unless
  `NEXUSD_COHOST_BIN` is supplied. Building it requires `protoc`; the release
  workflow uses version 3.20.2 on macOS and Windows.

## Run

```sh
e2e/nexus-a2a/run.sh                         # deterministic, no LLM
# full 2-LLM duet (real scode -> daemon-hosted co-host that LLM-replies):
SUDOROUTER_API_KEY=sk-…funded… SCODE_BIN=$(pwd)/rust/target/debug/scode \
  e2e/nexus-a2a/run.sh
```

## Notes / gotchas

### Managed subprocess acceptance

`run-managed-subprocess.sh` asks the real `ManagedAgentService` to launch this
checkout's scode executable with `acp`. It uses a session credential and the
same managed ACP endpoint as an in-process host. The workflow verifies an
actual OS PID, a fresh file read, cancellation of a running shell without
terminating scode, managed shutdown and OS process exit. It then starts a new
process, loads the saved ACP conversation, checks that the next model request
includes the original assistant answer and reads the changed file. An empty
test selection fails the harness.

The same authenticated daemon also runs `pty_managed_native_live`: the real
`scode managed` entry starts a CLI in an existing PTY, reads a fresh file into
native scrollback, accepts an ACP prompt in that same session, then closes through ACP
and retires its instance. On Unix it also checks the actual process tree has
exactly one scode, owned by the terminal. The same authenticated daemon runs
`pty_managed_native`, which exercises managed revocation,
active cancellation, shared input, competing question/permission answers,
late initialization while a terminal question or permission is pending,
transcript switching and unchanged provider prefixes. These journeys use actual
service admission and the shared framed controller; their fixture does not
supply a private grant. A gated model stream must deliver the first text delta
separately and the complete, ordered Unicode response in fewer notifications
than source deltas. The controller must receive the tail before the provider
can finish. A stopped external reader additionally exercises native
draft editing, streamed output and resize until actual stream retention rejects
its stale cursor, followed by authenticated cancellation and retirement. This
does not establish a memory bound for every upstream queue. The harness requires
every selected interaction and native lifecycle/retention test to pass.
The input subscription cases exercise ordinary terminal and ACP prompts before
opt-in, then require changed projections and committed/finished events after
opt-in while refusing duplicate snapshots with unchanged contents.
They run in the authenticated Linux merge-queue
job; the native workspace retains the ordinary resource-scope PTY.

That job also requires `NEXUS_A2A_NATIVE_BENCHMARK_DIR`: the same release
executable is measured first as direct/direct calibration, then direct/managed.
Separate paired matrices cover a management-only connection and an initialized
ACP frontend consuming the same session's output. Both modes run the core and
sustained stress profiles plus browser interaction. The latter waits for the
actual initialize/session-list handshake and explicit input subscription before
timed phases and requires a receipt containing model-output and input-delivery
notifications. The browser journey also requires an actual question and its
dismissal after the terminal answers. The frontend retains
counts, not an accumulating output history; its own process is an observer,
outside application accounting.
Each profile first compares two direct launches. If this calibration is too
noisy, the runner keeps its report next to the profile directory and allows up
to two fresh calibrations. A measured direct/managed failure ends that profile
on its first attempt. The remaining profiles still run.

The shared terminal and browser observers retain their existing sampling,
noise checks and budgets, including actual typing and mouse selection.
Application resources include the CLI, descendants and the daemon's
additional CPU/RSS; browser resources are recorded separately. These additional
comparisons do not replace the fixed-baseline rendering gate. Reports and raw
samples are retained even on failure; independent matrices continue after a
failure, and any failed matrix makes the harness fail. Startup observations use a fresh fixture
and an already-running daemon; they do not measure cold OS caches or daemon boot.

The workflow uses the shared Rust test controller and runs from the existing
CLI A2A CI harness (`run.sh`), including CLI-only changes. It uses the pinned
cluster daemon and does not build the independent cohost package.
`NEXUS_A2A_MODEL_LIVE=1` runs the same assertions against
the explicitly configured real provider. The subprocess gets an isolated home,
configuration and workspace. Its provider and file tools use standalone scode
configuration; this case does not claim that it adopted the cohost's VFS model
mount or its control-plane `resume_session_id` capability.

### Model routing acceptance

`run-cohost.sh` builds this checkout's daemon, boots it with mTLS, provisions
`/model` using the node credential, and spawns a managed agent. Its normal mode
uses the local scripted provider and runs in Rust CI. For real model acceptance:

```sh
NEXUS_A2A_MODEL_LIVE=1 \
NEXUS_A2A_MODEL_URL=https://api.sudorouter.ai \
NEXUS_A2A_MODEL_KEY="$SUDOROUTER_API_KEY" e2e/nexus-a2a/run-cohost.sh
```

The live journey delegates a fresh VFS quote to a child, checks the parent's
JSON artifact, sends a second mailbox message that consumes it, and verifies
the resulting amount. It also reads the native requests persisted under
`/model` to prove that the parent and child crossed the mount. Task files live
in a fresh directory under the agent's replicated content mount; `/proc` alone
provides process metadata, not task storage. Missing
credentials fail this explicit live run. The disposable daemon is stopped on
exit; `NEXUS_A2A_KEEP_WORK=1` retains its logs and data for diagnosis.

The ordinary CLI journey uses the existing PTY harness and its isolated config:

```sh
cd rust
SCODE_TEST_BACKEND=live SCODE_LIVE_MODEL=claude-sonnet-4-6 \
  SCODE_LIVE_AUTH_PROFILE=sudorouter cargo test -p rusty-sudocode-cli \
  --test pty_model_workflow_live -- --ignored --nocapture
ANTHROPIC_API_KEY="$SUDOROUTER_API_KEY" ANTHROPIC_BASE_URL=https://api.sudorouter.ai \
  cargo test -p engine-host --test cohost_model_compaction live_checkpoint \
  -- --ignored --nocapture
```

The PTY journey verifies child execution, model result summarization, persisted
compaction, and a resumed artifact after removing the source file. The second
command exercises a live checkpoint through a real kernel model mount and
then refuses the next checkpoint by revoking that route. It covers the co-host
compaction client; the managed-agent mailbox has no `/compact` command.

**Driving the native scode REPL needs a PTY.** `printf 'prompt\n' | scode`
answers and exits — fine for one shot, and `--print` is the supported form of
it. A *persistent* receiver is the other half of a duet, and feeding it through
a pipe or a FIFO does not work: the REPL reads keys from the terminal, so the
line is never consumed, while the process stays alive looking idle. The A2A
receiver in that process still runs — its cursor advances — so the session looks
healthy and simply ignores you. Drive it through a PTY (`pty-expect`, as
`tests/pty_agent_duet.rs` does).
`scode acp` is a separate server entry: ACP clients drive it over protocol
pipes, without a terminal or a PTY.

**A receive cursor can outlive the stream it recorded.** `a2a-cursor-<agent>`
lives in the config home and survives a rebuilt cluster or a fresh data dir. A
saved offset ahead of the new stream's tail used to park the receiver forever on
an offset that would not arrive for a long time — no error, nothing to grep.
The poller now clamps to the tail and says so on stderr, but if you want a
receiver to start clean, give it its own `SUDO_CODE_CONFIG_HOME`.


- **`--identity-dir` fresh each run.** The compose passes fresh
  `--data-dir`/`--identity-dir` so the founder boots as a clean single voter
  (quorum = 1). A stale identity (or a *coexisting* host `nexusd-cluster` on a
  port Docker Desktop forwards into the container, e.g. `serve-local --port
  12022`) shows up as `Raft message send failed … localhost:12022` noise; it is
  benign (the daemon stays writable) but for clean logs run no other host daemon
  on a forwarded port.
- **Leader election takes a few seconds.** `run.sh` gates on the round-trip
  passing (up to ~2 min) before asserting — a fresh container is not writable
  the instant it starts.
- **Co-host duet needs a current nexus-vfs.** The daemon-hosted co-host agent
  bridges sync→async raft calls; on a *current-thread* runtime the old
  `bridge_block_on` (`raft/src/runtime_bridge.rs`) calls `block_in_place` and
  panics (`can call blocking only when running on the multi-threaded runtime`).
  Fixed on nexus-vfs main (flavor-aware `lib::rt`); the co-host image must pin a
  nexus-vfs at/after that fix. `scode`'s send half is unaffected — it reads/writes
  the DT_STREAM directly.
