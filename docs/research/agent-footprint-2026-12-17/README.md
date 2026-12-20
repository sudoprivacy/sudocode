# Footprint next to Claude Code and Codex CLI (2026-12-17)

How much memory and CPU does a terminal coding agent cost while it waits at the
prompt and while it streams one reply? This note measures Sudo Code, Claude
Code and Codex CLI on one machine, under one rule: **no extensions**. No tool
loads MCP servers, plugins, apps or hooks, so each is measured as its own
process.

The summary is in the main [README](../../../README.md#measured-cost). This
note holds the method, the full results and their limits. The exact drivers
are [`bench.py`](bench.py) and [`startup.py`](startup.py); every sample is in
[`results.json`](results.json).

## Results

Medians, with the range across sessions in brackets.

| Metric | Sudo Code 0.2.46 | Claude Code 2.1.348 | Codex CLI 0.177.4 |
| --- | ---: | ---: | ---: |
| Idle memory, RSS (MiB) | 21.3 [18.5–21.7] | 106.5 [105.4–106.8] | 107.1 [92.6–109.4] |
| Idle memory, macOS footprint (MB) | 10.0 [9.2–11.0] | 39 [38–39] | 47 [45–49] |
| Idle CPU (ms per second) | 3.4 [3.3–3.8] | 1.2 [1.2–1.2] | 1.5 [1.5–2.1] |
| Peak memory during the reply, RSS (MiB) | 26.0 [21.1–26.7] | 125.4 [115.9–126.4] | 125.7 [124.0–136.5] |
| Peak macOS footprint through the reply (MB) | 14 [13–14] | 47 [46–49] | 64 [60–64] |
| CPU for the reply (s) | 0.24 [0.23–0.26] | 0.41 [0.39–0.44] | 1.75 [1.52–1.92] |
| Time to finish the reply (s) | 7.7 [7.2–8.3] | 9.1 [8.6–9.6] | 14.2 [13.9–14.4] |
| Startup, `--version` median (ms) | 17.8 | 30.9 | 31.7 |
| Startup, `--version` P95 (ms) | 23.1 | 37.1 | 38.6 |
| Binary on disk (MB) | 41 | 307 | 306 |

Idle rows have five sessions per tool; reply rows have three. Every tool
idled as a single process.

What the numbers say:

- **Memory.** Sudo Code holds about a fifth of the RSS of either tool, and a
  quarter to a fifth of the macOS footprint.
- **CPU per reply.** Sudo Code used the least. Claude Code used 1.7 times as
  much on the same model family. Codex used about 7 times as much, on a
  different model; see [Limits](#limits).
- **Idle CPU.** Sudo Code used the most: 3.4 ms per second, against 1.2 and
  1.5. All three stay under 0.5% of one core. The cause has since been
  removed, and the nightly build now uses the least of the three; see the
  [update](#update-idle-cpu-after-the-idle-loop-change).
- **Startup.** Sudo Code starts about 13 ms sooner than either. Codex started
  through its npm launcher (`node codex.js`) takes a median 104.6 ms, because
  the launcher starts Node first.

## What was measured

- **Machine.** Intel Core i9-9880H (16 logical CPUs), 16 GB, macOS 26.6.2.
  Other work was running; the load average was between 4 and 10.
- **Sudo Code.** The `scode-macos-x64.tar.gz` asset of release v0.2.46, checked
  against the release's SHA-256 manifest.
- **Claude Code.** The native 2.1.348 binary from the standard installer.
- **Codex CLI.** The native 0.177.4 binary shipped inside the `@openai/codex`
  npm package, started directly. This is Codex's best case: it leaves out the
  Node launcher process.

## Configuration: no extensions

| Tool | How extensions were kept out |
| --- | --- |
| Sudo Code | A fresh configuration root (`SCODE_GLOBAL_CONFIG_DIR`) set up with `scode setup --mode local`. No MCP servers, no Nexus. |
| Claude Code | `--strict-mcp-config --setting-sources project,local` in an empty folder, so user settings (hooks, plugins) and MCP servers are not loaded. |
| Codex CLI | The maintainer's configuration with its MCP server and plugin disabled, plus `--disable apps`. |

Other settings that affect the comparison:

- **Models.** Each tool used its default model on the maintainer's accounts:
  Opus 5.5 for Sudo Code and Claude Code, GPT-6.2-Sol for Codex. Codex was set
  to its default `medium` reasoning effort.
- **Claude Code background traffic.** Telemetry, error reporting, auto-update
  and non-essential traffic were switched off by environment variables, as they
  are on the maintainer's machine. If anything, this lowers Claude Code's
  numbers.
- **Codex apps.** The `apps` feature is on by default. With it left on, Codex
  idled at 213 MiB RSS and 98 MB footprint on this machine, where the account
  has a GitHub connector. The table uses the leaner configuration.

## Procedure

Sessions run in a private tmux server (120×40) with a clean environment, in an
empty folder. tmux is a real terminal, so each tool draws its normal interface.

1. Start the tool and wait until its prompt is on screen. For Claude Code,
   accept the trust question for the empty folder.
2. Wait 15 seconds.
3. **Idle window, 30 seconds.** Sample the tool's process once per second.
   Report the median RSS and the CPU time used per second. Read the macOS
   physical footprint (`footprint`, the figure Activity Monitor shows as
   Memory) at the end.
4. **Reply.** Type `Count from 1 to 300, one number per line, and output
   nothing else.` and press Enter. Sample five times per second until lines
   299 and 300 are on screen and the screen has stopped changing. Report the
   peak RSS, the CPU time used and the peak physical footprint.
5. Close the session.

Each tool ran five sessions, in an order that rotates every round. The first
three rounds include the reply. Startup is the wall time of `--version` with
output discarded: 40 samples per tool after five warm-ups, with the tools
interleaved.

RSS counts every resident page, including pages of the binary that are shared
and can be dropped. The physical footprint counts memory the process alone
keeps alive. Both are shown because they answer different questions.

## Update: idle CPU after the idle loop change

The idle cost above came from a fixed 80 ms timer in the interface loop.
[#1715](https://github.com/sudoprivacy/sudocode/pull/1715) removed it: the loop
now sleeps until something happens or a deadline it has set arrives. The
nightly channel carries the change from `nightly 2026-12-20 (3610f28)`. No
stable release carries it yet.

### 20 December: the published nightly next to all three

Five idle sessions per build, with the same driver on the same machine, in one
sitting. The order rotated each round.

| Build | Idle CPU (ms per second) | Idle memory, RSS (MiB) |
| --- | ---: | ---: |
| Sudo Code 0.2.46 | 3.6 [3.3–3.7] | 15.8 [12.3–21.8] |
| Sudo Code nightly 2026-12-20 (3610f28) | 0.6 [0.6–0.9] | 20.0 [13.8–20.5] |
| Claude Code 2.1.348 | 1.5 [1.2–2.1], and 146.5 in one session | 105.3 [76.2–144.7] |
| Codex CLI 0.179.0 | 2.2 [1.8–3.9] | 108.5 [92.9–110.4] |

- **Builds.** Sudo Code is the `scode-macos-x64.tar.gz` asset of release
  v0.2.46 and of the nightly, each checked against its SHA-256 manifest.
  Claude Code is the 2.1.348 binary of 17 December. Codex CLI is 0.179.0,
  because 0.177.4 was no longer installed.
- **One Claude Code session installed an update.** It read 146.5 ms per
  second, and version 2.1.353 appeared on disk during its window. It counts in
  the median and is left out of the range.
- **Resolution.** `ps` reports CPU time in 10 ms steps. The nightly used 20 ms
  in three of its 32-second windows and 30 ms in two, which read as 0.6 and
  0.9.
- **Configuration.** Sudo Code used a throwaway configuration root with a
  placeholder endpoint. Claude Code and Codex CLI used the switches in the
  table above. The idle window makes no model call.
- **Load.** The load average was between 6 and 18.
- **Not measured again.** The reply rows, the macOS footprint and startup.

### 19 December: a local build of #1715

Five sessions per build, alternating which build ran first.

| Build | Idle CPU (ms per second) | Idle memory, RSS (MiB) |
| --- | ---: | ---: |
| Release 0.2.46 | 2.8 [2.8–3.1] | 20.2 [13.2–20.4] |
| `main` after #1715 | 0.6 [0.6–0.6] | 20.3 [14.3–20.9] |

The second build is a local `cargo build --release` of commit `f985c22e3`, the
head of #1715.

Release 0.2.46 read 3.4 on 17 December, 2.8 on 19 December and 3.6 on
20 December. Allow for that day-to-day spread when comparing figures from
different days.

The samples are under `idle_recheck_2026_12_19` and `idle_recheck_2026_12_20`
in [`results.json`](results.json).

## Limits

- **One machine.** Intel, macOS, 16 GB. Linux, Windows and Apple silicon were
  not measured.
- **Different models.** Reply time and CPU include how each tool handles its
  own model's stream. Sudo Code and Claude Code used the same model family;
  Codex did not, so its reply CPU is not a like-for-like comparison.
- **One short reply.** Text only, about 300 lines, no tool calls. Long
  sessions, large diffs and tool output were not measured.
- **Sampling.** RSS peaks between samples can be missed. `ps` reports CPU time
  in 10 ms steps.
- **Load.** The machine was busy. Memory and CPU time are less sensitive to
  that than wall time, but they still vary; the ranges show by how much.
- **Versions move.** These are the versions installed on 2026-12-17.

Sudo Code's Linux CI numbers under a scripted model are in the main README;
they come from the [performance gate](../../../e2e/terminal-resize/README.md#release-performance-gate).

## Running it again

The drivers need macOS, tmux and the three tools installed and signed in. They
contain the switches for this machine's configuration; change `TOOLS` in
`bench.py` for another one.

```sh
python3 startup.py startup.json scode=/path/to/scode claude=/path/to/claude codex=/path/to/codex
python3 bench.py sessions.jsonl 0 1 scode=/path/to/scode codex=/path/to/codex claude=/path/to/claude
```

`bench.py` takes a results file, a round number and `1` to include the reply.
It expects an empty `proj/` folder and the Sudo Code configuration root
`scode-home/` beside its own folder. The reply makes one real model call per
tool.
