# Footprint next to Claude Code and Codex CLI (2026-12-21)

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

| Metric | Sudo Code 0.2.48 | Claude Code 2.1.353 | Codex CLI 0.179.0 |
| --- | ---: | ---: | ---: |
| Idle memory, RSS (MiB) | 13.6 [13.1–19.9] | 108.3 [107.6–108.8] | 111.6 [108.9–111.9] |
| Idle memory, macOS footprint (MB) | 5.9 [5.4–9.6] | 39 [39–41] | 49 [47–49] |
| Idle CPU (ms per second) | 0.6 [0.6–0.9] | 1.2 [1.2–1.3] | 1.9 [1.5–1.9] |
| CPU from launch to the idle window (s) | 0.14 [0.09–0.33] | 0.72 [0.38–0.80] | 0.96 [0.91–1.13] |
| Peak memory during the reply, RSS (MiB) | 26.6 [26.4–27.1] | 129.0 [126.6–129.4] | 142.8 [139.3–144.6] |
| Peak macOS footprint through the reply (MB) | 13 [13–14] | 48 [46–49] | 67 [64–69] |
| CPU for the first reply (s) | 0.38 [0.38–0.73] | 0.36 [0.28–0.39] | 1.50 [1.48–1.53] |
| CPU from launch through the first reply (s) | 0.67 [0.48–0.82] | 1.06 [0.66–1.12] | 2.46 [2.39–2.66] |
| Time to finish the reply (s) | 8.0 [7.9–23.1] | 12.3 [10.2–13.4] | 14.5 [13.6–14.6] |
| Startup, `--version` median (ms) | 15.5 | 29.2 | 27.4 |
| Startup, `--version` P95 (ms) | 19.6 | 34.2 | 33.4 |
| Binary on disk (MB) | 43 | 316 | 319 |

Idle rows have five sessions per tool; reply rows have three. Every tool
idled as a single process. "CPU from launch through the first reply" adds the
two CPU rows above it, session by session.

What the numbers say:

