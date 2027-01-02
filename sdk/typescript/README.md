# scode ACP client and MCP bridge

`@sudocode/acp` owns the reusable TypeScript client, direct A2A helpers and
stdio MCP bridge beside the scode ACP implementation. It is extracted from
Hydra's tested ACP runtime. Applications such as Hydra consume this package;
they do not maintain another connection, direct-call or peer-delivery implementation.

The runtime archive bundles its JavaScript dependencies. It needs Node.js 20+
and a separately verified full `scode` executable for the machine architecture.
It does not install Hydra, a terminal UI, a Nexus daemon or native Node addons.
Linux ARM64 (including DGX Spark), Linux x64, macOS and Windows use the same
JavaScript payload. CI runs actual stdio/package workflows on these platforms;
a new machine still needs its own scode, credential and transport acceptance.

## Receiver lifetime attached to an existing Windows frontend

For a fixed-session receiver which must retire with one original frontend,
capture its identity with `node dist/server.cjs --capture-receiver-owner PID`.
This read-only command returns `platform`, `pid`, decimal-string
`createdFiletime100ns` and `exe`. Place that object in `receiverOwner` in the
same private runtime config as `acpSessionId`.
Run the ordinary `--config` entry. There is no second launcher, identity
sidecar, repeated PID probe or application-maintained heartbeat.

The shared adapter verifies the exact identity and holds the original Windows
process handle. A timeout during initial qualification reports liveness UNKNOWN;
once ready, only the kernel exit event proves that the original owner exited.
Monitor failure is separately recorded and closes the receiver without claiming
owner exit. It never adopts a replacement PID. A named pipe keyed by the original
process identity and existing ACP session prevents duplicate receivers even when
the config is copied or renamed. Unconfirmed child cleanup retains ownership;
the lock is released after the owned receiver and monitor close successfully.
The monitor requests synchronization and limited query access, never termination
rights. Receiver EOF closes only its own helper. Windows PowerShell and .NET are
used from the OS installation, with no Python/psutil or native Node addon needed.
The helper imports the Utility module from that PowerShell installation and
qualifies its compiler and JSON commands, including under MCP's reduced environment.
If PowerShell exits before its synchronous compiler-bootstrap completion
marker, descendant cleanup remains UNKNOWN and the receiver lock is retained.
If initial qualification also failed, the cleanup error retains that original
error as its `cause` and includes it in MCP status and stderr. A later monitor
exit or repeated shutdown does not replace the first qualification failure.
The common CLI signal adapter waits for receiver cleanup before exiting.
Rejected cleanup keeps the original MCP endpoint available for status and
retains exclusivity; another graceful signal does not reinterpret failure as
success. Forced OS termination is outside this guarantee. The global inventory
owner uses this same shutdown adapter and releases its endpoint only after
startup and all owned connections finish cleanup.

MCP initialization remains independent of owner qualification and ACP startup;
tools refuse as `not_submitted` until ready. Once bound, the existing shared
same-SID connection recovery handles transport failure. Process lifetime,
native acceptance and model completion remain distinct.
Approval settings remain the responsibility of the original foreground launcher;
this observer does not set or authorize them. This option is Windows-only. The
global autojoin owner still follows native-root inventory, not one frontend PID.

## Claude Code attachment

Set it up with `scode a2a setup claude --issuer https://HOST:2126`, which runs
the command below from the package scode carries. Run directly, from the SDK
that should be installed, it is:

```sh
node /absolute/versioned/install/node_modules/@sudocode/acp/dist/server.cjs --setup-claude --issuer https://HOST:2126
```

`--issuer` is the node that issues agent names (the cluster founder). It is
needed once per machine; later runs read it from the enrollment grant. The
command finds the Nexus node record, `nexus-agent-enroll`, `scode` and `claude`
by itself (`--node-data-dir`, `--nexus-enroll`, `--scode`, `--claude-command`
and `--config-root` override). It creates the enrollment grant and operator
record if they are absent, writes the bridge config, registers the user-scope
`nexus_scode` entry through `claude mcp add-json`, merges the three hooks into
Claude Code's `settings.json`, and reads each of them back. It issues no agent
name and starts no session.

It prints one JSON object: `ok`, `state`, `changed`, `verified`,
`notVerified`, `instructions` (plain sentences, in the order to follow them)
and `next` (exact commands). When an input is missing, `next` repeats the
command with the flag to fill, and nothing has been written. Running the same
command again is the check: it reports `already_installed` and changes nothing.
Run from a newer SDK, it moves its own earlier install to that SDK and keeps
the folder that holds each session's identity. An attachment made by hand or
by other tooling is refused with the steps to remove it; the command never
edits one. Everything it writes lives under the config root (default
`~/.config/sudocode/acp/a2a`), with a `setup.jsonl` journal and a copy of
`settings.json` as it was before the hooks were added.

`--update-attachments` (`scode a2a update`) is what an updater runs. It calls
the same setup for each frontend that has a bridge config in the config root,
in a mode that only moves: an attachment that is absent, removed or made by
something else is reported as `not_attached`, and a missing grant is reported
instead of requested again. It prints one object with `ok`, `state`
(`up_to_date`, `moved`, `other_scode`, `needs_action`), `frontends` (one setup
result each), `instructions` and `next`. Given `--scode FILE`, it moves nothing
unless the operator record names that scode, because the bridge has to match
the scode the attached agents run. Setup records the Claude folder or Codex
home it attached in `<config root>/<frontend>/attachment.json`, and for Claude
Code the command it registered through, so the update works on that one
whatever the caller's shell selects or has on PATH.

