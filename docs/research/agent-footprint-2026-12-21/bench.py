"""Idle and one-reply footprint of terminal coding agents, in a real terminal (tmux).

Usage: bench.py <results.jsonl> <round> <reply:0|1> <tool>=<binary> ...

Each tool runs in a fresh session in an empty directory on a private tmux
server. Only the agent's own process is measured. Model credentials come
from the caller's environment and are never written to disk or argv.
"""
import json, os, re, subprocess, sys, time

HOME = os.environ["HOME"]
BENCH = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PROJ = os.path.join(BENCH, "proj")
PROMPT = "Count from 1 to 300, one number per line, and output nothing else."
SECRET = ["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL"]
# The maintainer's Claude Code opt-outs, kept so the run does not re-enable them.
OPT_OUT = ["DISABLE_AUTOUPDATER", "DISABLE_TELEMETRY", "DISABLE_ERROR_REPORTING", "DISABLE_GROWTHBOOK",
           "DO_NOT_TRACK", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY",
           "DISABLE_FEEDBACK_COMMAND", "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL"]

SERVER_ENV = {"HOME": HOME, "USER": os.environ.get("USER", ""), "SHELL": "/bin/zsh", "LANG": "en_US.UTF-8",
              "TERM": "xterm-256color", "PATH": "/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin"}
for name in SECRET:
    SERVER_ENV[name] = os.environ[name]
_user = json.load(open(os.path.join(HOME, ".claude", "settings.json"))).get("env", {})
for name in OPT_OUT:
    if name in _user:
        SERVER_ENV[name] = str(_user[name])
EXTRA = SECRET + [n for n in OPT_OUT if n in SERVER_ENV]
SCRUB = ["/usr/bin/env"] + [x for n in EXTRA for x in ("-u", n)]
TMUX = ["/usr/local/bin/tmux", "-L", "scbench", "-f", "/dev/null"]


def tmux(*args, check=True):
    r = subprocess.run(TMUX + list(args), env=SERVER_ENV, capture_output=True, text=True)
    if check and r.returncode:
        raise RuntimeError(r.stderr.strip())
    return r.stdout


def screen(name):
    return "\n".join(l.rstrip() for l in tmux("capture-pane", "-p", "-t", name).splitlines())


def procs():
    out = subprocess.run(["/bin/ps", "-axo", "pid=,ppid=,rss=,time=,comm="], capture_output=True, text=True).stdout
    table = {}
    for line in out.splitlines():
        parts = line.split(None, 4)
        if len(parts) < 5:
            continue
        pid, ppid, rss, t, comm = parts
        f = t.split(":")
        cpu = float(f[-1]) + 60 * int(f[-2]) + (3600 * int(f[-3]) if len(f) == 3 else 0)
        table[int(pid)] = {"ppid": int(ppid), "rss_mib": int(rss) / 1024, "cpu_s": cpu, "comm": comm}
    return table


def sample(root):
    """(main process, whole tree) -> rss MiB, cpu s, process count."""
    table = procs()
    if root not in table:
        raise RuntimeError("measured process exited")
    pids, frontier = [], [root]
    while frontier:
        pid = frontier.pop()
        pids.append(pid)
        frontier += [p for p, v in table.items() if v["ppid"] == pid]
    return {"rss": table[root]["rss_mib"], "cpu": table[root]["cpu_s"],
            "tree_rss": sum(table[p]["rss_mib"] for p in pids), "tree_cpu": sum(table[p]["cpu_s"] for p in pids),
            "procs": len(pids), "children": sorted({os.path.basename(table[p]["comm"]) for p in pids if p != root})}


def footprint(pid):
    """macOS physical footprint (what Activity Monitor shows as Memory), in MiB."""
    out = subprocess.run(["/usr/bin/footprint", str(pid)], capture_output=True, text=True).stdout
    unit = {"KB": 1 / 1024, "MB": 1, "GB": 1024}
    found = {}
    for key in ("phys_footprint", "phys_footprint_peak"):
        m = re.search(rf"{key}:\s*([\d.]+)\s*(KB|MB|GB)", out)
        if m:
            found[key] = round(float(m.group(1)) * unit[m.group(2)], 1)
    return found


def has_line(text, value):
    return any(l.strip(" ⏺•│") == value for l in text.splitlines())


TOOLS = {
    "scode": {"argv": lambda b: SCRUB + [b], "env": {"SCODE_GLOBAL_CONFIG_DIR": os.path.join(BENCH, "scode-home")},
              "ready": lambda s: "❯" in s and "danger-full-access" in s,
              "done": lambda s: "turn 1 ·" in s},
    "claude": {"argv": lambda b: [b, "--strict-mcp-config", "--setting-sources", "project,local"], "env": {},
               "ready": lambda s: "Claude Code v" in s and "\u276f" in s and "trust this folder" not in s,
               "done": lambda s: has_line(s, "300") and "esc to interrupt" not in s},
    # No extensions: the maintainer's MCP server, plugin and the apps feature are switched off.
    "codex": {"argv": lambda b: SCRUB + [b, "-c", "model_reasoning_effort=medium",
                                         "-c", "mcp_servers.nexus_scode.enabled=false",
                                         "-c", 'plugins."github@openai-curated".enabled=false',
                                         "--disable", "apps"], "env": {},
              "ready": lambda s: "? for shortcuts" in s,
              "done": lambda s: has_line(s, "300") and "esc to interrupt" not in s},
}


