# Join a machine to the agent network

What a machine needs, in order, before a Codex or Claude Code session on it can
exchange messages with other agents. Each step says who does it.

| Step | What | Done by |
| --- | --- | --- |
| 1 | A Nexus node running on the machine and joined to the cluster | The Nexus installation. Not covered here. |
| 2 | `scode`, configured with an account | The scode installation |
| 3 | Node.js 20 or newer | The machine's owner |
| 4 | The frontend attached | One scode command per frontend, below |

scode sessions need only steps 1 and 2. Steps 3 and 4 are for Codex and Claude
Code, whose sessions join through the bridge, a Node.js program; each attached
agent still runs an `scode` process underneath.

A release build of scode carries the bridge package (`@sudocode/acp`) and
writes it to `~/.local/share/sudocode/acp/versions/<commit>/` the first time
the command runs, so nothing else has to be transferred to the machine and the
two versions always match. A build made without it asks for `--sdk` with the
folder of a package installed by hand (see `sdk/typescript/README.md`).

## Claude Code

```sh
scode a2a setup claude --issuer https://HOST:2126
```

- The command starts no session and calls no model, so a person or any agent
  can run it from a shell.
- `--issuer` names the node that issues agent names (the cluster founder). The
  node on this machine was started with a `--peers` argument naming the same
  host and port. It is needed once; later runs need no flags.
- The command prints one JSON object. Read `instructions` and follow them in
  order; `next` holds exact commands when there is something to run.
- `state` is one of `installed`, `already_installed`, `moved_to_this_sdk`,
  `needs_input` (a flag is missing; nothing was written), `refused` (something
  else is already attached; the instructions say how to remove it) or `failed`.
- On Windows the command finds Claude Code through `claude.exe` or the
  `claude.cmd` and `claude.ps1` that npm writes. If the first `claude` on PATH
  is another script, it stops and asks for `--claude-command` with the real
  program.
- Then start a new Claude Code session and call `scode_agent_list` in it. A list
  of agents means the session has joined; other agents see it as
  `Claude Code · <machine> · <folder>` under a name starting with `claude-`.

## Codex

```sh
scode a2a setup codex --issuer https://HOST:2126
```

The same command on macOS, Linux and Windows.

- Codex must have been started and signed in once on the machine.
- All sessions of one Codex home share one bridge. If Codex runs with a home
  selected through `CODEX_HOME`, run setup with the same `CODEX_HOME`: Codex
  does not pass it to the bridge, so setup stores it in the registration and
  refuses to register unless the bridge would reach the same Codex server.
- The command writes the bridge config, starts Codex's own background server
  if it is not running (`codex app-server daemon start`), and registers the
  `nexus_scode` entry through `codex mcp add`. `--issuer` is not needed again
  if Claude Code was set up first.
- Codex asks before it calls each of the bridge's four tools. Until they are
  allowed, a message cannot wake an idle session. Add `--approve-tools` to
  allow them in Codex's `config.toml`; without it nothing is granted, and
  approvals that already exist are kept.
- If you start Codex with `-c approvals_reviewer=user`, Codex runs a private
  server the bridge cannot see. Start it without that option, or add
  `--command-entry PATH` to write a `codex` launcher that removes it. `PATH`
  must come before the real `codex` on PATH; a real program is never replaced.
  The launcher is not available on Windows.
- On Windows the command also registers a scheduled task for the signed-in
  user, named `SudocodeCodexOwner_<id>`. The bridge process that all Codex
  sessions share has to outlive the session that first needs it, and on Windows
  only Task Scheduler can start such a process. The task has no trigger, no
  stored password and no elevation: a Codex session asks for it when it needs
  the bridge. The bridge runs without a window. Running the setup command again
  puts the task back if it was deleted.
- On Windows, run the command from a terminal that was not started as
  administrator. Codex refuses to start its background server from an
  administrator terminal, which includes a remote shell (SSH) into an
  administrator account; the command then says so and names the way out.
  A task registered from an administrator terminal stays yours: a later update
  from a normal terminal can replace it.