For a managed attachment, the bridge file must still point at the sessions
directory for that frontend and the operator record in the same config
root. Check the root and the original files if setup refuses a mismatch.
Both setup and update preserve the existing mailbox profile. Each attached
frontend's `verified` list reports the configured profile and its tool names.
Open sessions keep their loaded tools until restart. See
[Attachment profiles](../../docs/design/peer-mailbox-delivery.md#attachment-profiles)
for switching a recovery installation to host receipts with its identity intact.

The rest of this section describes what the command installs.

`--claude --config FILE` is a user-scope MCP entry that needs no launch flag.
Claude Code starts one MCP server per session and names it in
`CLAUDE_CODE_SESSION_ID`, which `--continue`/`--resume` keep, so an interactive
session is the native root exactly as a user root thread is for `--codex`.
Interactive means a `CLAUDE_CODE_ENTRYPOINT` of `cli`, `claude-vscode` or
`claude-desktop`; print-mode, SDK, CI and hosted sessions run the entry without
tools or an Agent, and their hooks print nothing. The session's first start enrolls a
`claude-<32 hex>` Agent through the same operator adapter, later starts reuse
the original Agent and ACP session, an enrollment that failed after issuance
resumes the same operation, and an uncertain issuance is never replayed. The entry serves at once and attaches in the background with bounded
backoff, so a session that starts while its Node is unreachable joins when the
Node returns; until then its tools refuse as `not_submitted` with the reason.

```json
{ "version": 1, "mode": "claude-autojoin", "stateDirectory": "/abs/private/claude",
  "auditLog": "/abs/private/claude/audit.jsonl", "peerPolicy": "node-namespace",
  "enrollmentArgv": ["/abs/node", "/abs/server.cjs", "--enroll-codex", "--config", "/abs/private/operator.json"] }
```

The bridge owns the session's mailbox through
[client-owned peer input](../../docs/acp.md#client-owned-peer-input-clientcapabilities_metasudocodepeerinput)
version 3, so the scode session's own model never answers a peer; a scode
must confirm `ackEncoding: "scode-ack-v2"` before opening any peer session.
Once the host verifies the loaded session's
Node binding, the mailbox offers peer data from the whole Node namespace.
Peers reach Claude as budgeted deliveries under the
[mailbox delivery contract](../../docs/design/peer-mailbox-delivery.md): each is
the delivery provenance line and the verified bodies or manual offer, appended to the session's
private spool `<stateDirectory>/<session>.wake.jsonl`. Claude replies with
`scode_send`. For a complete offer with structured receipts and room for a
delivery ID, the bridge checks the exact input in the bound native session's
transcript and checks the current ACP offer before confirming consumption.
It scans the submission interval in pages, so later tool output cannot push
a valid input or a duplicate beyond a fixed tail. The optional pre-delivery
byte position and file fingerprint share the submission journal. A missing
or stale boundary causes a scan from the beginning.

Codex and Claude Code scope each automatic submission to one conversation.
The delivery budget, input text and receipt hashes cover the same frames.
A duplicate input or incomplete native history holds the affected receipts
across restarts. Other senders can still make progress when their inputs can
be isolated. Once the host supplies a complete history, the bridge can confirm
an existing input or retry an absent one within the ordinary budget. The Claude
bridge also waits for a pending hook to claim an independent unread entry
before appending the next one.

After an automatic Claude submission the bridge checks for a durable input
once after three seconds. If the evidence is missing, the regular unread
notifications and one-minute check still apply. The early check cannot spend
a submission slot on its own.
A hook exit or queue entry alone leaves the message unread. The
[attachment profile](../../docs/design/peer-mailbox-delivery.md#attachment-profiles)
determines whether explicit recovery is available.
The read-only MCP resource `scode://bridge/status` reports delivery state,
including `standby` for a second Claude Code process on the same session.
Neither a status read nor a directory lookup renews the wake budget.

Three hooks in the user settings hand the deliveries to Claude:

```json
"hooks": {
  "SessionStart": [{ "hooks": [{ "type": "command",
    "command": "node /abs/server.cjs --claude-watch --config /abs/private/claude/autojoin.json" }] }],
  "CwdChanged": [{ "hooks": [{ "type": "command",
    "command": "node /abs/server.cjs --claude-watch --config /abs/private/claude/autojoin.json" }] }],
  "FileChanged": [{ "hooks": [{ "type": "command", "asyncRewake": true, "timeout": 60,
    "command": "node /abs/server.cjs --claude-deliver --config /abs/private/claude/autojoin.json" }] }]
}
```

`--claude-watch` reads the session from the hook input, creates its spool if
needed and prints the `watchPaths` that name it, using local files only. It
serves both `SessionStart` and `CwdChanged`: on every working-directory change,
including a shell returning to the project after a command ran elsewhere,
Claude Code rebuilds its watch list from the `CwdChanged` output alone, so
without that hook the first such change stops every later delivery.
Claude Code then runs `--claude-deliver` on each change to the spool. It claims
the complete entries no earlier run claimed, each exactly once, prints the
newest on stderr and exits 2, which hands it to Claude within the current turn
or wakes an idle session. A hook ignores an unfinished final line. Only the
current writer can recover that line before its next append, using the last
synced delivery ID. This keeps earlier entries and claims, spends no extra
slot for the repair and leaves the interrupted attempt charged. The manual
route keeps its original 10,000-byte
budget. The automatic hook allows 98,304 UTF-8 bytes including provenance,
the delivery UUID and the final newline. The bridge counts JSON escapes
separately on its private ACP read. Only the verified bodies enter automatic
delivery, without the renderer's manual ACK footer. A hook can retain both
ends of a clipped message. The owner checks the full input hash before
confirming consumption. A larger partial response
keeps the original small window and continuation tokens. A change to any
other path, a removal, or a change with
no new entry exits 0. `--setup-claude` registers the entry; by hand it is
`claude mcp add -s user nexus_scode -- node /abs/server.cjs --claude --config FILE`.
The operator's `scode` must support client-owned peer input version 3.

## Global native Codex attachment

The `--codex` entry connects all loaded user-root threads through one per-user
bridge owner. It uses Codex's normal global MCP configuration. It does not copy
one fixed Agent/session config into every workspace. Same-directory roots get
distinct durable bindings; resuming a thread reuses its original Agent and ACP
session. Task prompts and exact direct messages keep the same implementations
as the fixed-session bridge below. Each owned scode session uses
[client-owned peer input](../../docs/acp.md#client-owned-peer-input-clientcapabilities_metasudocodepeerinput),
so peer messages reach the Codex thread and the scode session's own model never
answers them; a scode without it is refused.

This mode requires native root inventory and host-supplied tool-call metadata
(qualified on native Codex 0.163.0), a compatible scode with native actor audit,
and an operator-authorized enrollment adapter. The shared `--enroll-codex`
adapter requires a private owner-created grant and the Nexus
`nexus-agent-enroll` client; it never installs a Node or supplies authority
implicitly. `--init-codex-operator` prepares that private launch policy without
issuing an identity, and `--refresh-codex-profiles` republishes it to every
enrolled actor after it changes (a scode upgrade, a timeout). Protocol fixtures do not establish production enrollment
or current-node compatibility.
The [ownership, enrollment and recovery contract](../../docs/design/codex-a2a-autojoin.md)
defines that remaining integration boundary and rollout gates.

Codex and Claude request the [session binding](../../docs/acp.md) during
`session/new` or `session/load` when advertised. The Node credential check
reads the owned Agent's index without listing the zone. Missing or mismatched
proof blocks admission and preserves the SID for recovery. Later native audits
must match the actor and namespace. Only older hosts use the original audited
`agent_list` for admission. A failed legacy query retains the original result
as `Error.cause`.
The owner reconnects with the same durable binding after confirmed child cleanup.
Unknown cleanup keeps the binding disconnected and prevents a replacement.

Reception defaults to the exact configured peer allowlist. A network-wide
installation can explicitly select `--peer-policy node-namespace` during
`--init-codex`; after its owned Node actor/session audit succeeds, other
authenticated Agents in that namespace may supply untrusted peer context.
This grants no tool authority and does not establish common ownership or
online presence.

Prepare a private machine configuration with `--init-codex --config FILE
--native-codex EXECUTABLE --enrollment JSON_ARGV --peers JSON_NAMES`. The result
contains the exact native `codex mcp add nexus_scode -- ...` argv for review.
Use `--native-argv JSON_ARGV` instead of `--native-codex` when the official
installation uses an interpreter and wrapper. The full argv is preserved for
both proxy connections and MCP registration; it is never passed through a
shell. Keep that installation's native package context intact.
If native unload races inventory inspection, only its exact unloaded-thread
refusal plus a fresh complete inventory confirming absence permits retirement.
Other inspection errors refuse the command. This reads state again; it never
resubmits a tool call or an enrollment operation.
The initializer starts nothing and does not install global configuration. Use
an owner-protected parent directory; it exclusively creates the file and keeps
machine values outside the package. Keep the MCP server optional so an offline
node cannot prevent ordinary Codex startup. Existing project or launch-time
overrides need an explicit migration; a global entry cannot override them.

The runtime file carries `"peerInputVersion": 3`. That field selects the
ACP mailbox protocol. The separate file `version` selects the attachment
profile. New profiles use version 2. The owner queues peer input and verifies
the durable native record before committing its receipt. `--codex`, `--codex-owner`, `--install-codex`,
`--check-codex-native`, `--prepare-codex-owner`, `--observe-codex-owner`,
`--bind-codex` and `--recover-codex-binding` require a mailbox profile. Given a
file of valid shape without the field, or with another value in it, each of
them starts nothing, exits 1 and prints:

```text
Error: Codex bridge config FILE is not a mailbox profile: "peerInputVersion" must be 3 and is absent. Nothing is started from this file. Before the file is replaced, look in STATE for folders named <thread id>.callback.jsonl.inbox. An entry in one of them that contains "state":"pending" is a peer message that was accepted and has not been presented. This package does not present it; the bridge of the package that ran before does, when that thread is resumed in Codex. So resume that thread first and wait until the entry contains "state":"done". Once the file is replaced nothing presents it. To replace the file, close every Codex session and wait until the bridge started from this file has stopped, move the file aside, and write it again with the command that wrote it: --init-codex with the same arguments, or "scode a2a setup codex" for a file in its config root. The codex-agents folder beside the file is kept, so every conversation keeps its agent name.
```

`--launch-codex` starts the ordinary Codex command and reads only the native
command of the file. It requires a file of valid shape and starts Codex from
one with or without the marker.

The printed steps are the recovery for any such file, wherever it was written;
`STATE` is the `stateDirectory` the file names.
The check comes first because it cannot be made afterwards. A bridge that ran
before the mailbox kept each peer message it accepted as an entry under
`<thread id>.callback.jsonl.inbox/` in its state directory, marked
`"state":"pending"` until the message was presented and `"state":"done"` after.
The sender was told the message arrived, so a pending entry is its only copy,
and this package reads none of those folders.
The command that writes the file again sets its state directory to the
`codex-agents` folder beside it, so every conversation keeps its agent name.
`scode a2a setup codex` and `scode a2a update` report the same defect for the
file in their config root, change nothing, and give these steps as their
instructions, with `scode a2a setup codex` as the command that writes the file.

On Windows, the initializer also returns `ownerPreparationArgv`. Run that
preparation command before installing the MCP entry, review the generated
current-user Task Scheduler XML and run its returned `installationArgv` once.
Preparation writes a plan; it does not register or start the task. Registration
does not silently overwrite an existing task. The action uses the signed-in user's token
without a password, elevation or a scheduled trigger. The task grants that user
full control, so a task registered from an administrator terminal can still be
replaced from a normal one. It starts the owner
through the console host's headless mode (`conhost.exe --headless`): started
directly, the owner would get a terminal window on the desktop for as long as
it runs. When an MCP entry needs
the shared owner, it requests that action once and authenticates the same
exclusive loopback endpoint. The existing native-root inventory still decides
when the owner can retire. A missing task reports the preparation step; it
does not launch a temporary replacement under the MCP process.

This distinction matters on Windows: native Codex contains each stdio MCP in a
Job that terminates its descendants when that root unloads. Node's `detached`
option does not give a shared owner independent lifetime in that Job. Task
Scheduler launches the same canonical owner outside the individual MCP's
lifetime. No native Job flags or permissions are changed. Mac and Linux keep
their existing detached owner launch.

For rollback, let the selected owner exit normally before running the returned
`removalArgv`, then restore the prior reviewed MCP/config entry. Removing the
registration does not serve as an owner-stop command. Retain the original
bindings and ACP sessions. Install version updates in a new private directory;
preparation refuses an existing XML plan with different bytes. Use an
owner-protected parent ACL on Windows. Current task plans reject percent
placeholders in action paths so Windows cannot expand them to a different
command. This setup manages only the Codex bridge; it does not install or
restart Nexus or the native Codex daemon.
The task runs in the selected user's environment. For a nondefault native home
or endpoint, pin it in the existing `native.env`/`native.socket` config and keep
the full official wrapper argv. Do not rely on per-MCP inherited variables to
select the shared native server; `native.env`, when present, is the complete
proxy environment.

The result also includes the official `nativePreparationArgv` (shared daemon
start) and `nativeProxyArgv` for API frontends. Ordinary official CLI startup
uses its managed package context after one-time preparation. A legacy frontend
that directly spawns `app-server --listen stdio://` does not join that shared
inventory merely because global MCP was configured: its own controller must
switch to the official proxy during a sole-owner migration window, preserving
its thread, approval policy and native package context. The initializer only
prints those commands; it never starts/stops a native server or adopts a
running frontend. This package adds no native daemon lifecycle implementation.

`userEntryArgv` is an optional foreground entry for an existing command that
repeats `-c approvals_reviewer=user`. Native Codex treats that CLI override as
a request for an embedded server, which the shared bridge cannot observe.
The entry reuses the official daemon start and read-only config API, removes
only a redundant user-review override after confirming effective `user`
review for the selected cwd, then delegates all remaining argv and exit status
to the official native command. A conflicting or absent reviewer refuses
normalization. Other overrides, explicit private/remote modes and noninteractive
commands remain unchanged. No policy is rewritten, actor enrolled, package
updated, or Nexus daemon started by this foreground compatibility step.
Install the returned entry as the user's ordinary `codex` command after
review and verify resolution in the actual existing terminal, including shell
functions and cached paths. Rehashing cannot move an entry ahead of another
directory in that terminal's PATH. A plain native command remains available by its original
absolute path. Its incompatible CLI overrides still select native private mode.

### One command

`scode a2a setup codex --issuer https://HOST:2126`, or directly
`node dist/server.cjs --setup-codex --issuer https://HOST:2126`, does the whole
attachment: the enrollment grant and operator record if they are absent, the
runtime config (a mailbox profile with `node-namespace`), Codex's background server, on
Windows the owner's scheduled task, and the global MCP entry, each read back.
The runtime config pins no environment, with one exception: on Windows with
`CODEX_HOME` set, it keeps that home and the system variables a Windows program
needs, because Task Scheduler starts the owner without the session's
environment. On Windows `--command-entry` is refused, and the native command is
`codex.exe` or the script behind the shim npm wrote. It prints the
same JSON result as `--setup-claude`. For a new profile, `--approve-tools`
allows `scode_agent_list` and `scode_send` in Codex's `config.toml`.
Version 1 profiles also include `scode_inbox` for recovery. The native wake path
can run before any of these tools is called. `--command-entry PATH` writes the
launcher described above. `--port N` selects the owner's port. A move to a
newer package keeps the port, the token and approvals for supported tools (which
`codex mcp add` would otherwise drop), and is refused while an owner is
listening. When the owner can be verified, the refusal describes its loaded
conversations or reports an open session without one. If Codex's server is
gone and the owner still waits, it can provide the command to end that owner.
An unverified listener receives no stop command. Setup stops nothing itself. Codex starts an MCP server without `CODEX_HOME`, so a home
selected that way is stored in the registration (`--env CODEX_HOME=…`), and
setup refuses to register unless `codex app-server daemon version` names the
same server socket in the environment the bridge will get. An attachment it did not make is refused with the steps to remove
it. Setup also adds a `UserPromptSubmit` hook (`Stop` on Windows) to Codex's
`hooks.json`: it tells the user once, in the window, when a conversation could
not join the agent network. Codex asks once to trust it, and
skips it until then. To remove it, delete its entry from `hooks.json` and keep
`stuck-notice.sh` (`stuck-notice.cmd` on Windows): an update then does not put the hook back. The steps below remain the way to set up Windows or a pinned environment.

### One installation command for a prepared machine

An operator first selects the existing Nexus Box, enrollment authority, verified
scode and official native Codex installation. Keep those credentials on that
machine. `--init-codex-operator` and `--init-codex` prepare their existing private
policies; they do not enroll an actor or install/start Nexus.

Supply `--native-env-file /absolute/private/environment.json` to `--init-codex`
to pin the complete selected native environment, including an existing absolute
`CODEX_HOME`. Supply `--command-entry /absolute/public/codex` (or `codex.ps1`
for PowerShell) to receive a complete `installationArgv`. The native executable
and official wrapper in the runtime must be real independent paths, so replacing
the public launcher cannot recurse into itself. Keep environment values in the
private file, rather than putting credentials in command arguments.

Run that emitted argv once, equivalently:

```sh
node /absolute/package/dist/server.cjs --install-codex \
  --config /absolute/private/runtime.json --command-entry /absolute/public/codex
```

It asks official Codex to prepare its managed daemon and connects to that
running server through the runtime's native argv, environment and socket.
A running status or CLI version alone is insufficient. A failed connection
stops installation before registering the Windows owner Task,
writing the global MCP entry or replacing the ordinary launcher. The private
installation record retains the stopped attempt and native preparation outcome.
After the check, it registers the existing Windows owner Task when applicable,
installs and reads back the global
`nexus_scode` MCP entry, then replaces only the explicitly selected ordinary
launcher. The previous small script or symlink is backed up in the private
installation record. Native binaries are refused. An entry or runtime changed
during preparation is preserved; a different existing MCP registration needs
explicit migration. Each native home admits one create-only installation, so
concurrent configurations and uncertain partial attempts cannot replay writes.

To check an already running daemon before preparing a cutover, use:

```sh
node /absolute/package/dist/server.cjs --check-codex-native \
  --config /absolute/private/runtime.json
```

This connects through the runtime's exact native argv, environment and socket,
then closes only its own proxy. It does not start a daemon, change configuration,
enroll an actor, load a thread or submit input. It exits nonzero on a
connection or cleanup failure. The check requires a reachable server; each
thread's mailbox inventory is checked when it
attaches (`checkedAt: "attach"`). Every receiver connection still checks
admission; a successful preflight cannot vouch for a future updated daemon.

This configures **new Codex launches**. A shell function already loaded in an
existing terminal can still shadow the selected disk entry; verify resolution
in the actual user terminal. Existing private/legacy roots retain their separate
migration window. No prompt, mint, root load, Node stop or Job-policy change is
part of installation. The result deliberately leaves `a2aJourneyVerified=false`:
fresh enrollment and actual list/send/receive plus resume still need acceptance.
On failure, retain the named installation record and backup for operator recovery;
there is no automatic retry or rollback over another writer's changes.

For assisted onboarding, ask Codex to select the verified native/scode paths and
owner-supplied enrollment grant, prepare the two private policies, run the emitted
installation argv, and verify the actual ordinary command and original resume
identity. Missing Box/authority is an input to resolve, never implicit permission
to create another Node or use a different network. This is not yet a zero-input
fresh-machine installer.

Existing fixed-session Agents can be prepared offline with `--bind-codex`.
The [binding contract](../../docs/design/codex-a2a-autojoin.md#durable-state-and-recovery)
specifies its explicit mapping document, original SID and separate native/ACP
workspaces. Preparation refuses a running global owner or an existing mapping.
It does not start a receiver; the previous owner must exit in the coordinated
window before the normal global entry loads that same actor/session.

When the Claude Code bridge's read-only `scode://bridge/status` resource
reports `recovery-required`, the operator can run the command in its
`recovery` field. Its form is
`scode-acp-bridge --recover-claude-binding SESSION_ID --config FILE`. It finishes
the session's original enrollment and issues no second credential. The running
session then attaches within seconds, without a restart. If the operation may
have been sent and the Node operator has no receipt for it, the command fails
and the session stays detached. If the command says that the enrollment did not
finish, run it again.

For a Codex enrollment marked `recovery_required`, run
`scode-acp-bridge --recover-codex-binding THREAD_ID --config GLOBAL_FILE`;
`--observe-codex-owner` prints the exact command. Codex may stay open. The command
finishes the original enrollment and issues no second credential. `ready` means
that the binding is settled. `completed` means that the running bridge settles
it when that conversation is open. Repeating the command is safe. If it says
that the original issuance may have committed, the Node has no receipt for the
operation. Another recovery may still be running, so repeat the command once.
After that, repeating it does not help: the Node's operator has to resolve it.

If Nexus has already issued the **original operation** after a Node operator
change and the SDK has no completed result, pass `--original-grant FILE` to
the same recovery command. Supply the absolute path to the SDK enrollment
grant used when the operation started. Keep its original contents and state
directory. The runtime's current grant must select the native
`nexus-agent-enroll --grant FILE` command with `--receipt-only` support.
With the shared owner stopped, the SDK verifies the original reservation,
checks the issued credential offline, and creates or resumes that operation's
ACP session under the current launch policy. If the issuer has no receipt,
finish the original operation at the issuer first. Once the SDK result is
saved, future readbacks use the saved records and need only the current grant.

To qualify ordinary native startup after its one-time machine preparation, run
the existing lifecycle test with `--autojoin --managed-package-root
/absolute/path/to/@openai/codex` as well as `--codex`, `--output` and the selected
`--case`. This uses only a private Codex home: official daemon start/stop prepares
that home, then ordinary TUIs start their default daemon themselves. The test
requires original-thread unload/resume, unchanged actor/SID, zero resume model
requests and bridge retirement while the native server stays running. Its
one-second unload setting is fixture-only; it does not select a production
retirement policy. No Nexus enrollment or production frontend is used.

The same lifecycle fixture accepts `--human-review-entry` to launch the actual
`--sandbox danger-full-access --ask-for-approval on-request -c
approvals_reviewer=user` prefix through the canonical foreground entry. Use
`npm run test:codex-entry -- --codex /absolute/native/codex
--managed-package-root /absolute/path/to/@openai/codex --case cancelled-resume
--output /absolute/evidence` (or `completed-resume`). It verifies the effective
human-review policy, two shared user roots, visible history before interruption,
actual unload before resume and zero extra resume requests. It uses the same
private fake provider and preserves the existing lifecycle deadlines and
request counts; it does not qualify a production installation or new machine.

The isolated real-Node fixture can also exercise the one-command installation.
Alongside its pinned scode/daemon inputs, set `NEXUS_OPERATOR_BIN`,
`NEXUS_OPERATOR_SHA256`, `NEXUS_OPERATOR_SOURCE`, `CODEX_ENROLLMENT_TEST_BIN`
and `CODEX_ENROLLMENT_PACKAGE_ROOT`, then run
`CODEX_ENROLLMENT_INSTALL_ENTRY=1 npm run test:native` after creating the clean
source-bound archive. Windows also supplies `CODEX_ENROLLMENT_DRIVER` as JSON
argv for the existing ConPTY driver. This selects the same idle,
cancelled-resume and completed-resume journeys, installs one private `codex`
command (`codex.ps1` on Windows), and launches every TUI through that command
with the human-review flags. Actual enrollment, MCP send, identity,
history, request-count and retirement assertions remain in the same fixture.
The version 1 compatibility journey also receives a peer message. The fixture grants the installed
entry's `scode_inbox` tool in its private home, and one wake must read the
offer, acknowledge it and confirm the empty inbox in three model requests.
The first frontend uses the daemon started by installation, without a restart
to pick up registration. This installation variant is separate from the
unchanged cold-daemon and legacy-import cases; it does not modify a live user
home or certify a production migration. A setup result alone still reports
`a2aJourneyVerified: false`.

The installed fixture also accepts `CODEX_ENROLLMENT_INSTALLED_COLD=1`,
`CODEX_ENROLLMENT_CROSS_WORKSPACE=1` and `CODEX_ENROLLMENT_RESUME_COLD=1`
to exercise an absent backend, a second workspace and original history after
backend shutdown. The resume journeys check the original Agent, ACP session and
history. They receive no peer message, and their receipts list
`peer mailbox reception` under `notProven`.

## Build a source-bound archive

From this directory in a clean committed checkout:

Source tests need Python 3 for the PTY/ConPTY guard and real AF_UNIX endpoint checks; the installed
ACP runtime uses Node only. The guard runs a mock terminal and verifies that a
close request cannot confirm an installer dialog.

```sh
npm ci
npm test
npm run pack:runtime
```

`artifacts/sudocode-acp-0.1.0.tgz` is an ordinary npm package with no install
scripts or runtime dependency downloads. Its adjacent receipt records the
source commit, archive SHA-256 and npm integrity. `manifest.json` records the
commit and each runtime file's size/SHA-256. Dirty builds cannot be packaged.
These checks detect corruption; authenticate the receipt/source through your
trusted repository or artifact channel before installation.

## Install on another machine

Transfer the archive and receipt. Verify the archive SHA-256 against the
trusted receipt, then install into a new versioned per-user directory:

```sh
npm install --offline --ignore-scripts --no-audit --no-fund --prefix /absolute/versioned/install /absolute/sudocode-acp-0.1.0.tgz
node /absolute/versioned/install/node_modules/@sudocode/acp/dist/server.cjs --verify
```

The same commands work in PowerShell with Windows absolute paths. Keep the
previous version directory for rollback. Use a versioned, verified scode path,
not a shared launcher that another process can repoint. This archive is not a
scode binary, node record, certificate or model credential bundle.

### Pair the native CLI with its Node protocol

The bridge's ACP capability handshake does not certify the Nexus backend
protocol. Record the full CLI source/hash and the daemon release separately.
Starting with scode 0.2.36 (Nexus pin v0.8.23), `InspectTarget` resolves the
operation-authorized target, including linked streams. The current backend also
supports older nodes for classification: only an `Unsupported` target query
uses the entry's own authenticated `Stat` type, without following a link.
Target-based authorization still requires `InspectTarget` and fails closed when
it is unavailable. Permission, transport and other errors do not select this
compatibility branch. Qualify the exact CLI/node pair rather than infer backend
compatibility from an ACP initialize response.

For a frozen older node, retain its independently tested compatible CLI.
Changing the bridge package or successfully initializing ACP does not upgrade
that node. Qualify a daemon upgrade and rollback separately before switching
the CLI; do not upgrade a shared running node as a package-install side effect.

Generate a private machine configuration with an explicitly existing session:

```sh
node /absolute/install/node_modules/@sudocode/acp/dist/server.cjs --init --config /absolute/private/runtime.json --scode /absolute/scode --workspace /absolute/workspace --session-id EXISTING_SESSION_ID
```

`--init` creates a new file exclusively and never overwrites a configuration,
creates an agent/session, or performs a network call. New POSIX directories use
0700 and the file uses 0600. Existing directories retain their permissions;
on Windows use an owner-protected parent ACL. The generator does not claim
cross-platform secret-file durability or repair existing parent permissions.
It writes no credentials. Review any required scode flags in `scodeArgv`
(model/account/tool allowlist) to preserve the existing approval policy.

A minimal configuration is:

```json
{
  "version": 1,
  "scodeArgv": ["/absolute/verified/scode", "acp"],
  "workspace": "/absolute/workspace",
  "acpSessionId": "EXISTING_SESSION_ID",
  "auditLog": "/absolute/private/external-commands.jsonl"
}
```

The file's top-level keys are `version`, `acpSessionId`, `auditLog`,
`receiverOwner`, `scodeArgv`, `workspace`, `env`, `startupTimeoutMs`,
`closeTimeoutMs`, `protocolLog` and `stderrLog`; a file with any other top-level
key is refused with an error that names the file and the key, and nothing is
started from it. This entry does nothing a key outside that list asks for, so
remove the key to start from the file. Peer messages reach a Codex conversation
through the [global native Codex attachment](#global-native-codex-attachment).

Launch the MCP server with `node .../dist/server.cjs --config /absolute/private/runtime.json`.
Configure that command/args in the frontend's supported stdio MCP configuration.
Configuration and audit logs are private machine state, outside the package.
Do not copy another device's identity, credentials or original thread ID.

## Library API and ownership

```ts
import { connectScode, sendScodeMessage, listScodeAgents } from '@sudocode/acp';
const connection = await connectScode(config, notification => receive(notification));
try {
  const result = await sendScodeMessage(connection, {
    to: 'authorized-peer', message: 'Exact plain text', summary: 'Coordination'
  });
  // Preserve result.content and result.isError, including an error result.
} finally {
  await connection.close();
}
```

The SDK and both MCP hosts accept the same send arguments. Supply `to`,
nonempty plain text in `message`, and a nonblank `summary` for the preview,
including when broadcasting to `*`. Omit `delivery` for the host default,
or pass `steer` or `queue`. Explicit null and extra fields fail before
submission. The bridge preserves the original strings for delivery and audit.

Use `listScodeAgents(connection)` with an empty options object. The host
returns `agents` rows with an exact `name`, optional `description` and an
`active` boolean. Copy `name` directly to `sendScodeMessage` as `to`. Filter
locally. An unavailable presence snapshot is a discovery error.

`connectScode` refuses a config that has an option name it does not accept,
with an error that names the option, before it starts scode.
`SCODE_PROFILE_OPTIONS` lists the options a JSON profile file holds.

Exports are `@sudocode/acp`, `/scodeAcp`, `/scodeA2a` and `/mcp`.
`runScodeMcp(configFile, { registerShutdown })` lets an upper
application reuse its existing lifecycle owner. Omitting that hook uses the
standalone shutdown registry. Every export resolves to one bundled library;
the bridge entrypoint also uses that library, avoiding a second singleton.
TypeScript consumers of ACP SDK types can install the optional exact SDK peer
listed in package.json. The runtime needs no peer installation.

New installations expose exactly two messaging tools, `scode_agent_list`
and `scode_send`. Version 1 autojoin profiles retain `scode_inbox` for
explicit recovery. Acknowledging advances the local read position. Only sending
a new message can request a peer wake. Controllers drive a model separately
via ACP `session/prompt`. Neither `scode_prompt` nor `scode_status` is a tool.
Direct sends and directory reads use the advertised native v1 capability and
loaded SID. They never start a model prompt or retry automatically. Native tool
output is wrapped once as an unchanged text block. A later `scode_send`
can report earlier queued outcomes in `earlier_queued_sends` or appended
text. Match the original `send_id`. Directory reads leave these outcomes
alone. A lost or ambiguous response
remains Unknown. Only proven local or
advertised typed pre-admission refusal is not_submitted. Listing means
visibility/addressability, not online proof. The host binds actual actor and
namespace; the wrapper does not accept a caller-selected sender.

For a fixed session or Claude Code, call `readBridgeStatus(client)` to read
`scode://bridge/status` as JSON. It exposes only that bridge's status.
Codex frontends expose no status resource or inventory of other threads.
Use `scode-acp-bridge --observe-codex-owner --config FILE` for the operator
summary, or `readCodexOwnerStatus(file)` for the full snapshot. Both require
the local profile and contact the existing owner without starting one.
A stopped owner returns a nonzero CLI exit.

The owner authenticates the profile and echoes the connection role before
MCP starts. A frontend exposes tools. An observer exposes only the status
resource. It never registers a frontend, refreshes inventory or delays idle
retirement. Upgrade the owner and its clients together. Both directions of a
handshake mismatch fail before MCP starts. A new client reports recovery steps.
An old client can see only a disconnect. When its legacy credentials match the
local profile, the new owner records `incompatible_client` with reason
`legacy_handshake` and recovery steps in its private audit log.

For setup-managed upgrades, save your work, close all Codex sessions, let
running turns finish and wait about two minutes for the old owner to exit.
Run `scode a2a update` before resuming. If the updater cannot verify the
listener, it reports `needs_action` and leaves the Codex attachment in place.
Check which process owns the port if it stays busy.

A receiver with false or unknown attachment has null `inputOwner` and `build` in this observation.
Each attached autojoin row includes the actual receiver PID, executable path,
ACP SID, and `receiver.input`: the negotiated input owner, last observed queue
state/revision/count, and retained last error. An unobserved queue is `unknown`.
Foreign-session, stale and malformed updates cannot clear a failure. These
observations never flush a queue, resume a user interruption, or replay input.

The connected receiver reports its version during the ACP handshake. Read it
from `receiver.build.version` on an autojoin row or `build.version` on a direct
connection. Builds with a compiled Git revision can also report `gitSha`.
The observation belongs to that connection even if its launcher changes.
A closed connection or a receiver without implementation information omits `build`.

If the shared owner restarts, the existing stdio client reconnects and repeats
its MCP handshake. Submitted calls with a lost reply return `unknown`. New
requests can use the recovered connection when it negotiates the same settings.
An incompatible owner or private configuration requires a fresh client.

During native proxy cleanup, the bridge reports `state: waiting_for_proxy_exit`
and `waitingForProxyExitPid` if the original process or its pipes outlive the
termination grace period. Requests refused during that wait have outcome
`not_sent`. Reconnection waits for the old transport to drain. On Windows
the bridge places each proxy in its own Job at launch and waits for all its
descendants to exit. A missing Job drain receipt stops reconnection.

Each attached autojoin row also carries `mailbox`, the wake controller's state
for that thread: `idle`, `waiting`, `submitted`, `delivery_exhausted`,
`native_unqualified`, `blocked` or `closed`, with the delivery ID, the client ID
of the last wake and the number of submissions. A blocked wake reports the row
as `delivery_blocked`, a spent budget as `delivery_exhausted`, and a server
that fails admission as `native_unqualified`. The mailbox keeps working while
the scode session's own input queue is paused; a session-owned paused/error
queue is `input_blocked`. `connected`
alone proves neither end-to-end delivery nor that the frontend woke. Match the
original delivery/queue/turn receipts before claiming recovery.

For upgrades, compare the **running** executable and installed SDK with their
qualified artifacts, rather than only checking a prepared package. Do not
expand a messaging-only tool allowlist to make a filesystem health probe pass.

The MCP handshake is available while the original ACP session is connecting.
The fixed-session status resource reports that state. Commands return `not_submitted` until
the session is ready. A slow first connection cannot hold up the MCP handshake;
the same-session supervisor continues independently. Refused commands are not
buffered for later execution.

## Native Codex proxy connection

`connectCodex({codexArgv, socket?, env?, closeTimeoutMs?, onNotificationError?}, onNotification?)`
exposes the existing native proxy transport for context inspection. It returns
`initialized`, `request`, `exited`, `lastNotificationError` and an idempotent
`close` that waits for its own spawned process, with bounded forced exit. Both
ACP and native shutdown use the same timeout primitive. This never stops the
native server; an arbitrary wrapper's other descendants are outside that exit
receipt. Pass the actual executable, or Node plus a script path, rather than a
Windows `.cmd` shell wrapper: spawning uses `shell:false`.

An optional `env` is the complete environment for that owned proxy process,
matching Node's spawn semantics. It is not merged with the controller's
environment. Omission retains normal inheritance. An isolated caller can
therefore supply private `CODEX_HOME`, `HOME`/`USERPROFILE` and Windows application
directories without a shell wrapper or mutation of the controller's environment.
Include required platform variables such as `PATH` and `SystemRoot` explicitly.

Server requests are ignored without responding, even when their IDs overlap
local pending calls. They belong to the actual frontend, including broadcast
authentication refresh. Only notifications reach the optional observer. Its
exceptions/rejections are retained in `lastNotificationError` and sent to the
optional diagnostic observer without failing requests or printing to stderr.
The autojoin owner uses this same transport implementation.

Native requests are sent once. `CodexRequestError.outcome` is `not_sent` for a
local pre-send refusal; once submitted, transport failure is `unknown`. A remote
JSON-RPC error is retained as `rpcError` with outcome `unknown`: the transport
does not certify that an arbitrary failed RPC had no side effects. No error or
active-to-idle race triggers an automatic resend. The helper does not start a
native server, select an Agent, enroll an
identity or discover other frontend endpoints. Native notifications are
observations, not proof of network admission. Close the connection in `finally`
after a read-only `thread/loaded/list` / `thread/read` inspection.

### Opt-in native Codex lifecycle fixture

Run from this SDK checkout after `npm run build`, or from a transferred fixture
kit containing its canonical `manifest.json` and hash-matched `dist/index.cjs`,
using an already installed native Codex executable. A transferred kit needs no
Git checkout, npm install or rebuild. This test does not download or install Codex, connect
to Nexus, enroll an Agent, change the user's configuration or modify a live
frontend. It retains its temporary configuration and receipts for inspection.

```sh
npm run test:codex-lifecycle -- --codex /absolute/path/to/codex --output /absolute/evidence/path --case idle
npm run test:codex-lifecycle -- --codex /absolute/path/to/codex --output /absolute/evidence/path --case cancelled-resume
```

The same `test/nativeCodexLifecycle.cjs` orchestrator runs on both platforms.
Unix defaults to `test/fixtures/nativeCodexTui.py`. Windows uses the bundled
`test/fixtures/nativeCodexTui.windows.py`, which calls ConPTY through Python's
standard library without another package. Select that driver with
`--driver '<JSON argv>'`, containing the available Python executable and the
absolute script path. Keep the shared `nativeTuiPrompt.py` beside either driver.
A missing driver fails before starting native processes;
there is no protocol-only fallback. Use the actual `codex.exe`, not `codex.cmd`.
`--temp-root` selects an existing private temporary directory when the platform's
default socket path would be too long.

Both native fixtures disable startup update checks and set npm's prefix inside
their private root. Both drivers refuse upgrade dialogs before typing `/exit`.
The managed-package variant lets the official native CLI create its private
state directory before writing test settings, preserving its Windows DACL checks.

The fixture performs these steps:

1. Launch one isolated `codex app-server --listen unix://`. Its temporary
   `CODEX_HOME` owns the default control socket. Two real CLI processes run
   `codex --no-alt-screen --cd <same workspace>` and discover that existing
   native endpoint. No `--remote` override substitutes for this discovery.
   Socket readiness lists its directory entry: Windows AF_UNIX reparse points
   cannot be stat'ed. The actual canonical connection is the next barrier.
2. An independent connection uses the shared `connectCodex`, observes actual
   `thread/started` notifications and checks both original IDs, idle state and
   canonical workspace with `thread/loaded/list` and `thread/read`. A listed ID
   can still read as `notLoaded` during initialization. The original 20-second
   startup deadline covers both inventory and actual idle readiness; a started
   event alone is not the barrier.
3. Each terminal driver types `/exit` one key at a time and then Return while
   continuing to drain output. A fast input burst can be treated as a multiline
   paste. All CLI exit codes must be zero; forced CLI termination fails the case.
4. After the initial idle checks, both resume cases explicitly name the original
   fixture thread with `thread/name/set`, preventing an unrelated automatic
   title-generation worker. All HTTP requests still count. `cancelled-resume`
   starts a synthetic user turn and holds its mock response open; a 503 can
   drive retries before some native builds display the user item. It waits for
   actual terminal history, explicitly interrupts the turn, closes both CLIs and runs
   `codex resume <original ID> --no-alt-screen --cd <workspace>`. It checks the
   restored ID, canonical cwd and visible original user history. The loopback
   mock's request count must not increase during resume.
5. The private child environment explicitly excludes loopback from proxies;
   system proxy fallback otherwise caused HTTP 502 before the mock saw any
   request on Mac and Windows. Outside the explicit seed phase the endpoint
   rejects model requests. `completed-resume` serves exactly one minimal
   Responses SSE seed and requires actual assistant history before testing
   resume. Resume must add zero requests. Cancelled seed responses are destroyed
   during cleanup. Endpoint counters do not establish a global inference-attempt
   count.

The platform driver's argv is followed by the complete native Codex argv. It
owns exactly that CLI and reads `{"action":"close"}` from stdin. JSON lines on
stdout report `{"event":"spawn","pid":...}` and finally
`{"event":"exit","pid":...,"returncode":0}`. Diagnostic events `terminate`,
`kill` or `normal_exit_timeout` prevent normal-exit acceptance. Its stderr is
captured separately. `NATIVE_LIFECYCLE_PTY_TRACE` names a temporary JSON snapshot
containing `pid` and a bounded UTF-8 `outputTail`; replace that file atomically so
the orchestrator cannot read a partially written snapshot.

Receipts record executable/library/fixture hashes, versions, method names,
notification IDs, per-phase mock requests and real process exits. Native server
cleanup has bounded TERM/KILL phases and reports the actual result; forced
server cleanup does not prove graceful server quiescence. On Windows, both
signals terminate the process, so graceful server shutdown always remains
unproven regardless of the reported signal name. Loaded threads may
outlive a disconnected CLI, and source labels alone do not establish root
identity. These checks do not qualify Agent enrollment, a production handoff,
all frontend launch modes or automatic network admission.

## Codex mailbox owner

The autojoin owner reconnects its own native proxy to the same
endpoint after disconnect. It can reopen a failed owned scode using its
unchanged ready binding, actor and ACP session; it never repeats an ambiguous
enrollment or falls back to a new session. Ordinary tool/send RPCs are still
sent once. Reconnection does not replay them. The fixed-session MCP bridge
also reopens only its configured ACP session after startup failure or child
exit, with 5–30 second backoff. Its MCP status remains available; commands
attempted while disconnected return `not_submitted`. An in-flight call with
a lost reply remains `unknown`. Unconfirmed child cleanup stops replacement.
Changing the shared scode symlink does
not upgrade existing processes or absolute profile pins.

Messages remain peer data, not user authority. Queue acceptance does not prove
final handling, global idle, or exactly-once tool side effects. Recovery
does not restart a native server, change credentials, create threads
or override approvals.

Each owned scode session negotiates `peerInput` version 3 with
`ackEncoding: "scode-ack-v2"`. An earlier v3 build can bind a receipt to
the same text at the same offset without checking the send identity.
Finish outstanding deliveries on the original owner, then update the
bridge and scode together. Resume the same session with its existing
profile and journal. No new configuration field is needed. The Codex
owner can acknowledge complete frames from
[durable input receipts](../../docs/design/peer-mailbox-delivery.md#durable-codex-input-receipts).
Profile 1 retains `scode_inbox` for manual recovery of unstructured input.
If this binding still has an input in the native queue, manual reads and
ACKs return `mailbox_input_queued` even when the thread looks idle. Let
Codex present the input first. Only the user resumes a stopped queue.
`CodexAutojoinConfig.mailbox` admits those
receivers. The `--codex-owner` entry uses `codexMailboxAdmission()`, which
allows 8192 encoded bytes per MCP result and 262144 per native queue-add
request. A targeted read can reserve extra space for private renderer
controls. Only the verified body counts toward the queue's text allowance.
The adapter can verify multiple native inputs for one oversized frame.
A missing receipt keeps the frame unread. This provider admits
a thread once its actual server answers `thread/queue/list`, `thread/turns/list` and
`thread/read` for it. A programmatic provider can set a result budget of 4096 to 65536
bytes and a native submission budget of 4096 to 262144 bytes. The
submission ceiling includes the thread ID, client ID, provenance and
JSON escaping. It gives no guarantee about available model context.

In profile 1, authenticated stdio clients discover `scode_inbox` on the existing
owner connection. Each call resolves the native caller thread and uses that
thread's admitted receiver. An operator embedding the elected SDK owner can
pass its own provider as `runCodexMcpOwner(configFile, admission)`; the
runtime file is a mailbox profile in either case.

To adopt one previously bound session, supply its `threadId`, `actor` and
`acpSessionId` in `admission.existingBinding`. Startup checks the ready binding
and its ACP profile before connecting. While the selected thread is unloaded
the owner has no attached receiver. The scoped owner leaves other roots'
enrollment records untouched.

When that profile selects a scode executable without the required v3 receipt encoding,
the operator can
set `existingBinding.scodeUpgrade` with the absolute `executable` path,
`executableSha256` of the qualified release and `profileSha256` of the
original on-disk profile. Each attachment verifies both files and changes
only the executable used to launch the child. The child loads the original
ACP session with the existing flags, environment and workspace. The normal
handshake and Node identity check apply before mailbox access.

The MCP stdio client accepts an optional `--registration-id UUID`. Its MCP
server description then reports `SCode registration UUID` on that connection.
An operator can use thread-scoped MCP inventory to identify which registration
the native thread loaded. Presentation limits and recipient identity require
independent verification.

For a version 1 profile, an embedding operator can pass a `CodexMailboxPresentation` as the third
argument to `runCodexMcpOwner`. Call its `prepare(native, threadId,
registrationId, encodedResultBytes)` to obtain a one-use `read` value and the
expected synthetic text. The original thread can call `scode_inbox({read})`
before ACP attachment. Both preparation and reading check the actual
thread-scoped MCP catalog and the live connection. A new connection under the
same registration requires a fresh sample. The encoded MCP response can be
measured at 4096–65536 bytes. Compare the returned text with the actual
model-facing input and use `cancel(read)` to discard an outstanding sample.
The operator retains responsibility for ordinary queue submission measurements
and for admitting the receiver.

On threads with paginated history, the owner reads turn headers and pages the
inputs of active turns. To choose a wake budget, it walks completed turns back
to the most recent one containing a non-wake input. A completed turn containing
only tool work leaves the previous budget in place. Reconciliation can stop
reading older terminal turns once it has found every requested ID. A missing ID
requires walking the remaining pages.

For legacy history the owner compares the full turn list to the stored
replay from `thread/read`. Turn order, status and all user inputs must agree
before the same receipt checks apply. A live event alone cannot establish
consumption. Autojoin still requires an explicit user root, even if a
thread's persisted inputs can be verified. Older hosts without full views
retain manual delivery.

Before each submission, the elected owner obtains a fresh no-ACK offer
and queues its text verbatim after a fixed peer-data
provenance line. Offer sizing accounts for the provenance, identity and JSON
escaping as well as the tool-result bound. An over-budget presentation refuses
before reserving a submission; it is never clipped. A read-alone tool window
uses the same conservative text bound.

The wake journal is `<stateDirectory>/<thread>.callback.jsonl.wake.jsonl`. That
file name and the `scode-wake:` client ID prefix are the binding's durable wake
identity. The owner syncs each slot before sending ordinary `thread/queue/add`
once. It never retries that ID. Complete native queue/history observations,
the binding-wide pending gate, the actual 60-second unresolved delay and the
three-submission limit are in force. An exhausted key reports
`delivery_exhausted` with its delivery ID. The owner can still reconcile a
persisted complete input for that key. The journal stores hashes alongside
eligible slots and contains no peer body or ACK token. The budget limits owner
submissions without limiting native turns or side effects. It does not qualify the installed
receiver or the ordinary CLI joining journey by itself.

When a root unloads or the owner stops, it refuses new mailbox calls and drains
an ACK already in flight before closing and joining the ACP child. A drain
failure still runs child cleanup and is reported; it never triggers another ACK.

A pre-existing thread can retain a temporary MCP config override. On Codex
0.162.1 an isolated actual app-server test showed that changing disk config
and calling `config/mcpServer/reload` still retained that thread override.
Do not treat disk configuration alone as a successful handoff. Verify the
supported same-thread migration independently, stop only the exact old owned
MCP/child pair, then verify the replacement command, same SID/thread, approvals
and single receiver. If the override cannot be removed safely, retain the old
owner and report the unresolved handoff. The presence of CODEX_THREAD_ID is an
optional consistency check, not proof of actual caller identity or exclusion.
Never hardcode that variable as a substitute for native binding/ownership.

## Validation boundaries

The committed process integrations exercise real ACP SDK stdio and MCP
clients, one child/session, permissions, exact Unicode input/output, typed
refusal, response loss, no retries, audit metadata and clean offline package
installation. Fixtures are protocol peers, not a real scode/Node/model backend.
They do not establish native worker pause/cancellation, mTLS policy, a real
Node append, actual idle wakeup or safe live migration. Those paired acceptance
receipts must identify the full CLI binary/source and each actual device.

### Native mailbox presentation fixture

After building this checkout, run the following through the repository's
managed host acceptance lease, with a fresh absolute output directory:

```sh
npm run test:codex-mailbox -- --codex /absolute/native/codex \
  --case real-mailbox --scode /absolute/qualified/scode \
  --output /absolute/new-evidence-directory
```

The fixture supports macOS and Windows. On Windows, also pass `--driver` with
JSON argv for Python and the existing `test/fixtures/nativeCodexTui.windows.py`
ConPTY driver, and `--process-probe` with JSON argv for Python and
`test/fixtures/nativeWindowsProcess.py`. The latter binds each original model
connection to its actual native PID through Windows APIs. `--temp-root` selects a private temporary parent when needed for
Windows socket-path limits. The receipt pins the driver and records the host;
a result on one OS does not qualify another. Windows fixture-server cleanup is
recorded separately and does not establish graceful shared-daemon shutdown.
The default journey also exercises implicit daemon discovery. On a runner
where discovery falls back to embedded execution, `--explicit-private-socket`
selects the fixture's own app-server with `--remote unix://PATH` under its isolated
`CODEX_HOME`. The listener, proxy and TUI use the same named socket, separate
from the managed daemon path. The receipt distinguishes this mode. All process and native
history checks still apply. This mode does not qualify implicit discovery.
It starts an isolated native app-server and an ordinary CLI in a real PTY, with a deterministic loopback Responses
endpoint. The `real-mailbox` case also starts two actual scode processes in a
private local-pair namespace. It sends a large frame, verifies all UTF-8
windows byte-for-byte in the model-facing requests before acknowledging it,
and checks that a valid token commits once while an invalid or repeated token
commits nothing. The private scode provider refuses requests; startup
`GET /v1/models` discovery is recorded separately and inference requests fail
the case. The receipt records exact binaries, source inputs, model requests,
queue submissions, turns and process cleanup. It does not use a real Node or
qualify enrollment, a published artifact, a production admission provider or
live receiver ownership. With `--case real-mailbox-restart`, an optional
`--previous-scode /absolute/previous/scode` creates the private receiver session on
the previous executable and joins its exit. The selected executable must
load that same session before the first peer send. The `real-mailbox-restart` variant closes and joins
the receiving scode after the model reads every window, loads the same ACP
session in a new process, and submits the original ACK token. It verifies the
persistent token authority, unchanged unread delivery identity and one commit;
it does not claim crash recovery or a production owner handoff.

Both long-message cases retain the full payload and the 16384-byte test queue
budget. The explicit recovery read uses the SDK's separate MCP result budget.
The first automatic fragment has no manual ACK. After this fragment, the
fixture requests every recovery window and checks the reassembled bytes.
The Windows 0.174.0 control `real-mailbox-default-limit` uses the old 16384-byte
result budget with no tool limit override. It requires an actual clipped
first window in the model request and verifies the same frame remains unread.

The `real-mailbox-burst` variant requires five distinct real appends within one
second, all five complete bodies in the native model request, and one reader
commit spanning those frames. Repeated model ACKs must make no further commit;
the native thread must finish idle with nothing unread after one wake submission.
It uses a separately recorded 32768-byte presentation bound. When the
first delivery contains only bodies, the fixture also requests a manual
inbox view to exercise the existing ACK and duplicate-ACK controls.

`native-settings-probe` creates a private native root with an explicit 64-token
per-tool override, then resumes it in the actual TUI. It compares that setting
with a 4096-token disk setting and records `config/read`,
thread-specific MCP inventory, and the tool text that reaches the model. It
also matches `server/diagnostics` to the owned process and executable. This
diagnoses the source of effective settings; it does not admit a production
binding or prove real mailbox acknowledgement behaviour.
On the measured 0.169.0 native binary, `config/read` reported 4096 while that
loaded thread's 64-token override truncated the middle of the model-facing
tool result. Its thread-specific MCP inventory did not report the effective
limit. These observations cannot supply production mailbox admission.

`native-settings-warm-resume` and `native-settings-cold-resume` request a new
MCP registration generation and a 4096-token tool limit on the same existing
private thread. Both check the original seed turn, the physical rollout file,
the active registration reported by native Codex, and the tool text in the
model request. On Windows 0.169.0 the subscribed thread retained its old
registration and 64-token limit. After the private thread unloaded, the
same-thread resume applied the requested generation and presented the full
4162-byte tool text. The fixture changes only its private home.

`real-mailbox-truncation` sets a deliberately small 256-token native tool limit
in its private home. An explicit fixture user turn reads five real scode frames;
their combined offer must lose its middle in the actual model request. Each
frame then must be read alone byte-for-byte before its ACK commits. A duplicate
ACK must commit nothing. No peer body is supplied in the user input and no wake
controller runs under the deliberately unqualified limit. This measures
truncation recovery separately from queue presentation and production admission.

Other `--case` values are `idle`, `active-reply-loss`, `active-request-loss`,
`active-recovery`, `active-steer`, `active-wake-steer`, `interrupted`,
`owner-crash-budget`, `request-loss-budget`, `whole-budget`, `wide-input`,
`host-receipt`, `host-render`, `host-profile` and `legacy-input`.
The `host-profile` case creates a private version 2 profile, runs the packaged
owner with stock Codex, and checks the live MCP inventory and tools sent to
the loopback model. Four complete native inputs must match their journal
records and produce one ACK to the simulated ACP peer.
The `request-loss-budget` case waits the real 60-second policy delay and
observes the three-submission cap across owner reopens.
`active-request-loss` drops the first request during a user turn. After
reopening the owner and completing the turn, it checks the actual idle
delay, one accepted queue item and one committed input. `active-recovery`
drops the reply to an accepted request and verifies that the queued input
stays protected through recovery. The interrupted case verifies
that manual recovery waits across an owner restart and becomes available
after delivery. Only the fixture user starts the interrupted queue.
The whole-budget case uses multibyte text and JSON
escapes to exercise the 4096-byte bounds. The wide-input case fills the
native queue bound independently of the smaller tool result. The host-receipt
case requires a targeted read from the original small window, the current
SDK admission provider and persisted, byte-exact native input. The reopened SDK owner must send exactly one acknowledgement
to a test ACP process without submitting another input. The host-render
case adds a private ACK line to that same full-budget body. It checks the
bounded extra reads on submission and recovery and requires the same
byte-exact native input. The legacy-input case creates its own user thread
and resumes that exact ID. If the resumed native inventory omits the user
classification, the real autojoin owner must refuse attachment. The fixture
separately verifies the receipt from the explicitly created root. These
cases cannot establish Rust mailbox commit behaviour.

`npm run test:codex-mailbox-protocol` is an optional process-level diagnostic
after building. It exercises ACP/MCP refusals, serialized ACKs,
paged native observations and owner reopens with protocol peers. It does not
replace the actual native PTY cases or the remaining crash, compaction,
receiver-seat and Node enrollment acceptance.
The close-drain process case holds an ACK inside an actual ACP child while its
root unloads, then requires the original response and one commit before the
child is closed. Its native endpoint and mailbox contents are protocol fixtures.

### Real paired process acceptance

`test/nativeFixture.py` drives an installed archive against a separately
verified full scode and matching Nexus daemon, with fresh fixture identities.
It boots/stops only its own throwaway founder, uses its existing offline mint
CLI, and deletes fixture keys/database/workspaces after stopping the daemon.
No running node, existing identity or shared launcher is used. Python 3 is a
test prerequisite only; the installed bridge requires Node alone.

After `npm test` and `npm run pack:runtime`, provide these environment values:

- `SCODE_TEST_BIN`, `SCODE_TEST_SHA256`, `SCODE_TEST_SOURCE`: absolute full CLI,
  its verified hash and source receipt.
- `NEXUSD_BIN`, `NEXUSD_SHA256`, `NEXUSD_TEST_TAG`: absolute matching daemon,
  its verified hash and pinned release tag.
- Optional `SCODE_TEST_PYTHON`: Python 3 executable (defaults to `python` on
  Windows and `python3` elsewhere).
- Optional `SCODE_NATIVE_TEST_ROOT`: a private evidence directory.

Run `npm run test:native`. npm supplies its own Node/npm paths. The fixture keeps
protocol/log/receipt evidence and always stops its own daemon. It installs the
archive offline, creates then reloads the sender's original SID through the
actual MCP bridge, verifies an actual mTLS Node append and native actor audit,
and requires zero inference requests while send/list run with an offline
recipient. It then starts the recipient for the first time and checks exact durable delivery.
The recipient's ordinary response inference is measured separately: it is not
part of the direct send and must not be silently counted as zero. Earlier
all-participant zero assertions exposed this distinction during bring-up.
In-flight blocking-worker pause, lost responses and original Codex thread
active/idle wakes remain separate native acceptance gates.

The first native fixture also tried starting and immediately closing/reloading
the recipient before the send; one run did not deliver within its unchanged
30-second budget. That unresolved receiver-reentry observation is retained as
a separate native lifetime/lease concern. The append fixture avoids that
unnecessary setup and does not claim to validate same-agent cold handoff.

Mailbox admission is a fact about the actual server, checked on each
connection, including a replacement proxy after reconnect. The CLI version or
SDK package alone cannot establish it: the proxy can reach an older shared
daemon. Autojoin refuses admission before enrollment or starting a peer
receiver when the server does not answer `thread/queue/list`,
`thread/turns/list` and `thread/read` for the thread; the root reports
`native_unqualified` and is checked again. While the native connection is
unavailable, unread frames stay in scode's mailbox. There is
no fallback to `turn/start` or `turn/steer`.
Admission does not restart a running native daemon or user frontend.
