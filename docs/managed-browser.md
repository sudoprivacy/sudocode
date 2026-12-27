# Managed browser contract

This is the acceptance contract for hosts that offer a managed browser to
Sudo Code. A host must qualify the execution path before advertising the
capability. A browser skill or a successful ACP handshake alone cannot
establish that the browser is managed.

## Execution and identity

| Responsibility | Authority |
| --- | --- |
| User, Agent, environment, thread and native session binding | Authenticated host and placement registry |
| Native session, tool admission, approval and cancellation | Execution engine |
| Profile, Chrome process, active target, input and observation | Local ai-dev-browser service |
| Viewer authorization, frame presentation and handoff requests | Host and viewer |
| Business account, fixed network exit, live browser and revocation | Account provider |

An environment belongs to one tenant and owner. It can run several Agents.
In a cloud or private Kubernetes deployment, the same user gVisor Pod runs
`nexusd-cohost` and a browser sidecar. Only the sidecar mounts the browser
volume. Keep Nexus data on its own volume. On a Mac, `nexusd-cluster` runs
`scode acp managed` and the browser service runs natively on the same Mac.
A single-host deployment can use an OS service. Start Chrome on demand.

A saved profile belongs to an immutable Agent instance within its owner
and execution environment. Derive that identity from the verified binding
even after reconnect. A session acquires temporary exclusive use. A second
session can continue other work. It cannot operate the profile, open a
duplicate browser under the same identity, or displace the current holder.
A deployment move must stop the old writer and verify retained storage first.

A business browser is a separate capability. For example, a machine operator
can use its own browser for diagnostics. To act on an account it must obtain
the provider's approval for that account and attach to the provider's current
job. Check the job, profile binding and permission again before each effect.
Keep the provider's existing network exit. On a change or revocation, stop
and discard the handle. Do not copy profile data or terminate the owner's
browser when detaching.

## Execution boundary

The [ACP host negotiation](acp.md#local-browser-for-a-restored-session)
binds a local browser capability to one restored session. Check the grant in the service immediately before each effect.
Bind navigation, tabs, keyboard, pointer, screenshots, uploads and downloads
to that session. Accept session file handles instead of host paths. Do not
accept a profile path, CDP endpoint, host token or routing identity from
the model. If the capability is unavailable, report it and keep the browser
closed. Never fall back to an unrelated Chrome instance.

The viewer and execution adapter must address the same live target. Use
the host connection for pixels and viewer input. Use ACP for the conversation,
attention and tool approval. Keep grants, viewer state, input epochs and
frames out of persistent settings and transcripts. Revoke pending renewals
and delayed operations alongside the current grant.

A shared Pod network permits loopback access across containers. A shared
OS account can expose profile files to other processes. Validate isolation
from untrusted command execution in each environment, including raw browser
debugging endpoints and OS input. A separate container or an authenticated
application API alone does not establish that isolation.

## Handoff

1. Resolve the request to the original Agent, native session and target.
   Correlate any pending question by its existing request ID. Never infer
   a grant from model text or a notification.
2. Fence new browser actions and drain in-flight effects. If pausing engine
   tools, follow the negotiated [tool pause protocol](acp.md#human-takeover-of-tools).
   It cancels the turn. A timeout leaves takeover pending.
3. Present the original target. Prompt the operator only after the current
   viewer has painted a frame and acquired input for that generation.
   A second viewer or stale frame cannot establish readiness.
4. Reject Agent actions during takeover, including tab activation, retries
   and background work. A viewer disconnect drops viewer input and keeps
   automation paused. Recheck authorization and target on reconnect.
5. On explicit return, drain human input and observe the current page before
   restoring automation. A failed observation leaves control paused. Resume
   paused tools with the matching epoch and reacquire a fresh grant. Never
   replay a click or submission with an unknown outcome.

## Acceptance

On each placement, verify two Agents for one owner and two sessions for
one Agent. Check separate login state, profile reuse after replacement,
refusal of simultaneous use, and loss of a retained volume. Verify that
the viewer and execution tool see the same unsent draft. Switch tabs as
the operator, disconnect, return control and confirm exactly one submission.
Revoke an in-flight grant and a queued renewal. Check provider revocation,
stale job identity and preservation of the provider's original browser.
Record fixtures, native engine verification and live deployment separately.