- **Memory.** At the prompt Sudo Code holds about an eighth of the RSS of
  either tool, and during the reply about a fifth. Its idle RSS settles near
  13 MiB in some sessions and near 20 MiB in others; the
  [first sitting](#21-december-first-sitting) had a median of 20.8.
- **Idle CPU.** Sudo Code uses the least: 0.6 ms per second, against 1.2 and
  1.9. Release 0.2.46 used the most, 3.4; see
  [how idle CPU changed](#how-idle-cpu-changed).
- **CPU for a session.** From launch through the first reply, Sudo Code used
  0.67 s, Claude Code 1.06 s and Codex 2.46 s. Sudo Code spends the least
  before the prompt. On the first reply alone it is level with Claude Code;
  see [the first reply in 0.2.48](#the-first-reply-in-0248). Codex ran a
  different model; see [Limits](#limits).
- **Startup.** Sudo Code starts 12 to 14 ms sooner than either.

### The first reply in 0.2.48

Release 0.2.46 used 0.24 s of CPU for the first reply on 17 December. Release
0.2.48 used 0.38 s here and 0.50 s in the first sitting. The work did not
grow. It moved from launch into the first reply:

| Sudo Code build | CPU 10 s after the prompt is ready (s) | First reply (s) | Second reply, same session (s) |
| --- | ---: | ---: | ---: |
| 0.2.46 | 0.26, 0.30 | | |
| 0.2.47-rc.1 | 0.30, 0.36, 0.41 | 0.22 | 0.18 |
| 0.2.48 | 0.05, 0.05, 0.09 | 0.44 | 0.23 |

The likely cause is
[#1727](https://github.com/sudoprivacy/sudocode/pull/1727), which creates the
HTTP client on the first request instead of at launch. That is read from its
diff and from these figures; the builds between were not measured one by one.
The two older builds first offered the update to 0.2.48, which was declined,
and that is part of their figure before the prompt.

Sudo Code's CPU for a reply also grows with how long the reply takes: while a
turn runs, the status row redraws every 80 ms. The reply that took 23.1 s
cost 0.73 s; the two that took 8 s cost 0.38 s each.

## What was measured

- **Machine.** Intel Core i9-9880H (16 logical CPUs), 16 GB, macOS 26.6.2.
  Other work was running; the load average was between 2 and 10.
- **Sudo Code.** The `scode-macos-x64.tar.gz` asset of release v0.2.48, checked
  against the release's SHA-256 manifest.
- **Claude Code.** The native 2.1.353 binary from the standard installer.
- **Codex CLI.** The native 0.179.0 binary shipped inside the `@openai/codex`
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
  0.177.4 idled at 213 MiB RSS and 98 MB footprint on this machine, where the
  account has a GitHub connector. The table uses the leaner configuration.

## Procedure

Sessions run in a private tmux server (120×40) with a clean environment, in an
empty folder. tmux is a real terminal, so each tool draws its normal interface.

1. Start the tool and wait until its prompt is on screen. For Claude Code,
   accept the trust question for the empty folder.
2. Wait 15 seconds. Read the CPU time the process has used so far: this is
   "CPU from launch to the idle window".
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

## Earlier measurements

### 21 December, first sitting

The same builds and driver, about an hour before the results above, with a
load average between 5 and 11. The driver did not yet record the CPU used
before the idle window.

| Metric | Sudo Code 0.2.48 | Claude Code 2.1.353 | Codex CLI 0.179.0 |
| --- | ---: | ---: | ---: |
| Idle memory, RSS (MiB) | 20.8 [13.7–23.0] | 106.7 [93.2–107.7] | 110.9 [107.4–111.0] |
| Idle memory, macOS footprint (MB) | 9.8 [6.1–12.0] | 38 [38–39] | 48 [45–49] |
| Idle CPU (ms per second) | 0.8 [0.6–0.9] | 1.2 [1.2–2.3] | 2.5 [1.8–4.9] |
| Peak memory during the reply, RSS (MiB) | 26.9 [25.4–28.4] | 128.7 [127.1–128.9] | 141.6 [138.9–142.6] |
| CPU for the first reply (s) | 0.50, 0.51 | 0.52 [0.45–0.86] | 1.91 [1.86–2.20] |
| Time to finish the reply (s) | 7.5, 9.7 | 28.0 [13.2–56.2] | 14.6 [14.1–14.9] |
| Startup, `--version` median (ms) | 21.2 | 36.1 | 36.8 |

**One Sudo Code session did not finish and is left out.** All 300 lines were
on screen, but the status row stayed at `Working... (13s)` and the line that
ends a turn never appeared; the driver gave up after 240 seconds. The cause is
not known. It did not happen in the other 23 turns that release 0.2.48 ran
against the model that day, nor in 60 sessions against a local stand-in for
the model. `bench.py` can now run a program on such a session before closing
it (`BENCH_ON_REPLY_TIMEOUT`). Sudo Code's idle rows in this table have four
sessions and its reply rows have two.

### How idle CPU changed

On 17 December release 0.2.46 used the most CPU of the three while idle. The
cost came from a fixed 80 ms timer in the interface loop.
[#1715](https://github.com/sudoprivacy/sudocode/pull/1715) removed it: the loop
now sleeps until something happens or a deadline it has set arrives. Release
0.2.48 is the first stable release with the change.

| Date | Sudo Code build | Idle CPU (ms per second) | Measured with |
| --- | --- | ---: | --- |
| 17 December | 0.2.46 | 3.4 [3.3–3.8] | Claude Code 2.1.348: 1.2. Codex CLI 0.177.4: 1.5 |
| 19 December | 0.2.46 | 2.8 [2.8–3.1] | |
| 19 December | local build of #1715 (`f985c22e3`) | 0.6 [0.6–0.6] | |
| 20 December | 0.2.46 | 3.6 [3.3–3.7] | Claude Code 2.1.348: 1.5 [1.2–2.1], and 146.5 in one session. Codex CLI 0.179.0: 2.2 [1.8–3.9] |
| 20 December | nightly 2026-12-20 (`3610f28`) | 0.6 [0.6–0.9] | the same sitting |
| 21 December | 0.2.48 | 0.6 [0.6–0.9] | the [results](#results) above |

- **Five idle sessions per build**, with the same driver on the same machine.
  Builds measured together ran in one sitting, in an order that rotated or
  alternated each round.
- **The idle-only sittings of 19 and 20 December** gave Sudo Code a throwaway
  configuration root with a placeholder endpoint. The idle window makes no
  model call.
- **One Claude Code session on 20 December installed an update.** It read
  146.5 ms per second, and version 2.1.353 appeared on disk during its window.
  It counts in that median and is left out of the range.
- **Resolution.** `ps` reports CPU time in 10 ms steps. A build that uses
  20 ms in a 32-second window reads 0.6, and one that uses 30 ms reads 0.9.
- **Day to day.** Release 0.2.46 read 3.4, 2.8 and 3.6 on three days. Allow
  for that spread when comparing figures from different days.

### 17 December: release 0.2.46

| Metric | Sudo Code 0.2.46 | Claude Code 2.1.348 | Codex CLI 0.177.4 |
| --- | ---: | ---: | ---: |
| Idle memory, RSS (MiB) | 21.3 [18.5–21.7] | 106.5 [105.4–106.8] | 107.1 [92.6–109.4] |
| Idle memory, macOS footprint (MB) | 10.0 [9.2–11.0] | 39 [38–39] | 47 [45–49] |
| Idle CPU (ms per second) | 3.4 [3.3–3.8] | 1.2 [1.2–1.2] | 1.5 [1.5–2.1] |
| Peak memory during the reply, RSS (MiB) | 26.0 [21.1–26.7] | 125.4 [115.9–126.4] | 125.7 [124.0–136.5] |
| Peak macOS footprint through the reply (MB) | 14 [13–14] | 47 [46–49] | 64 [60–64] |
| CPU for the first reply (s) | 0.24 [0.23–0.26] | 0.41 [0.39–0.44] | 1.75 [1.52–1.92] |
| Time to finish the reply (s) | 7.7 [7.2–8.3] | 9.1 [8.6–9.6] | 14.2 [13.9–14.4] |
| Startup, `--version` median (ms) | 17.8 | 30.9 | 31.7 |
| Startup, `--version` P95 (ms) | 23.1 | 37.1 | 38.6 |
| Binary on disk (MB) | 41 | 307 | 306 |

The load average was between 4 and 10. Codex started through its npm launcher
(`node codex.js`) took a median 104.6 ms to print its version, because the
launcher starts Node first.

The samples of every earlier sitting are in [`results.json`](results.json),
under `first_sitting_2026_12_21`, `first_reply_cost_2026_12_21`,
`idle_recheck_2026_12_20`, `idle_recheck_2026_12_19` and
`release_0_2_46_2026_12_17`.

## Limits

- **One machine.** Intel, macOS, 16 GB. Linux, Windows and Apple silicon were
  not measured.
- **Different models.** Reply time and CPU include how each tool handles its
  own model's stream. Sudo Code and Claude Code used the same model family;
  Codex did not, so its reply CPU is not a like-for-like comparison.
- **One short reply.** Text only, about 300 lines, no tool calls. Long
  sessions, large diffs and tool output were not measured.
- **The first reply of a session.** It includes work a tool does once, such
  as opening its connection. Later replies were measured for Sudo Code only.
- **Sampling.** RSS peaks between samples can be missed. `ps` reports CPU time
  in 10 ms steps.
- **Load.** The machine was busy. Memory and CPU time are less sensitive to
  that than wall time, but they still vary; the ranges show by how much.
- **Versions move.** These are the versions installed on 2026-12-21.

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
