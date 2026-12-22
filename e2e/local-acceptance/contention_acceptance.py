"""Exercise the timing quiet gate and the noisy-scenario retry with real processes.

Contenders run `yes` (busy) or `sleep` (idle) under a private name that the
gate is told to watch, so other builds on this host cannot affect the
fixture. Busy contenders burn one core for a few seconds. Nothing here
measures performance, changes machine settings or grants product acceptance.
"""

import argparse
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time


SOURCE = Path(__file__).resolve().parents[2]
COMPILER = "scfixturecc"


def load():
    spec = importlib.util.spec_from_file_location("contention_profiles", SOURCE / ".github/local-acceptance/checks.py")
    profiles = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(profiles)
    return profiles


def watched(directory, program):
    """A symlink sets argv[0]; macOS kills a renamed copy of a system binary."""
    binary = directory / program / COMPILER
    if not binary.exists():
        binary.parent.mkdir(parents=True)
        binary.symlink_to(shutil.which(program))
    return binary


def contender(directory, seconds, program="yes"):
    """Start a watched process that is not a child of this one. Its own alarm
    ends it after `seconds`, which survives the exec."""
    import psutil

    binary = watched(directory, program)
    arguments = f" {seconds}" if program == "sleep" else ""
    started = subprocess.run(["/bin/sh", "-c", f"perl -e 'alarm shift; exec {{$ARGV[0]}} @ARGV' {seconds} "
                              f'"{binary}"{arguments} >/dev/null 2>&1 & echo $!'],
                             capture_output=True, text=True, check=True)
    pid = int(started.stdout.strip())
    # The shell reports a PID before Perl execs the watched program. CPU
    # counters survive exec, so sampling across it can charge startup to sleep.
    process = psutil.Process(pid)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if process.cmdline()[:1] == [str(binary)]:
            return pid
        time.sleep(.02)
    stop(pid)
    raise RuntimeError(f"Contender {pid} did not enter {program} before sampling")


def stop(pid):
    """Kill a contender only while the pid still belongs to it."""
    import psutil

    with contextlib.suppress(psutil.Error):
        process = psutil.Process(pid)
        if Path(process.cmdline()[0]).name == COMPILER:
            process.kill()


