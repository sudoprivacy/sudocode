"""Compare native terminal hosting using the fixed benchmark's calibration policy."""
import argparse
from contextlib import nullcontext
import json
import os
from pathlib import Path
import platform
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / ".github/local-acceptance"))
from checks import quiet_timing_gate, run_calibrated


def run(args):
    terminal = ROOT / "e2e/terminal-resize"
    output = args.output.resolve()
    output.mkdir(exist_ok=True, parents=True)
    evidence = {}
    failed = False

    def record(key, observation):
        if key == "noisy_attempts":
            observation = {**observation, "path": (Path(mode) / observation["path"]).as_posix()}
        evidence.setdefault(key, []).append(observation)
        (output / "calibration.json").write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")

    # An enclosing local acceptance may already provide a host gate.
    local_gate = platform.system() == "Darwin" and not os.environ.get("SCODE_TIMING_GATE_DIR")
    if local_gate:
        os.environ["SCODE_TIMING_GATE_DIR"] = str(output / "timing-gate")
    with quiet_timing_gate(output) if local_gate else nullcontext():
        for mode in ["passive", "observed"]:
            observation = ["--observe-control"] if mode == "observed" else []
            for profile in ["core", "stress", "browser"]:
                if profile == "browser":
                    name = "browser"
                    command = [sys.executable, str(terminal / "managed-benchmark.py"),
                               "--driver", args.browser_driver]
                else:
                    name = "rendering-" + profile
                    command = [sys.executable, str(terminal / "benchmark.py"), "--compare-hosting",
                               "--driver", args.render_driver, "--base", args.candidate, "--profile", profile]
                directory = output / mode / name
                command += [*observation, "--candidate", args.candidate, "--output", str(directory)]
                try:
                    run_calibrated(directory, f"{mode}-{name}", lambda: subprocess.run(command, check=True), record)
                    result = json.loads((directory / "report.json").read_text(encoding="utf-8"))
                    if result.get("status") != "passed":
                        raise ValueError(f"Comparator returned success without a passing report in {directory}")
                except (OSError, ValueError, subprocess.CalledProcessError) as error:
                    print(f"{mode}/{name}: {error}", file=sys.stderr, flush=True)
                    failed = True
    return int(failed)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--render-driver", required=True)
    parser.add_argument("--browser-driver", required=True)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--output", required=True, type=Path)
    sys.exit(run(parser.parse_args()))
