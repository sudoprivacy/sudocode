# Sudo Code

<p align="center">
  <img src="assets/logo.svg" alt="Sudo Code" width="600" />
</p>

<p align="center">
  <a href="#license"><img alt="License: MIT" src="https://img.shields.io/badge/License-MIT-blue.svg"></a>
  <img alt="Rust" src="https://img.shields.io/badge/rust-native-orange?logo=rust">
  <img alt="Platform: macOS, Linux, Windows" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey">
  <a href="docs/acp.md"><img alt="Protocol: ACP" src="https://img.shields.io/badge/protocol-ACP-purple"></a>
</p>

**A Rust coding agent built for hackers, that spends as little memory, CPU and
tokens as possible.**

Sudo Code (`scode`) reads your codebase, edits files and runs commands with the
model, account and permissions you choose. Use it in a terminal, from a script,
or from an editor through the **Agent Communication Protocol (ACP)**. All three
share one agent engine.

[Principles](#design-principles) · [Measured cost](#measured-cost) ·
[Get started](#get-started) · [Everyday workflows](#everyday-workflows) ·
[Architecture](#architecture) · [Contribute](#build-and-contribute) ·
[Documentation](#documentation)

<p align="center">
  <img src="assets/scode-demo.gif" alt="Sudo Code running in a terminal" width="900" />
</p>

## Design principles

Sudo Code follows two rules. Every feature and every change is judged by both.

1. **Build for hackers.**
2. **Keep performance and cost efficient to the extreme.**

### 1. Built for hackers

You see and control everything the agent does: the model, the account, the
permissions, the version and the work in progress. No feature is hidden because
someone might misuse it.

| You control | How |
| --- | --- |
| The running turn | Enter steers it, Tab queues the next message, Esc or Ctrl+C cancels it |
| The shell | `!` commands run directly, and their output joins the conversation |
| What the agent may touch | `read-only`, `workspace-write` and `danger-full-access` permission modes |
| Context and cost | Context inspection, compaction, resume, and the cache share of every turn |
| Model and account | A provider, account or proxy per project |
| Extensions | Skills, plugins, hooks, MCP servers and CLI packages |
| Parallel work | Sub-agents, background tasks, and peer Agents through Nexus |
| Where it runs | Inline in your terminal, from scripts, or in editors and apps through ACP |

Output stays inline in your terminal, so native scrollback, pipes and tmux keep
working. Plugins written for Claude Code or Codex are read through their
`.claude-plugin` and `.codex-plugin` manifests; the
[plugin guide](docs/plugins.md) lists what carries over. There is no telemetry
unless you opt in.

### 2. Efficiency to the extreme

Agents often run several at a time, on the same machine as a local model. Every
MiB the agent holds is taken from model weights and KV cache, and every prompt
token sent without a cache hit is paid for again. Sudo Code treats memory, CPU
and tokens as budgets:

- **Memory and CPU are gated.** Every change to the terminal interface is
  measured in a real terminal against a fixed baseline. It fails if it exceeds
  a hard ceiling or shows a statistically confident regression.
- **The prompt cache stays warm.** Provider caches match only a byte-exact
  prefix. Each session saves its system prompt and reuses it through turns,
  compaction, restarts and forks; the date stays out of the system prompt, and
  tools keep a fixed order. Tests capture the actual outgoing requests and check
  that the prefix holds.
- **Cost is visible.** Each turn shows its cache read and write share in the
  status line. `scode cache stats` reports cache reuse across sessions and
  classifies each cache break by cause.

## Measured cost

One `scode` process, release build, on Linux CI. A scripted model streams over
local HTTP, so network and model time are excluded. Each value is the median of
seven paired runs; ranges span seven workloads: short and long replies, a 12 KB
Markdown reply, foreground and background tasks, and a 30-turn session
([source run, 2026-10-28](https://github.com/sudoprivacy/sudocode/actions/runs/40774198468)).

| Metric | Measured | Budget |
| --- | ---: | ---: |
| Peak memory (RSS) | 30–35 MiB | 80 MiB |
| Memory growth over 30 turns | 1.8 MiB | 16 MiB |
| Typing latency, key to echo (P95), including while streaming | 3–4 ms | 50 ms |
| CPU per turn (stream a reply while typing, pasting and resizing) | 0.20–0.26 s | 0.8 s |
| CPU while idle at the prompt | ≤ 10 ms per second | — |
| Terminal output while idle | 0 bytes | 0 bytes |
| First text on screen after the model starts streaming | 59–78 ms | 3 s |
| Cancel, Esc to a ready prompt (P95) | 81 ms | 200 ms |
| Resize redraw (P95) | 41 ms | 100 ms |
| Paste (P95) | 2–3 ms | 100 ms |

Every release build must also start in under 100 ms on Linux, macOS and
Windows. Downloads are 14–16 MB per platform.

Prompt cache in real use: on one maintainer's machine, 49 Anthropic sessions
(6,887 requests) read 88.5% of their cached prompt tokens back from the cache
and wrote only 11.5% anew.

These numbers cover the `scode` process alone; the tools it runs, the model
server and Nexus are measured separately. RSS includes shared pages. The
[performance gate](e2e/terminal-resize/README.md#release-performance-gate)
defines the workloads, and
[`performance-policy.json`](e2e/terminal-resize/performance-policy.json) holds
the budgets. [`scode cache stats`](CONTRIBUTING.md#measuring-prompt-cache-behaviour)
shows your own prompt-cache numbers.

### Next to Claude Code and Codex CLI

One Intel Mac, one empty folder and one prompt for all three, each with no
extensions loaded: no MCP servers, plugins, apps or hooks. Values are medians
of five sessions per tool, three of them with one model reply
([method and raw data](docs/research/agent-footprint-2026-12-21/README.md)).

| | Sudo Code 0.2.48 | Claude Code 2.1.353 | Codex CLI 0.179.0 |
| --- | ---: | ---: | ---: |
| Memory idle at the prompt (RSS) | 14 MiB | 108 MiB | 112 MiB |
| The same, as macOS memory footprint | 6 MB | 39 MB | 49 MB |
| Peak memory during one reply (RSS) | 27 MiB | 129 MiB | 143 MiB |
| CPU while idle at the prompt | 0.6 ms per second | 1.2 ms per second | 1.9 ms per second |
| CPU from launch to an idle prompt | 0.14 s | 0.72 s | 0.96 s |
| CPU for the first reply | 0.38 s | 0.36 s | 1.50 s |
| Startup, `--version` | 16 ms | 29 ms | 27 ms |
| Binary on disk | 43 MB | 316 MB | 319 MB |

Sudo Code holds an eighth to a fifth of the memory of either, and uses the
least CPU while idle. An idle prompt runs no timer
([#1715](https://github.com/sudoprivacy/sudocode/pull/1715)); release 0.2.46
ran one and used 3.4 ms per second
([history](docs/research/agent-footprint-2026-12-21/README.md#how-idle-cpu-changed)).
Launch and the first reply together cost Sudo Code 0.67 s of CPU, against
1.06 s and 2.46 s. On the first reply alone it is level with Claude Code.
Each tool ran its own default model (Opus 5.5 for Sudo Code and Claude Code,
GPT-6.2-Sol for Codex), so CPU per reply also depends on the model's stream.
This is one machine and one short prompt: a snapshot, not a ranking.

<a id="quick-start"></a>

## Get started

<a id="install"></a>

### 1. Install

On **macOS or Linux**:

```sh
curl -fsSL https://raw.githubusercontent.com/sudoprivacy/sudocode/main/install.sh | sh
```

The installer selects the host architecture and verifies the archive's SHA-256
against the release checksum manifest. To inspect it first, download
[`install.sh`](install.sh); `sh install.sh --help` lists its options. Running it
again updates scode, and from 0.2.47 on also moves Claude Code and Codex
sessions that are [attached to the agent network](docs/a2a-join-a-machine.md#after-updating-scode).

| Platform | Release architectures | Installation options |
| --- | --- | --- |
| macOS | Apple silicon, Intel | Shell installer or release archive |
| Linux | ARM64, x64 | Shell installer, release archive, or [Debian/Ubuntu package](docs/linux-deb-install.md) |
| Windows | ARM64, x64 | Extract the matching ZIP and add its directory to `PATH` |

Downloads are on [GitHub Releases](https://github.com/sudoprivacy/sudocode/releases/latest).
For an explicit per-user destination, run the downloaded script with
`--prefix "$HOME/.local/bin"`; `--no-sudo` prevents sudo use.
[Installation and updates](docs/usage.md#installation-and-updates) covers version
pinning, the China mirror, and `scode update`.

### 2. Configure a model and open your project

This example uses an **Anthropic API key** and the `sonnet` model alias:

```sh
export ANTHROPIC_API_KEY='your-api-key'
cd /path/to/your/repository
scode --auth api-key --model sonnet --permission-mode workspace-write
```

Try a concrete task:

> Find where requests are authenticated. Explain the flow, then add a regression
> test for an expired token.

This example selects `workspace-write`: file writes stay inside the workspace
and shell mutations request approval. The CLI's default permission mode is
`danger-full-access`. See [permissions and sandboxing](docs/permissions-and-sandbox.md)
for the exact boundaries and the optional Linux sandbox.

On a fresh interactive launch, choose **single-agent** or **multi-agent** mode.
Single-agent mode needs no separate Nexus service. Multi-agent mode reuses a
configured Nexus connection or prepares shared local services. Use `scode setup`
to change that choice; [shared local services](docs/shared-services.md) explains
setup and runtime ownership.

To let an external ACP client work in the same native terminal session, start
from the project directory with a configured local Nexus node:

```sh
scode managed --controller-agent-name CONTROLLER
scode managed --controller-agent-name CONTROLLER -- --resume
```

Replace `CONTROLLER` with the name of an existing Nexus agent authorized to
manage sessions on that node. Its name must differ from the project's terminal
agent. You can type and select text in the terminal as usual. Either frontend
can answer a question or approve a tool. The first valid answer closes the
request on both. See the [managed CLI design](docs/design/managed-native-cli.html).

Other providers, subscription tokens, proxies, and per-project accounts are
covered in [authentication](docs/authentication.md) and [models](docs/models.md).
`scode --account PROFILE --model MODEL` selects a configured account and model
for one invocation.

### 3. Check your setup

```sh
scode doctor
scode --help
```

`doctor` reports configuration and authentication diagnostics; `--help` lists
the current command surface.

## Everyday workflows

Run these commands from the repository you want to work on:

| Goal | Command |
| --- | --- |
| Start an interactive session | `scode` |
| Run a task and exit | `scode -p "Explain how authentication works in this repository"` |
| Get one JSON result for a script | `scode -p --output-format json "Summarize the current changes"` |
| Stream complete messages as JSON lines | `scode -p --output-format stream-json "Review the current diff"` |
| Resume the most recent interactive session | `scode --resume` |
| List saved sessions | `scode --resume list` |
| Resume a specific session | `scode --resume <session-id-or-path>` |
| Start the ACP server over stdio | `scode acp` |
| Start the browser UI and ACP WebSocket server | `scode acp serve --port 8080` |
| Inspect configuration | `scode config` |
| Inspect recorded prompt-cache behavior | `scode cache stats` |
| Check for an update | `scode update --check` |

The browser UI is at `http://localhost:8080/`; ACP WebSocket clients connect to
`ws://localhost:8080/ws`. The [ACP guide](docs/acp.md) covers client integration,
permissions, and session controls.

### Pursue a goal

Use `/goal Reproduce the resize bug and verify the fix in a PTY` to keep a
task active across turns. Check progress with `/goal`, pause with `/goal pause`
and continue with `/goal resume`. Ordinary messages keep their existing priority.
See [goals, plans and progress](docs/usage.md#goals-plans-and-progress) for
review, recovery and shared-session behavior.

### While the agent is working

| Action | Default interactive control |
| --- | --- |
| Add guidance to the current task | Type a message and press **Enter**. Delivery occurs at a safe model boundary. |
| Save a message for the next turn | Type it and press **Tab**; slash completion retains its Tab behavior. |
| Deliver pending messages now | Press **Esc** when messages are pending. |
| Cancel the current turn | **Ctrl+C**, or **Esc** when no messages are pending. |

The [input guide](docs/usage.md#steering-queueing-and-cancellation) explains
draft preservation, queue recall and cancellation.
Use `/tasks` to inspect background work and `/context` to inspect context usage.

### Bring project context and tools

| Context or extension | Where to start |
| --- | --- |
| Repository instructions | `AGENTS.md` in your project; see [interactive commands](docs/usage.md#interactive-repl). |
| Settings, providers, and memory | Global `~/.nexus/sudocode/` and project `.nexus/sudocode/`; see [directory and override rules](docs/usage.md#global-and-project-directories). |
| Skills, plugins, and MCP tools | [Plugin and skill guide](docs/plugins.md). |
| Existing CLI tool packages | Install or symlink a whole package under a config root's `cli-tools/`; see [the package contract](docs/usage.md#cli-packages). |

CLI package discovery advertises package names and their `tools/` paths. The
agent inspects and invokes existing entrypoints through its shell tool;
discovery does not execute package code or turn arbitrary files into model tools.

<a id="position-in-the-larger-picture"></a>

## Architecture

The terminal UI and ACP adapter share a command/event boundary. Model calls,
tool execution, and session behavior live behind it.

```mermaid
flowchart TB
    Terminal["Terminal and shell scripts"] --> CLI["scode CLI"]
    Clients["Editors and Sudowork"] --> ACP["ACP server: stdio / WebSocket"]
    Browser["Embedded browser UI"] --> ACP
    CLI --> Boundary["engine-core: commands and events"]
    ACP --> Boundary
    Boundary --> Engine["engine-host + runtime"]
    Engine --> Models["Model provider"]
    Engine --> Tools["File / shell tools and extensions"]
    Engine --> Data["Workspace and session data"]
    Engine -. "Shared runtime" .-> Nexus["Nexus: peers and managed Agents"]
```

| Component | Responsibility |
| --- | --- |
| **Sudo Code** | The agent engine, terminal interface, ACP adapter, and local shared-service lifecycle. |
| **[Sudowork](https://sudowork.sudoprivacy.com)** | A desktop UI that can use Sudo Code as an execution engine. |
| **Nexus** | Storage, authenticated communication, and managed runtime services for connected Agents. |

Standalone `scode` works without a separate Nexus daemon. A cohosted deployment
runs the engine inside `nexusd-cohost`; its storage, identity, and model-routing
requirements are defined in the
[Agent storage contract](docs/design/agent-context-storage-matrix.html#agent-delivery-contract)
and [deployment boundaries](docs/permissions-and-sandbox.md).

<a id="agent-communication-and-hosting"></a>

Delegation and peer communication have different lifetimes:

| Mechanism | Scope |
| --- | --- |
| `agent_spawn` | A model tool that delegates a child task in the current process. |
| `agent_list` and `send` | Model tools for discovering and messaging peer Agents. An inbox receipt confirms the write, not that a peer has acted. |
| Nexus `ManagedAgentService` | Creates and controls independent managed Agent sessions. |

The [engine boundary](rust/crates/engine-core/src/lib.rs) defines the code-level
contract; the [Nexus integration architecture](https://s.shareone.vip/s/nexus-integration-architecture)
documents transport and hosting.

## Build and contribute

Install [rustup and the native build tools](CONTRIBUTING.md#prerequisites).
The repository pins the Rust version. See [First contribution](CONTRIBUTING.md#first-contribution)
for a short offline CLI test and fork instructions.

```sh
git clone https://github.com/sudoprivacy/sudocode.git
cd sudocode
# Optional on a cold cache with Python 3.11+ to skip nexus-vfs history
python3 -B .github/scripts/seed_vfs.py
cd rust
cargo build --locked --release -p rusty-sudocode-cli --bin scode
./target/release/scode --help
```

The binary is `rust/target/release/scode` (`scode.exe` on Windows). Credentials
are needed for live model calls; compiling the CLI does not require them.

| If you want to… | Start here |
| --- | --- |
| Change terminal input or rendering | [`rust/crates/rusty-sudocode-cli/`](rust/crates/rusty-sudocode-cli/) |
| Integrate a frontend | [ACP](docs/acp.md), the [TypeScript client](sdk/typescript/README.md), and [`engine-core`](rust/crates/engine-core/src/lib.rs) |
| Change model or tool execution | [`engine-host`](rust/crates/engine-host/src/lib.rs) and the [workspace map](rust/README.md) |
| Verify a change and open a PR | [Required checks](CONTRIBUTING.md#required-checks) and [PR workflow](CONTRIBUTING.md#pull-request-guidelines) |
| Find planned work and acceptance evidence | [Roadmap](sudo-code-roadmap.html) |

User-facing changes use real PTY workflows; rendering changes also have browser
interaction and scoped performance checks. GitHub-hosted CI runs offline checks
for contributors on any machine. Signed local acceptance is optional. Changes
land through the merge queue. See the [test policy](CONTRIBUTING.md#test-policy).

Issues and discussion are welcome in any language. Canonical project
documentation is in English.

## Documentation

| You need… | Reference |
| --- | --- |
| Terminal usage, sessions, background tasks, and context | [Usage](docs/usage.md) |
| Credentials, accounts, endpoints, and models | [Authentication](docs/authentication.md) · [Models](docs/models.md) |
| Approval rules, filesystem scope, and sandboxing | [Permissions and sandbox](docs/permissions-and-sandbox.md) |
| Editor, browser, or application integration | [ACP](docs/acp.md) · [TypeScript client](sdk/typescript/README.md) |
| Skills, plugins, and MCP | [Extensions](docs/plugins.md) |
| Shared services, Agent identity, and durable storage | [Local services](docs/shared-services.md) · [Storage matrix](docs/design/agent-context-storage-matrix.html) |
| Container deployment | [Containers](docs/container.md) |
| Crate responsibilities and contributor rules | [Rust workspace](rust/README.md) · [Contributing](CONTRIBUTING.md) |

Browse the [documentation index](docs/README.md) for the full map. Each topic
guide owns its detailed configuration and behavior.

## License

[MIT](LICENSE). Contributors retain their copyright.