def gate(directory, name):
    profiles = load()
    profiles.platform.system = lambda: "Linux" if name == "gate-other-platform" else "Darwin"
    os.environ.update({
        "SCODE_TIMING_GATE_COMPILERS": COMPILER, "SCODE_TIMING_GATE_DOCKER": "0",
        "SCODE_TIMING_GATE_LOAD_PER_CPU": "100000", "SCODE_TIMING_GATE_QUIET_SECONDS": "2",
        "SCODE_TIMING_GATE_MAX_WAIT_SECONDS": "4" if name in {"gate-persistent", "gate-noisy-report"} else "30",
        "SCODE_TIMING_GATE_ANSWER_MARGIN_SECONDS": "20",
        "SCODE_TIMING_GATE_DIR": str(directory / "timing-gate"),
    })
    if name == "gate-unanswered":
        # A serving marker without a live host gate: the container must not wait forever.
        (directory / "timing-gate").mkdir()
        (directory / "timing-gate/serving.json").write_text(json.dumps(
            {"version": 1, "quiet_seconds": 2, "max_wait_seconds": 1, "answer_margin_seconds": 1}))
        started = time.monotonic()
        answer = profiles.timing_gate_wait("short", 1)
        assert answer == {"case": "short", "attempt": 1, "answered": False}, answer
        assert time.monotonic() - started < 10
        return
    pids, child = [], None
    if name == "gate-own-child":
        # A compiler this run started itself is not contention from elsewhere.
        child = subprocess.Popen([str(watched(directory, "yes"))], stdout=subprocess.DEVNULL)
    elif name == "gate-idle":
        # A watched name that uses no CPU, like `cargo run` keeping a server up.
        pids.append(contender(directory, 120, program="sleep"))
    elif name == "gate-delayed":
        pids.append(contender(directory, 6))
    elif name in {"gate-persistent", "gate-noisy-report"}:
        pids.append(contender(directory, 60))
    try:
        started = time.monotonic()
        if name == "gate-noisy-report":
            printed, caught = io.StringIO(), None
            try:
                with contextlib.redirect_stdout(printed), profiles.quiet_timing_gate(directory):
                    profiles.timing_gate_wait("short", 1)
                    time.sleep(3)  # the measurement, with the contender still running
                    report = profiles.container_profile_output(directory, "rendering") / "measurements/report.json"
                    report.parent.mkdir(parents=True)
                    report.write_text(json.dumps({"status": "noisy"}))
                    raise RuntimeError("Local acceptance failed (1); fixture measurement")
            except RuntimeError as error:
                caught = error
            assert str(caught) == "Local acceptance failed (1); fixture measurement", caught
            lines = [line for line in printed.getvalue().splitlines() if line.startswith("TIMING_CONTENTION=")]
            assert len(lines) == 1, printed.getvalue()
            named = json.loads(lines[0].removeprefix("TIMING_CONTENTION="))["contenders"]
            assert any(row["pid"] == pids[0] and row["name"] == COMPILER for row in named), named
            return
        with profiles.quiet_timing_gate(directory):
            answer = profiles.timing_gate_wait("short", 1)
            waited = time.monotonic() - started
            # The wait limit covers the whole run, so a later gate does not wait again.
            again = profiles.timing_gate_wait("short", 2) if name == "gate-persistent" else None
        if name == "gate-other-platform":
            assert answer is None and not (directory / "timing-gate").exists(), answer
            assert not (directory / "host-contention.json").exists()
            return
        assert answer["answered"], answer
        evidence = json.loads((directory / "host-contention.json").read_text())
        assert len(evidence["gates"]) == (2 if again else 1) and not evidence["errors"], evidence
        seen = evidence["gates"][0]["while_waiting"]["processes"]
        if name in {"gate-quiet", "gate-own-child", "gate-idle"}:
            assert answer["quiet"] and waited < 15 and not seen, (answer, waited, seen)
        elif name == "gate-delayed":
            assert answer["quiet"] and waited >= 5, (answer, waited)
            assert seen[str(pids[0])]["cpu"] >= 10, seen
        else:
            assert not answer["quiet"] and 3.5 <= answer["waited_seconds"] < 15, answer
            assert any(row["pid"] == pids[0] for row in answer["contenders"]), answer
            assert again["answered"] and not again["quiet"] and again["waited_seconds"] < 4, again
    finally:
        for pid in pids:
            stop(pid)
        if child is not None:
            child.kill()
            child.wait()


