"""Wall time of `<tool> --version`, interleaved samples, clean environment."""
import json, os, statistics, subprocess, sys, time

tools = dict(a.split("=", 1) for a in sys.argv[2:])
out = sys.argv[1]
env = {k: os.environ[k] for k in ("HOME", "USER", "LANG", "TMPDIR") if k in os.environ}
env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin:" + os.path.dirname(os.environ.get("NODE", "/usr/bin/true"))
env["TERM"] = "xterm-256color"
WARM, N = 5, 40
samples = {name: [] for name in tools}
versions = {}
for name, cmd in tools.items():
    argv = cmd.split("\x1f") + ["--version"]
    for _ in range(WARM):
        r = subprocess.run(argv, env=env, capture_output=True, text=True)
    versions[name] = (r.stdout or r.stderr).strip().splitlines()[0]
for _ in range(N):
    for name, cmd in tools.items():
        argv = cmd.split("\x1f") + ["--version"]
        t = time.perf_counter()
        r = subprocess.run(argv, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        samples[name].append((time.perf_counter() - t) * 1000)
        assert r.returncode == 0, (name, r.returncode)
report = {}
for name, v in samples.items():
    v.sort()
    report[name] = {"version": versions[name], "n": len(v), "median_ms": round(statistics.median(v), 1),
                    "p95_ms": round(v[int(0.95 * (len(v) - 1))], 1), "min_ms": round(v[0], 1)}
    print(name, report[name])
json.dump({"report": report, "samples_ms": samples}, open(out, "w"))
