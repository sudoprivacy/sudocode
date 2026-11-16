"""Additional direct/managed GUI comparison; the fixed rendering gate stays separate."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys

from benchmark import assess, control_observation, digest, paired_samples, verify_digest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["driver", "candidate", "output"]:
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--observe-control", action="store_true")
    args = parser.parse_args()
    managed_hosting = "managed-observed" if args.observe_control else "managed"
    for name in ["NEXUS_A2A_TEST_ENDPOINT", "NEXUS_A2A_TEST_CERT_DIR", "NEXUS_A2A_DAEMON_PID"]:
        if not os.environ.get(name):
            parser.error(f"isolated authenticated daemon requires {name}")
    if "SCODE_MANAGED_MEASUREMENT" in os.environ:
        parser.error("hosting selection belongs to this paired runner")
    if args.output.exists() and any(args.output.iterdir()):
        parser.error("choose an empty output directory to retain all earlier evidence")
    args.output.mkdir(parents=True, exist_ok=True)
    here = Path(__file__).resolve().parent
    policy = json.loads((here / "gui-policy.json").read_text())
    assert all(policy["rounds"][key] >= 3 for key in ["calibration", "comparison"])
    spec = importlib.util.spec_from_file_location("gui_smoke", here / "gui-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    report = {
        "version": 1, "status": "running", "comparison": f"same executable, direct/{managed_hosting}",
        "candidate_sha256": digest(args.candidate), "driver_sha256": digest(args.driver),
        "policy": policy, "policy_sha256": digest(here / "gui-policy.json"),
        "accounting": "launcher/CLI plus daemon CPU and positive daemon RSS increase; browser separately; absolute daemon samples retained",
        "harness_sha256": {name: digest(here / name) for name in [
            "managed-benchmark.py", "benchmark.py", "gui-smoke.py", "gui.cjs", "gui.html",
            "host.cjs", "resources.cjs", "paint.cjs", "browser.cjs",
        ]},
        "samples": [], "unjudged_warmups": 0,
    }
    controls, comparisons = {"browser": []}, {"browser": []}
    environment = None

    def save():
        (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")

    def sample(stage, number, side):
        nonlocal environment
        hosting = managed_hosting if stage == "ab" and side == "candidate" else "direct"
        location = args.output / f"{stage}-{number:02d}-{side}"
        location.mkdir()
        output = location / "sample.json"
        env = dict(os.environ, SCODE_TEST_BIN=str(args.candidate.resolve()), SCODE_TEST_BACKEND="mock",
                   SCODE_MANAGED_MEASUREMENT=hosting, SCODE_GUI_EXPECT_LINKS="1",
                   SCODE_GUI_REPORT=str(output.resolve()), SCODE_TERMINAL_LOG_DIR=str(location.resolve()))
        print(f"Managed GUI {stage}/{number}/{side}: {hosting}", flush=True)
        with (location / "driver.log").open("w") as log:
            result = subprocess.run([str(args.driver.resolve()), "--ignored", "--exact",
                                     "browser_terminal_links_and_interaction", "--nocapture"],
                                    env=env, stdout=log, stderr=subprocess.STDOUT, timeout=180)
        assert result.returncode == 0, f"GUI failed: {location / 'driver.log'}"
        value = json.loads(output.read_text())
        smoke.validate_sample(value, policy["sampling"])
        assert value["hosting"] == hosting, "wrong hosting path"
        assert value["peers_before_launch"]["nexusd"], "no pre-launch daemon accounting"
        assert all("nexusd" in row["peers"] for row in value["resources"]), "daemon accounting missing"
        value["control_observation"] = control_observation(location, hosting)
        if hosting == "managed-observed":
            notifications = value["control_observation"]["notifications"]
            assert notifications.get("_scode/ask_user_question:control", 0) > 0, "observer missed native question"
            assert notifications.get("$/cancel_request:control", 0) > 0, "observer missed resolved native interaction"
        identity = {"browser": value["browser"], "xterm": value["xterm"], "environment": value["environment"]}
        if environment is None:
            environment = identity
        assert identity == environment, "browser or observation environment changed"
        verify_digest(digest(args.candidate), report["candidate_sha256"], "candidate")
        verify_digest(digest(args.driver), report["driver_sha256"], "driver")
        report["samples"].append({"stage": stage, "round": number, "side": side,
                                  "path": str(output.relative_to(args.output)), "data": value})
        save()
        return value

    try:
        for stage, key, collection in [("aa", "calibration", controls), ("ab", "comparison", comparisons)]:
            for number in range(policy["rounds"][key]):
                pair = {}
                for side in ["base", "candidate"] if number % 2 == 0 else ["candidate", "base"]:
                    pair[side] = sample(stage, number, side)
                collection["browser"].append((pair["base"], pair["candidate"]))
            metrics, failures = assess(controls, None if stage == "aa" else comparisons,
                                       policy, ["browser"], lambda _: set(policy["metrics"]))
            report["metrics"], report["failures"] = metrics, failures
            if failures:
                report["status"] = "noisy" if stage == "aa" else "failed"
                break
        if report["status"] == "running":
            observed = [{key: row[key] for key in ["stage", "round", "side"]} for row in report["samples"]]
            assert observed == paired_samples(policy["rounds"]), "missing/duplicate paired observations"
            report["status"] = "passed"
    except (AssertionError, OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired) as error:
        report.update(status="invalid", failures=[str(error)])
    finally:
        save()
    print("Managed GUI comparison: " + report["status"], *report.get("failures", []), sep="\n")
    return 0 if report["status"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