def matrix(directory, name):
    """Drive the production scenario loop with a stub measurement command."""
    profiles = load()
    for key in ["SCODE_TIMING_GATE_DIR", "SCODE_RENDERING_PROFILE"]:
        os.environ.pop(key, None)
    terminal = directory / "terminal"
    terminal.mkdir()
    policy_path = terminal / "performance-policy.json"
    policy_path.write_text(json.dumps({"profiles": {"core": ["short"]}, "rounds": 1}))
    pairs = [{"stage": "aa", "round": 0, "side": "base"}, {"stage": "aa", "round": 0, "side": "candidate"}]
    plan = {"unjudged_warmups": 0, "policy_sha256": hashlib.sha256(policy_path.read_bytes()).hexdigest(),
            "cases": ["short"], "total_samples": 2, "samples": {"short": 2}, "pairs": {"short": pairs}}
    outcomes = {"matrix-noisy-then-pass": ["noisy", "passed"], "matrix-failed": ["failed"],
                "matrix-always-noisy": ["noisy", "noisy", "noisy"], "matrix-after-candidate": ["noisy"],
                "matrix-invalid": [None]}[name]
    calls = []

    def command(*args):
        output, selected = Path(args[args.index("--output") + 1]), Path(args[args.index("--policy") + 1])
        status = outcomes[len(calls)]
        calls.append(status)
        if status is None:
            raise RuntimeError("Local acceptance failed (23); no scenario report")
        output.mkdir(parents=True)
        sampled = [dict(pair, stage="ab") for pair in pairs] if name == "matrix-after-candidate" else pairs
        (output / "report.json").write_text(json.dumps({
            "policy": json.loads(selected.read_text()), "policy_sha256": hashlib.sha256(selected.read_bytes()).hexdigest(),
            "status": status, "metrics": [], "calibration": [],
            "samples": [{**pair, "path": f"{pair['side']}.json", "data": {"metadata": {"observer": "fixture"}}}
                        for pair in sampled] if status in {"passed", "noisy"} else [],
            "base_sha256": "base", "candidate_sha256": "candidate", "driver_sha256": "driver", "harness_sha256": "harness",
            "failures": [] if status == "passed" else [f"short/resize_ms: {status} fixture"]}))
        if status != "passed":
            raise RuntimeError("Local acceptance failed (1)")

    output = directory / "measurements"
    failed = False
    try:
        profiles.rendering_cases(terminal, ["benchmark"], output, command, plan)
    except RuntimeError:
        failed = True
    report = json.loads((output / "report.json").read_text())
    noisy = report.get("noisy_attempts", [])
    if name == "matrix-noisy-then-pass":
        assert not failed and calls == ["noisy", "passed"] and report["status"] == "passed", (calls, report)
        assert [row["path"] for row in noisy] == ["short.noisy-1"]
        assert json.loads((output / "short.noisy-1/report.json").read_text())["status"] == "noisy"
        assert json.loads((output / "short/report.json").read_text())["status"] == "passed"
        assert len(report["samples"]) == 2 and all(row["path"].startswith("short/") for row in report["samples"])
    elif name == "matrix-failed":
        assert failed and calls == ["failed"] and report["status"] == "failed" and not noisy, (calls, report)
    elif name == "matrix-after-candidate":
        assert failed and calls == ["noisy"] and not noisy, (calls, report)
    elif name == "matrix-always-noisy":
        assert failed and calls == ["noisy"] * 3 and report["status"] == "noisy", (calls, report)
        assert [row["path"] for row in noisy] == ["short.noisy-1", "short.noisy-2"]
    else:
        assert failed and calls == [None] and report["status"] == "invalid" and not noisy, (calls, report)
    assert "timing_gates" not in report, "No host gate serves a direct scenario run"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--scenario")
    args = parser.parse_args()
    output = args.output.resolve()
    if output == SOURCE or SOURCE in output.parents:
        raise RuntimeError("Keep fixture output outside the source checkout")
    if args.scenario:
        (gate if args.scenario.startswith("gate-") else matrix)(output, args.scenario)
        return
    output.mkdir(parents=True, exist_ok=False)
    names = ["matrix-noisy-then-pass", "matrix-failed", "matrix-always-noisy", "matrix-after-candidate", "matrix-invalid",
             "gate-other-platform", "gate-unanswered"]
    # The host gate serves macOS only; its native process and load probes need POSIX.
    if os.name == "posix":
        names += ["gate-quiet", "gate-own-child", "gate-idle", "gate-delayed", "gate-persistent",
                  "gate-noisy-report"]
    results = []
    for name in names:
        directory = output / name
        directory.mkdir()
        command = [sys.executable, str(Path(__file__).resolve()), "--output", str(directory), "--scenario", name]
        with (directory / "driver.log").open("w") as stream:
            completed = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT, timeout=120)
        if completed.returncode:
            log = directory / "driver.log"
            raise AssertionError(f"Contention fixture failed without retry: {log}\n{log.read_text(errors='replace')[-3000:]}")
        results.append({"scenario": name, "exit_code": completed.returncode})
    (output / "result.json").write_text(json.dumps({
        "kind": "native-infrastructure-fixtures", "scenarios": results,
        "product_or_real_timing_acceptance_claimed": False,
    }, indent=2) + "\n")
    print(f"PASS: timing quiet gate, contender waits, unanswered gates and noisy-only retries; {output}")


if __name__ == "__main__":
    main()