def wait_for(name, predicate, timeout, on_screen=None):
    deadline = time.time() + timeout
    while time.time() < deadline:
        text = screen(name)
        if on_screen:
            on_screen(text)
        if predicate(text):
            return text
        time.sleep(0.25)
    raise RuntimeError(f"{name}: timeout; screen was:\n{screen(name)[-1500:]}")


def run(name, binary, round_no, reply):
    spec = TOOLS[name]
    tmux("kill-session", "-t", name, check=False)
    cmd = ["new-session", "-d", "-s", name, "-x", "120", "-y", "40", "-c", PROJ]
    for k, v in spec["env"].items():
        cmd += ["-e", f"{k}={v}"]
    started = time.time()
    tmux(*cmd, *spec["argv"](binary))
    pid = int(tmux("display-message", "-p", "-t", name, "#{pane_pid}").strip())
    trusted = []

    def accept_trust(text):
        if name == "claude" and "Yes, I trust this folder" in text and not trusted:
            trusted.append(1)
            tmux("send-keys", "-t", name, "Down")
            time.sleep(0.3)
            tmux("send-keys", "-t", name, "Enter")

    wait_for(name, spec["ready"], 90, accept_trust)
    row = {"tool": name, "round": round_no, "pid": pid, "to_prompt_s": round(time.time() - started, 2)}
    time.sleep(15)

    idle, first = [], sample(pid)
    # CPU time since the process started: launch, drawing the prompt and the 15 seconds after it.
    row["start_cpu_s"] = round(first["cpu"], 2)
    t0 = time.time()
    for _ in range(30):
        time.sleep(1)
        idle.append(sample(pid))
    window = time.time() - t0
    rss = sorted(s["rss"] for s in idle)
    row.update(idle_rss_mib=round(rss[len(rss) // 2], 1), idle_rss_max_mib=round(rss[-1], 1),
               idle_tree_rss_mib=round(sorted(s["tree_rss"] for s in idle)[len(idle) // 2], 1),
               idle_cpu_ms_per_s=round((idle[-1]["cpu"] - first["cpu"]) * 1000 / window, 2),
               idle_procs=max(s["procs"] for s in idle), children=idle[-1]["children"],
               idle_footprint_mib=footprint(pid).get("phys_footprint"))

    if reply:
        before = sample(pid)
        tmux("send-keys", "-t", name, "-l", PROMPT)
        time.sleep(0.5)
        tmux("send-keys", "-t", name, "Enter")
        sent, peak, tree_peak, last, stable, checked = time.time(), before["rss"], before["tree_rss"], None, 0, 0.0
        finished = None
        while time.time() - sent < 240:
            time.sleep(0.2)
            s = sample(pid)
            peak, tree_peak = max(peak, s["rss"]), max(tree_peak, s["tree_rss"])
            if time.time() - checked >= 1:
                checked = time.time()
                text = screen(name)
                if spec["done"](text):
                    finished = finished or time.time()
                    stable = stable + 1 if text == last else 0
                    if stable >= 2:
                        break
                last = text
        else:
            # Optional: a program to examine the session before it is closed.
            if os.environ.get("BENCH_ON_REPLY_TIMEOUT"):
                subprocess.run([os.environ["BENCH_ON_REPLY_TIMEOUT"], name, str(pid)] + TMUX, env=SERVER_ENV)
            raise RuntimeError(f"{name}: reply timeout; screen was:\n{screen(name)[-1500:]}")
        after = sample(pid)
        text = screen(name)
        row.update(reply_s=round(finished - sent, 1), reply_cpu_s=round(after["cpu"] - before["cpu"], 2),
                   reply_peak_rss_mib=round(peak, 1), reply_tree_peak_rss_mib=round(tree_peak, 1),
                   reply_complete=has_line(text, "300") and has_line(text, "299"))
        time.sleep(5)
        fp = footprint(pid)
        row.update(after_rss_mib=round(sample(pid)["rss"], 1), after_footprint_mib=fp.get("phys_footprint"),
                   peak_footprint_mib=fp.get("phys_footprint_peak"),
                   tail=[l[:100] for l in text.splitlines() if l.strip()][-4:])
    tmux("kill-session", "-t", name, check=False)
    time.sleep(2)
    return row


if __name__ == "__main__":
    out, round_no, reply = sys.argv[1], int(sys.argv[2]), sys.argv[3] == "1"
    tools = [a.split("=", 1) for a in sys.argv[4:]]
    tools = tools[round_no % len(tools):] + tools[:round_no % len(tools)]
    for name, binary in tools:
        try:
            row = run(name, binary, round_no, reply)
        except Exception as error:  # keep the other tools' samples
            tmux("kill-session", "-t", name, check=False)
            row = {"tool": name, "round": round_no, "error": str(error)[:1200]}
        with open(out, "a") as f:
            f.write(json.dumps(row, ensure_ascii=False) + "\n")
        print(json.dumps({k: v for k, v in row.items() if k != "tail"}, ensure_ascii=False))