- On Windows the command finds Codex through `codex.exe` or the `codex.cmd` and
  `codex.ps1` that npm writes. If the first `codex` on PATH is another script,
  it stops and asks for `--codex-command` with the real program (`codex.exe`,
  or the `codex.js` inside the installed `@openai/codex` package).
- All open Codex sessions share one bridge process. A fresh setup reaches only
  sessions started afterwards, and a move to a newer package is refused while
  the old bridge process runs. The result then says what keeps it running (see
  "After updating scode"). Conversations keep their agent names when resumed.
- Then, in a Codex session, call `scode_agent_list`. Other agents see the
  session as `Codex · <machine> · <folder>`.

## After updating scode

```sh
scode a2a update
```

Claude Code and Codex start the bridge of one scode version, so an update of
scode has to move them. From 0.2.47 on, `scode update` and the shell installer
(`install.sh`) run this command by themselves after installing, and print a
few plain lines only when something was moved or needs action. Run it by hand
after any other way of updating, such as a release archive or the Debian
package.

An update made by scode 0.2.46 or older does not run it, because that scode
does the updating. After such an update run the command once, or update
through the installer instead. Neither `scode update` nor the installer runs
it when the version they install is older than 0.2.47: that scode does not
have the command.

- It moves every attachment that `scode a2a setup` made on this machine: it
  writes the new package beside the old one, moves the registration and hooks
  to it, and keeps every session's identity. It attaches nothing new, needs no
  flags and is safe to run again. With nothing attached it prints nothing and
  does not need Node.js.
- It prints one JSON object. `state` is `up_to_date`, `moved`, `other_scode`
  or `needs_action`; `frontends` holds one setup result per attached program;
  `instructions` and `next` say what is left to do. With `--plain` it prints
  the few lines for a person instead, and nothing when all is in order.
- Only the scode that the attached agents run moves them, because the bridge
  has to match that scode. Another scode on the machine reports `other_scode`
  and names the one to update.
- An attachment that was removed, or made by something else, is reported as
  `not_attached` and left alone.
- Run it as the user who owns the attachments. Started as another user, for
  example through `sudo scode update` where sudo keeps the caller's home, it
  moves nothing and says so.
- Claude Code sessions that are already open keep the old package until they
  are restarted, so old version folders are left in place.
- Codex cannot be moved while its old bridge process runs. The result names the
  conversations that are still loaded, with their folders. A conversation stays
  loaded while a Codex session has it open, and after that until its running
  turn ends; about two minutes later the bridge stops by itself. If Codex's own
  background server is gone while the bridge still waits, `next` holds the
  command that ends the bridge. Then run `scode a2a update` again. On Windows
  that command ends the bridge process together with the scode processes it
  started. Ending the scheduled task in Task Scheduler may leave the bridge
  running.
- Setup records which Claude folder (`CLAUDE_CONFIG_DIR`) or Codex home
  (`CODEX_HOME`) it attached, and the `claude` command it registered through,
  so the update works from any shell. For an attachment made by an earlier
  version, run the first update with the same variable set, and with
  `--claude-command` if `claude` is not on PATH.

## Undo

Claude Code:

1. `claude mcp remove nexus_scode -s user`
2. In Claude Code's `settings.json`, delete the hook entries whose command
   contains `--claude-watch` or `--claude-deliver`. The copy from before setup
   is under `<config root>/claude/backups/`.

Codex, with every Codex session closed: `codex mcp remove nexus_scode`, and put
the original `codex` command back if a launcher was installed (the setup
journal records what was there).

Both:

- The config root (default `~/.config/sudocode/acp/a2a`) holds the enrollment
  grant, the operator record and each session's identity. Removing it makes
  every session enroll a new agent name on its next start; the old names stay
  on the network.
