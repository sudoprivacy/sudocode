"""Paired release measurements using the existing Rust fixture and terminal host."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import random
import statistics
import subprocess
import sys

CANCEL_PHASES = ("wait", "stream")


def metric_budget(policy, metric):
    """Both cancellation phases use the one existing cancellation budget."""
    key = "cancel_ms" if metric in {f"cancel_{phase}_ms" for phase in CANCEL_PHASES} else metric
    return policy["metrics"][key]


def quantile(values, fraction):
    return sorted(values)[max(0, math.ceil(len(values) * fraction) - 1)]


def digest(path):
    path = Path(path)
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"Measurement input must be a regular file, not a link: {path}")
    return hashlib.sha256(path.read_bytes()).hexdigest()


def verify_digest(actual, expected, label):
    """Refuse substituted build outputs before starting a native workload."""
    if expected is not None and actual != expected:
        raise ValueError(f"{label} differs from the validated build")


def control_observation(location, hosting):
    if hosting != "managed-observed":
        return None
    paths = list(location.glob("*/control-observation.json"))
    assert len(paths) == 1, "missing or ambiguous real ACP observer receipt"
    value = json.loads(paths[0].read_text())
    assert value["status"] == "passed", "ACP observer did not finish normally"
    assert value["notifications"].get("session/update:agent_message_chunk", 0) > 0, "ACP observed no actual output"
    return value


def comparison_rounds(policy, case):
    """Keep paired sampling explicit, including the full short RSS sentinel."""
    overrides = policy.get("case_rounds", {})
    assert isinstance(overrides, dict), "round overrides must be an object"
    assert set(overrides) <= policy["cases"].keys(), "round overrides name an unknown case"
    rounds = overrides.get(case, policy["rounds"])
    assert set(rounds) == {"calibration", "comparison"}, "missing/extra paired stages"
    minimum = {"calibration": 5, "comparison": 7} if case in {"short", "repeated"} else {"calibration": 3, "comparison": 3}
    assert all(type(rounds[key]) is int and rounds[key] >= minimum[key] for key in minimum), "insufficient paired rounds"
    return rounds


def expected_metrics(spec):
    assert spec["kind"] in ["prose", "markdown", "background", "foreground"], "unsupported workload kind"
    metrics = {"idle_cpu_ms", "cpu_ms", "rss_peak_mib", "rss_after_mib",
               "rss_growth_mib", "wire_kib", "resize_ms", "paste_ms"}
    phases = ["stream", "history"]
    if spec["kind"] not in ["background", "foreground"]:
        phases.append("wait")
        metrics.add("first_visible_ms")
        metrics.update(f"cancel_{phase}_ms" for phase in CANCEL_PHASES)
    metrics.update(f"input_{phase}_{percentile}_ms" for phase in phases
                   for percentile in ["p50", "p95"])
    return metrics


def judged_metrics(spec):
    """The visible metrics this scenario is judged on; the driver still measures all."""
    judged = set(spec["judge"])
    assert judged and judged <= expected_metrics(spec), "judge only metrics the workload measures"
    return judged


def paired_samples(rounds):
    """Describe every judged observation, retaining alternating binary order."""
    return [{"stage": stage, "round": number, "side": side}
            for stage, key in [("aa", "calibration"), ("ab", "comparison")]
            for number in range(rounds[key])
            for side in (["base", "candidate"] if number % 2 == 0 else ["candidate", "base"])]


def case_sampling(policy, case):
    """Resolve repeated interaction density; retain dense single-turn measurements."""
    overrides = policy.get("case_sampling", {})
    assert isinstance(overrides, dict) and set(overrides) <= {"repeated"}, "unsupported sampling override"
    for name, values in overrides.items():
        assert name in policy["cases"] and policy["cases"][name]["turns"] >= 30, "repeated sampling requires at least 30 turns"
        assert isinstance(values, dict) and set(values) in ({"input"}, {"input", "resize"}), "only repeated input/resize sampling may change"
        assert type(values["input"]) is int and values["input"] in {20, 60}, "repeated input sampling must be 20 or 60"
        if "resize" in values:
            assert type(values["resize"]) is int and values["resize"] in {2, 40}, "repeated resize sampling must be 2 or 40"
    return {**policy["sampling"], **overrides.get(case, {})}


def case_observations(policy, case):
    """Describe raw counts once for both the evaluator and its parent runner."""
    sampling, spec = case_sampling(policy, case), policy["cases"][case]
    tool = spec["kind"] in {"foreground", "background"}
    phases = ["stream", "history"] if tool else ["wait", "stream", "history"]
    return {"turns": spec["turns"],
            "input": {phase: sampling["input"] * spec["turns"] for phase in phases},
            "actions": {"resize": sampling["resize"] * spec["turns"], "paste": spec["turns"],
                        **{f"cancel_{phase}": 0 if tool else sampling["cancel"] for phase in CANCEL_PHASES}}}


def observation_counts(sample):
    """Count actual arrays, refusing malformed records rather than trusting summaries."""
    def count(values):
        if not isinstance(values, list):
            raise ValueError("Rendering observations must be arrays")
        return len(values)

    return {"turns": count(sample["turns"]),
            "input": {phase: count(values) for phase, values in sample["input_samples_ms"].items()},
            "actions": {action: count(values) for action, values in sample["action_samples_ms"].items()}}


def policy_plan(policy, profile):
    """Validate and describe the same workload before building or executing it."""
    assert policy["version"] == 1
    assert policy["sampling"]["input"] == 60 and policy["sampling"]["resize"] >= 40
    assert policy["sampling"]["resize"] % 2 == 0 and policy["sampling"]["cancel"] >= 20
    assert policy["cancel_phases"] == list(CANCEL_PHASES), "both cancellation phases are required"
    cases = policy["profiles"][profile]
    assert cases and len(cases) == len(set(cases)), "empty/duplicate matrix"
    rounds = {case: comparison_rounds(policy, case) for case in cases}
    sampling = {case: case_sampling(policy, case) for case in cases}
    metrics = {case: sorted(judged_metrics(policy["cases"][case])) for case in cases}
    assert all(metric_budget(policy, name) for names in metrics.values() for name in names)
    pairs = {case: paired_samples(value) for case, value in rounds.items()}
    samples = {case: len(value) for case, value in pairs.items()}
    return {"version": 1, "profile": profile, "cases": cases, "rounds": rounds,
            "metrics": metrics, "pairs": pairs, "sampling": sampling, "cancel_phases": list(CANCEL_PHASES),
            "observations": {case: case_observations(policy, case) for case in cases}, "unjudged_warmups": 0,
            "samples": samples, "total_samples": sum(samples.values())}


def validate(sample, case, policy):
    expected = case_observations(policy, case)
    assert sample["version"] == 1 and sample["status"] == "complete", "incomplete workload"
    assert sample["case"] == case and sample["spec"] == policy["cases"][case], "changed workload"
    observed = observation_counts(sample)
    assert observed["turns"] == expected["turns"], "missing turns"
    assert sample["contracts"] == policy["contracts"], f"render contract failed: {sample['contracts']}"
    assert set(sample["metrics"]) == expected_metrics(sample["spec"]), "missing/extra measurements"
    for metric, value in sample["metrics"].items():
        assert isinstance(value, (int, float)) and math.isfinite(value) and value >= 0, metric
        assert metric_budget(policy, metric), f"unbudgeted measurement {metric}"
    assert observed["input"] == expected["input"], "missing input observations"
    for phase in expected["input"]:
        values = sample["input_samples_ms"][phase]
        assert all(math.isfinite(value) and value >= 0 for value in values), "invalid input observations"
    actions = sample["action_samples_ms"]
    assert observed["actions"] == expected["actions"], "missing action observations"
    assert all(math.isfinite(value) and value >= 0 for values in actions.values() for value in values)
    for phase in CANCEL_PHASES:
        values = actions[f"cancel_{phase}"]
        if values:
            assert sample["metrics"][f"cancel_{phase}_ms"] == quantile(values, 0.95), "cancel summary differs from observations"


def confidence_lower(differences):
    # Paired bootstrap; a fixed seed makes evaluation of a saved report repeatable.
    rng = random.Random(20261007)
    return quantile([statistics.median(rng.choices(differences, k=len(differences)))
                     for _ in range(4000)], 0.05)


def assess(controls, comparisons, policy, cases, metrics_for_case=expected_metrics):
    rows, failures = [], []
    for case in cases:
        for metric in sorted(metrics_for_case(policy["cases"][case])):
            budget = metric_budget(policy, metric)
            calibration = [(left["metrics"][metric], right["metrics"][metric])
                           for left, right in controls[case]]
            deviations = [abs(right - left) for left, right in calibration]
            noise = statistics.median(deviations)
            noise_p90 = quantile(deviations, 0.9)
            control = statistics.median([value for pair in calibration for value in pair])
            noise_limit = max(budget["absolute"], budget["relative"] * control)
            row = {"case": case, "metric": metric, "noise": noise, "noise_p90": noise_p90,
                   "noise_limit": noise_limit}
            # Both calibration and comparison estimate a median across runs.
            # Keep isolated control outliers in the report; they must not turn
            # a stable median into a rejected measurement. Persistent variation
            # still fails calibration, and fixed budgets remain enforced.
            if noise > noise_limit:
                row["result"] = "noisy"
                failures.append(f"{case}/{metric}: A/A median/P90 noise {noise:.3f}/{noise_p90:.3f}; "
                                f"median limit {noise_limit:.3f}")
            elif comparisons is None:
                row["result"] = "calibrated"
            else:
                pairs = comparisons[case]
                baseline = statistics.median([left["metrics"][metric] for left, _ in pairs])
                candidate = statistics.median([right["metrics"][metric] for _, right in pairs])
                differences = [right["metrics"][metric] - left["metrics"][metric] for left, right in pairs]
                threshold = max(budget["absolute"], budget["relative"] * baseline)
                lower = confidence_lower(differences)
                row.update(baseline=baseline, candidate=candidate,
                           difference=statistics.median(differences), lower_95=lower,
                           threshold=threshold, limit=budget["limit"], result="pass")
                if candidate > budget["limit"]:
                    row["result"] = "over_budget"
                    failures.append(f"{case}/{metric}: {candidate:.3f} > fixed budget {budget['limit']}")
                elif lower > threshold:
                    row["result"] = "regressed"
                    failures.append(f"{case}/{metric}: paired increase {lower:.3f} > {threshold:.3f}")
            rows.append(row)
    return rows, failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", type=Path, help="compiled pty_render_performance test")
    parser.add_argument("--base", type=Path)
    parser.add_argument("--candidate", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--describe-policy", action="store_true",
                        help="validate and print the matrix without starting a workload")
    parser.add_argument("--policy", type=Path, default=Path(__file__).with_name("performance-policy.json"))
    parser.add_argument("--profile", choices=["core", "stress"], default="core")
    parser.add_argument("--preview", choices=["0", "1"], default="0")
    parser.add_argument("--compare-hosting", action="store_true",
                        help="additional same-binary direct/managed comparison; requires an isolated authenticated daemon")
    parser.add_argument("--observe-control", action="store_true",
                        help="initialize a real ACP frontend during the managed comparison")
    args = parser.parse_args()
    if args.observe_control and not args.compare_hosting:
        parser.error("--observe-control requires --compare-hosting")
    managed_hosting = "managed-observed" if args.observe_control else "managed"
    if "SCODE_MANAGED_MEASUREMENT" in os.environ:
        parser.error("select --compare-hosting explicitly; inherited hosting overrides cannot alter a baseline run")
    policy = json.loads(args.policy.read_text())
    plan = {**policy_plan(policy, args.profile), "policy_sha256": digest(args.policy)}
    if args.describe_policy:
        print(json.dumps(plan))
        return 0
    if not all([args.driver, args.base, args.candidate, args.output]):
        parser.error("measurement requires --driver, --base, --candidate and --output")
    if args.compare_hosting:
        if digest(args.base) != digest(args.candidate):
            parser.error("hosting comparison requires the same executable on both sides")
        for name in ["NEXUS_A2A_TEST_ENDPOINT", "NEXUS_A2A_TEST_CERT_DIR", "NEXUS_A2A_DAEMON_PID"]:
            if not os.environ.get(name):
                parser.error(f"hosting comparison requires {name}")
    cases, rounds_by_case = plan["cases"], plan["rounds"]
    print("Rendering paired rounds, with no extra unjudged workloads: " + json.dumps(rounds_by_case), flush=True)
    print("RENDERING_SAMPLING=" + json.dumps(plan["sampling"]) +
          "; repeated uses 600 observations per input phase across 30 turns when input=20. "
          "Resize=2 keeps one narrow/wide pair per turn, reducing repeated resize/leak stress; "
          "single-turn cases retain input=60/resize=40. Each cancel phase retains 20 observations; "
          "pre-response and visible-response cancellation are judged separately with the same budget. "
          "Paired processes, turns and budgets are unchanged.", flush=True)
    print("RENDERING_OBSERVATIONS=" + json.dumps(plan["observations"]), flush=True)
    if args.output.exists() and any(args.output.iterdir()):
        parser.error("output directory is not empty; choose a fresh path to preserve earlier evidence")
    args.output.mkdir(parents=True, exist_ok=True)
    report = {"version": 1, "profile": args.profile, "preview": args.preview,
              "comparison": f"direct/{managed_hosting}" if args.compare_hosting else "fixed-baseline/candidate",
              "policy_sha256": digest(args.policy), "policy": policy,
              "base_sha256": digest(args.base), "candidate_sha256": digest(args.candidate),
              "driver_sha256": digest(args.driver), "expected_driver_sha256": os.environ.get("SCODE_EXPECTED_DRIVER_SHA256"),
              "samples": [], "sampling": plan["sampling"], "observations": plan["observations"],
              "status": "running", "unjudged_warmups": 0}
    report["harness_sha256"] = {name: digest(Path(__file__).with_name(name))
                                for name in ["benchmark.py", "host.cjs", "run.cjs", "performance.cjs", "resources.cjs"]}
    controls, comparisons = {case: [] for case in cases}, {case: [] for case in cases}
    metadata = None

    def save():
        (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")

    def sample(binary, case, stage, round_number, side):
        nonlocal metadata
        label = f"{stage}-{round_number:02d}-{case}-{side}"
        location = args.output / label
        location.mkdir()
        output = location / "sample.json"
        # Existing drivers consume one global sampling object. Materialize the
        # resolved workload for this process; keep the original judged policy
        # and its hash in the parent report. Older policies resolve unchanged.
        workload_policy = location / "workload-policy.json"
        workload_policy.write_text(json.dumps({**policy, "sampling": case_sampling(policy, case)}) + "\n")
        workload_digest = digest(workload_policy)
        env = dict(os.environ, SCODE_TEST_BACKEND="mock", SCODE_TEST_BIN=str(binary.resolve()),
                   SUDOCODE_EXPERIMENT_PROSE_PREVIEW=args.preview, SCODE_RENDER_CASE=case,
                   SCODE_RENDER_POLICY=str(workload_policy.resolve()), SCODE_RENDER_REPORT=str(output.resolve()),
                   SCODE_TERMINAL_LOG_DIR=str(location.resolve()))
        if args.compare_hosting:
            env["SCODE_MANAGED_MEASUREMENT"] = managed_hosting if stage == "ab" and side == "candidate" else "direct"
        print(label, flush=True)
        with (location / "driver.log").open("w") as log:
            result = subprocess.run([str(args.driver.resolve()), "--ignored", "--exact",
                                     "render_performance_workload", "--nocapture"],
                                    env=env, stdout=log, stderr=subprocess.STDOUT,
                                    timeout=120 + 15 * policy["cases"][case]["turns"])
        assert result.returncode == 0, f"{label}: workload failed; see {location / 'driver.log'}"
        verify_digest(digest(workload_policy), workload_digest, "workload policy")
        value = json.loads(output.read_text())
        validate(value, case, policy)
        if args.compare_hosting:
            assert value["hosting"] == env["SCODE_MANAGED_MEASUREMENT"], "incorrect hosting path measured"
            assert value["resource_scope"] == "tree", "launcher descendants were not measured"
            assert all("nexusd" in row["peers"] for row in value["process_samples"]), "daemon accounting missing"
            value["control_observation"] = control_observation(location, value["hosting"])
        assert value["preview"] == args.preview, "experiment state changed"
        if metadata is None:
            metadata = value["metadata"]
        assert metadata == value["metadata"], "terminal observer/platform changed"
        report["samples"].append({"stage": stage, "round": round_number, "side": side,
                                  "workload_policy_sha256": workload_digest,
                                  "path": str(output.relative_to(args.output)), "data": value})
        save()
        return value

    try:
        verify_digest(report["driver_sha256"], report["expected_driver_sha256"], "driver")
        # Every observation starts a fresh driver/Node/SUT. Begin with the
        # existing calibration pairs instead of repeating full unjudged runs.
        for stage, key, collection in [
            ("aa", "calibration", controls),
            ("ab", "comparison", comparisons),
        ]:
            for number in range(max(rounds[key] for rounds in rounds_by_case.values())):
                # Reverse both binary and scenario order to reduce thermal/time drift.
                for case in cases if number % 2 == 0 else list(reversed(cases)):
                    if number >= rounds_by_case[case][key]:
                        continue
                    pair = {}
                    for side in ["base", "candidate"] if number % 2 == 0 else ["candidate", "base"]:
                        binary = args.base if stage == "aa" or side == "base" else args.candidate
                        pair[side] = sample(binary, case, stage, number, side)
                    collection[case].append((pair["base"], pair["candidate"]))
            if stage == "aa":
                report["calibration"], noise_failures = assess(controls, None, policy, cases, judged_metrics)
                if noise_failures:
                    report.update(status="noisy", failures=noise_failures, metrics=report["calibration"])
                    break
        if report["status"] == "running":
            for case in cases:
                observed = [{key: row[key] for key in ["stage", "round", "side"]}
                            for row in report["samples"] if row["data"]["case"] == case]
                assert observed == plan["pairs"][case], "missing/duplicate/unjudged paired observations"
            report["metrics"], report["failures"] = assess(controls, comparisons, policy, cases, judged_metrics)
            report["status"] = "failed" if report["failures"] else "passed"
    except (AssertionError, OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired) as error:
        report["status"] = "invalid"
        report["failures"] = [str(error)]
    finally:
        save()
    lines = ["## Rendering performance", "", f"Result: **{report['status']}**", "",
             f"Profile: `{args.profile}` · preview: `{args.preview}`", ""]
    for failure in report.get("failures", []):
        lines.append(f"- {failure}")
    if report.get("metrics"):
        lines.extend(["", "| Case | Metric | Baseline | Candidate | Result |",
                      "| --- | --- | ---: | ---: | --- |"])
        for row in report["metrics"]:
            baseline = f"{row['baseline']:.2f}" if "baseline" in row else "—"
            candidate = f"{row['candidate']:.2f}" if "candidate" in row else "—"
            lines.append(f"| {row['case']} | {row['metric']} | {baseline} | {candidate} | {row['result']} |")
    summary = "\n".join(lines) + "\n"
    (args.output / "summary.md").write_text(summary)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as stream:
            stream.write(summary)
    print(summary)
    return 0 if report["status"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
