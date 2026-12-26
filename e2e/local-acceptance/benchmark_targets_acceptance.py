"""Run the rendering matrix and browser smoke builders with real Cargo and native drivers.

Tiny fixture executables exercise compilation, feature unification and binary
identity. This infrastructure acceptance does not claim product browser coverage.
"""

import argparse
from contextlib import contextmanager
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys


SOURCE = Path(__file__).resolve().parents[2]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def standalone_layout(command):
    """Inspect the real Cargo package, not only this fixture's tiny workspace."""
    log = command("cargo", "metadata", "--no-deps", "--locked", "--format-version=1",
                  "--manifest-path", str(SOURCE / "rust/Cargo.toml"), cwd=SOURCE)
    metadata = json.loads(log.read_text())
    package = next(row for row in metadata["packages"] if row["name"] == "scode-benchmark-drivers")
    expected = {f"benchmark_{name}": SOURCE / f"rust/crates/rusty-sudocode-cli/tests/pty_{name}.rs"
                for name in ["render_performance", "hyperlinks", "prompt_viewport"]}
    expected["release_stream_capture"] = SOURCE / "rust/crates/rusty-sudocode-cli/tests/pty_model_stream_close.rs"
    assert {row["name"] for row in package["targets"]} == set(expected), "The driver package gained an extra target"
    for row in package["targets"]:
        assert row["kind"] == ["test"] and not row["test"], "Benchmark drivers must be opt-in tests only"
        assert Path(row["src_path"]).resolve() == expected[row["name"]].resolve(), "Driver sources diverged"
        assert not any(other["name"] == row["name"] for other_package in metadata["packages"]
                       if other_package["id"] != package["id"] for other in other_package["targets"]), "Driver names collide"
    return {"package": package["name"], "targets": sorted(expected), "normal_acceptance_disabled": True}


def cache_migration(output, checks, command):
    """Preserve a real Cargo build across migration, then reject stale code."""
    output.mkdir()
    state, legacy = output / "state", output / "legacy"
    source = state / "leased-benchmarks-v1/rendering/candidate"
    target = state / "leased-benchmarks-v1/target/rendering/candidate"
    source.mkdir(parents=True)
    (state / "cargo").mkdir()
    (state / "cargo/config.toml").write_text("# private dependency-cache sentinel\n")
    (state / "unrelated.txt").write_text("Do not migrate obsolete cache directories or unrelated files\n")
    (source / "Cargo.toml").write_text('[package]\nname="cache-migration"\nversion="0.0.0"\nedition="2021"\n'
                                      '[[bin]]\nname="cache-migration"\npath="main.rs"\n')
    (source / "main.rs").write_text('fn main() { println!("candidate-A"); }\n')
    command("cargo", "generate-lockfile", "--manifest-path", str(source / "Cargo.toml"))

    def build():
        return command("cargo", "build", "--locked", "--manifest-path", str(source / "Cargo.toml"),
                       "--target-dir", str(target), "--message-format=json-render-diagnostics")

    build()
    binary = target / "debug/cache-migration"
    before = (binary.stat().st_mtime_ns, hashlib.sha256(binary.read_bytes()).hexdigest())
    state.rename(legacy)
    state.mkdir()
    checks.migrate_benchmark_cache(legacy, state)
    assert before == (binary.stat().st_mtime_ns, hashlib.sha256(binary.read_bytes()).hexdigest())
    assert (state / "cargo/config.toml").read_bytes() == (legacy / "cargo/config.toml").read_bytes()
    assert not (state / "unrelated.txt").exists()
    log = build()
    rows = [json.loads(line) for line in log.read_text().splitlines() if line.startswith("{")]
    artifacts = [row for row in rows if row.get("reason") == "compiler-artifact"]
    assert artifacts and all(row["fresh"] for row in artifacts), "Migrated Cargo graph went cold"
    assert before == (binary.stat().st_mtime_ns, hashlib.sha256(binary.read_bytes()).hexdigest())
    # A completed migration never overwrites an active Linux checkout from an
    # older workline still using the read-only legacy cache.
    (legacy / "leased-benchmarks-v1/rendering/candidate/main.rs").write_text('compile_error!("obsolete legacy source");\n')
    marker = state / ".host-cache-migration-v1.json"
    receipt = marker.read_bytes()
    checks.migrate_benchmark_cache(legacy, state)
    assert marker.read_bytes() == receipt
    changed = output / "changed-source.rs"
    changed.write_text('fn main() { println!("candidate-B"); }\n')
    checks.copy_checkout_file(changed, source / "main.rs")
    log = build()
    changed_artifacts = [json.loads(line) for line in log.read_text().splitlines() if line.startswith("{")]
    changed_artifacts = [row for row in changed_artifacts if row.get("reason") == "compiler-artifact"]
    assert changed_artifacts and all(not row["fresh"] for row in changed_artifacts), "Changed source was falsely Cargo-fresh"
    assert subprocess.check_output([str(binary)]).decode().strip() == "candidate-B"
    assert subprocess.check_output([str(legacy / "leased-benchmarks-v1/target/rendering/candidate/debug/cache-migration")]).decode().strip() == "candidate-A"
    # A partially copied destination has no completion receipt. Re-entering
    # repairs it from the same legacy bytes; unrelated files remain untouched.
    marker.unlink()
    (legacy / "leased-benchmarks-v1/rendering/candidate/main.rs").write_bytes(changed.read_bytes())
    binary.unlink()
    (source / "main.rs").write_text('compile_error!("partial copy must be repaired");\n')
    checks.migrate_benchmark_cache(legacy, state)
    assert json.loads(marker.read_text())["status"] == "complete"
    assert subprocess.check_output([str(binary)]).decode().strip() == "candidate-A"
    build()
    assert subprocess.check_output([str(binary)]).decode().strip() == "candidate-B"
    unsafe = output / "unsafe-state"
    unsafe.mkdir()
    (unsafe / "cargo").symlink_to(output / "must-not-write", target_is_directory=True)
    try:
        checks.migrate_benchmark_cache(legacy, unsafe)
        raise AssertionError("An escaped cache root was copied")
    except RuntimeError as error:
        assert "Unexpected benchmark cache root" in str(error)
    assert not (output / "must-not-write").exists() and not (unsafe / marker.name).exists()
    marker.write_text('{"version":1,"status":"incomplete"}\n')
    try:
        checks.migrate_benchmark_cache(legacy, state)
        raise AssertionError("An incomplete migration receipt was accepted")
    except RuntimeError as error:
        assert "Invalid benchmark cache migration receipt" in str(error)
    return {"migrated_graph_fresh": True, "binary_hash_and_mtime_preserved": True,
            "changed_source_recompiled": True, "legacy_binary_unchanged": True,
            "partial_copy_recovered": True, "escaped_root_and_invalid_marker_refused": True}


def rendering_matrix(output, checks, command):
    """Drive the paired evaluator and declared schedule with real native processes."""
    output.mkdir()
    fixture = output / "fixture"
    fixture.mkdir()
    (fixture / "Cargo.toml").write_text('[package]\nname="render-matrix-fixture"\nversion="0.0.0"\nedition="2021"\n'
        '[[bin]]\nname="release-marker"\npath="main.rs"\n[[test]]\nname="render-driver"\npath="driver.rs"\n')
    (fixture / "main.rs").write_text('fn main() { println!("{}", std::env::current_exe().unwrap().file_stem().unwrap().to_str().unwrap()); }\n')
    (fixture / "driver.rs").write_text(r'''#[test]
#[ignore]
fn render_performance_workload() {
    use std::{env, fs, io::Write, path::Path, process::Command};
    let root = env::var("SCODE_ACCEPTANCE_RENDER_FIXTURE").unwrap();
    let root = Path::new(&root);
    let binary = env::var("SCODE_TEST_BIN").unwrap();
    let child = Command::new(&binary).output().unwrap();
    assert!(child.status.success());
    let side = String::from_utf8(child.stdout).unwrap();
    let side = side.trim();
    assert!(side == "base" || side == "candidate");
    let case = env::var("SCODE_RENDER_CASE").unwrap();
    let report = env::var("SCODE_RENDER_REPORT").unwrap();
    let label = Path::new(&report).parent().unwrap().file_name().unwrap().to_str().unwrap();
    let mut events = fs::OpenOptions::new().create(true).append(true).open(root.join("events.txt")).unwrap();
    writeln!(events, "{case} {label} {side}").unwrap();
    let mode = env::var("SCODE_ACCEPTANCE_RENDER_MODE").unwrap();
    assert!(!(mode == "invalid" && case == "heavy"), "intentional native driver failure");
    let selected = if mode == "metadata" && case == "heavy" { "metadata" }
        else if mode == "incomplete" && case == "heavy" { "incomplete" }
        else if mode.starts_with("cancel-") && side == "candidate" && case == "heavy" { mode.as_str() }
        else if mode == "short-rss" && side == "candidate" && case == "short" { "regressed" }
        else if mode == "regressed" && side == "candidate" && ["long", "heavy"].contains(&case.as_str()) { "regressed" }
        else { "base" };
    let bytes = fs::read(root.join(format!("{case}-{selected}.json"))).unwrap();
    fs::write(report, bytes).unwrap();
}
''')
    command("cargo", "generate-lockfile", "--manifest-path", str(fixture / "Cargo.toml"))
    command("cargo", "build", "--locked", "--manifest-path", str(fixture / "Cargo.toml"))
    log = command("cargo", "test", "--locked", "--manifest-path", str(fixture / "Cargo.toml"),
                  "--test", "render-driver", "--no-run", "--message-format=json-render-diagnostics")
    records = [json.loads(line) for line in log.read_text().splitlines() if line.startswith("{")]
    drivers = [row["executable"] for row in records if row.get("reason") == "compiler-artifact"
               and row.get("target", {}).get("name") == "render-driver" and row.get("executable")]
    assert len(drivers) == 1
    for side in ["base", "candidate"]:
        shutil.copy2(fixture / "target/debug/release-marker", fixture / side)
    terminal = SOURCE / "e2e/terminal-resize"
    shared = load("paired_rendering_evaluator", terminal / "benchmark.py")
    policy = json.loads((terminal / "performance-policy.json").read_text())
    cases = policy["profiles"]["core"]
    assert cases == ["short", "heavy"]
    assert {key: value for key, value in policy["cases"]["heavy"].items() if key != "judge"} == {
        "kind": "markdown", "bytes": 12288, "turns": 1}
    legacy_specs = {"long": {"kind": "prose", "bytes": 8192, "turns": 1},
                    "cap": {"kind": "prose", "bytes": 12288, "turns": 1},
                    "markdown": {"kind": "markdown", "bytes": 2300, "turns": 1}}
    # The six-scenario control judged every measured metric.
    for spec in legacy_specs.values():
        spec["judge"] = sorted(shared.expected_metrics(spec))
    plan = {**shared.policy_plan(policy, "core"), "policy_sha256": shared.digest(terminal / "performance-policy.json")}
    assert plan["total_samples"] == 36 and plan["unjudged_warmups"] == 0
    assert {"rss_peak_mib", "rss_after_mib"}.issubset(policy["cases"]["short"]["judge"])
    assert plan["metrics"] == {case: sorted(shared.judged_metrics(policy["cases"][case])) for case in cases}
    assert {"cpu_ms", "rss_peak_mib"} <= set(plan["metrics"]["heavy"]), "CPU and memory are judged on the heavy stream"
    for case, spec in {**policy["cases"], **legacy_specs}.items():
        sampling = shared.case_sampling(policy, case)
        phases = ["stream", "history"] if spec["kind"] in {"foreground", "background"} else ["wait", "stream", "history"]
        value = {"version": 1, "status": "complete", "case": case, "spec": spec, "preview": "0",
                 "contracts": policy["contracts"], "turns": [{}] * spec["turns"],
                 "metrics": {name: 1 for name in shared.expected_metrics(spec)},
                 "input_samples_ms": {phase: [1] * (sampling["input"] * spec["turns"]) for phase in phases},
                 "action_samples_ms": {"resize": [1] * (sampling["resize"] * spec["turns"]),
                     "paste": [1] * spec["turns"],
                     **{f"cancel_{phase}": [1] * (sampling["cancel"] if "wait" in phases else 0)
                        for phase in shared.CANCEL_PHASES}},
                 "metadata": {"observer": "native-fixture-process"}}
        value["metrics"]["rss_peak_mib"] = 10
        (fixture / f"{case}-base.json").write_text(json.dumps(value))
        value["metrics"]["rss_peak_mib"] = 20
        (fixture / f"{case}-regressed.json").write_text(json.dumps(value))
        value["metrics"]["rss_peak_mib"] = 10
        value["metadata"] = {"observer": "different-native-fixture-process"}
        (fixture / f"{case}-metadata.json").write_text(json.dumps(value))
        value["metadata"] = {"observer": "native-fixture-process"}
        del value["metrics"]["cpu_ms"]
        (fixture / f"{case}-incomplete.json").write_text(json.dumps(value))
    arguments = [sys.executable, str(terminal / "benchmark.py"), "--driver", drivers[0],
                 "--base", str(fixture / "base"), "--candidate", str(fixture / "candidate")]
    results = {}
    for mode in ["pass", "regressed", "short-rss", "incomplete", "missing-sample", "extra-sample", "mispaired-sample", "sampling-mismatch", "raw-observations-mismatch", "invalid", "metadata", "command"]:
        events = fixture / "events.txt"
        events.unlink(missing_ok=True)
        destination = output / mode

        def measured(*args):
            if mode == "command":
                return command(sys.executable, "-c", "raise SystemExit(23)")
            log = command(*args, extra={"SCODE_ACCEPTANCE_RENDER_FIXTURE": str(fixture),
                                       "SCODE_ACCEPTANCE_RENDER_MODE": mode})
            if mode in {"missing-sample", "extra-sample", "mispaired-sample", "sampling-mismatch", "raw-observations-mismatch"}:
                child_path = Path(args[args.index("--output") + 1]) / "report.json"
                child = json.loads(child_path.read_text())
                if child["policy"]["profiles"]["core"] == ["heavy"]:
                    if mode == "missing-sample":
                        child["samples"].pop()
                    elif mode == "extra-sample":
                        child["samples"].append(dict(child["samples"][0]))
                    elif mode == "mispaired-sample":
                        child["samples"][0]["side"] = child["samples"][1]["side"]
                    elif mode == "raw-observations-mismatch":
                        child["samples"][0]["data"]["input_samples_ms"]["stream"].pop()
                    else:
                        child["sampling"]["heavy"]["input"] -= 1
                    child_path.write_text(json.dumps(child))
            return log

        failed = False
        try:
            checks.rendering_cases(terminal, arguments, destination, measured, plan)
        except RuntimeError:
            failed = True
        report = json.loads((destination / "report.json").read_text())
        trace = events.read_text().splitlines() if events.exists() else []
        expected_cases = cases if mode == "pass" else [] if mode == "command" else ["short"] if mode == "short-rss" else cases[:2]
        assert {line.split()[0] for line in trace} == set(expected_cases), "An unadmitted scenario ran"
        assert report["policy"] == policy and report["policy_sha256"] == shared.digest(terminal / "performance-policy.json")
        assert all((destination / row["path"]).is_file() for row in report["samples"])
        assert report["status"] == {"pass": "passed", "regressed": "failed", "short-rss": "failed"}.get(mode, "invalid")
        assert failed == (mode != "pass"), "A failing matrix returned success"
        complete = cases if mode == "pass" else [] if mode in {"command", "short-rss"} else ["short"]
        assert report["completed_cases"] == complete and report["remaining_cases"] == [case for case in cases if case not in complete]
        if mode in {"pass", "regressed", "short-rss"}:
            # Replay the unmodified evaluator on exactly the combined observations.
            # It must reach the same verdict/rows as each complete scenario did.
            controls, comparisons = {case: [] for case in expected_cases}, {case: [] for case in expected_cases}
            for case in expected_cases:
                samples = [row for row in report["samples"] if row["data"]["case"] == case]
                assert len(samples) == (24 if case == "short" else 12)
                assert all(row["stage"] in {"aa", "ab"} for row in samples)
                for stage, count, collection in [("aa", 5 if case == "short" else 3, controls),
                                                  ("ab", 7 if case == "short" else 3, comparisons)]:
                    for number in range(count):
                        pair = {row["side"]: row["data"] for row in samples if row["stage"] == stage and row["round"] == number}
                        assert set(pair) == {"base", "candidate"}
                        collection[case].append((pair["base"], pair["candidate"]))
            rows, failures = shared.assess(controls, comparisons, policy, expected_cases, shared.judged_metrics)
            assert report["metrics"] == rows and report["failures"] == failures
            assert len(trace) == sum(24 if case == "short" else 12 for case in expected_cases)
            if mode in {"regressed", "short-rss"}:
                assert any("paired increase" in failure for failure in failures), "Relative RSS regression was lost"
        elif mode == "invalid":
            assert len(trace) == 25, "Invalid second scenario did not stop immediately"
        elif mode == "metadata":
            assert len(trace) == 36 and "observer/platform changed" in report["failures"][0]
        elif mode in {"missing-sample", "extra-sample"}:
            assert len(trace) == 36 and "judged observations and no extra warm-ups" in report["failures"][0]
        elif mode == "mispaired-sample":
            assert len(trace) == 36 and "paired sample inventory differs" in report["failures"][0]
        elif mode == "sampling-mismatch":
            assert len(trace) == 36 and "different resolved sampling" in report["failures"][0]
        elif mode == "raw-observations-mismatch":
            assert len(trace) == 36 and "missing or extra raw observations" in report["failures"][0]
        elif mode == "incomplete":
            assert len(trace) == 25 and "missing/extra measurements" in report["failures"][0]
        else:
            assert not trace and "no completed scenario report" in report["failures"][0]
        results[mode] = {"status": report["status"], "native_invocations": len(trace),
                         "completed_cases": report["completed_cases"], "failures": report.get("failures", [])}
    # Real native driver calls must refuse either phase's regression even if
    # the other stays fast, and must not trust a substituted summary or count.
    cancel_policy = output / "cancel-policy.json"
    cancel_policy.write_text(json.dumps({**policy, "profiles": {"core": ["heavy"]}}))
    cancel_results = {}
    for mode in ["cancel-wait-regression", "cancel-stream-regression", "cancel-missing", "cancel-summary"]:
        value = json.loads((fixture / "heavy-base.json").read_text())
        phase = "stream" if mode == "cancel-stream-regression" else "wait"
        if mode.endswith("regression"):
            value["action_samples_ms"][f"cancel_{phase}"] = [60] * policy["sampling"]["cancel"]
            value["metrics"][f"cancel_{phase}_ms"] = 60
        elif mode == "cancel-missing":
            value["action_samples_ms"]["cancel_wait"].pop()
        else:
            value["metrics"]["cancel_wait_ms"] = 0
        (fixture / f"heavy-{mode}.json").write_text(json.dumps(value))
        destination = output / mode
        try:
            command(*arguments, "--policy", str(cancel_policy), "--output", str(destination),
                    extra={"SCODE_ACCEPTANCE_RENDER_FIXTURE": str(fixture), "SCODE_ACCEPTANCE_RENDER_MODE": mode})
        except RuntimeError:
            pass
        else:
            raise AssertionError(f"Cancellation enforcement accepted {mode}")
        report = json.loads((destination / "report.json").read_text())
        expected = (f"heavy/cancel_{phase}_ms: paired increase" if mode.endswith("regression") else
                    "missing action observations" if mode == "cancel-missing" else "cancel summary differs from observations")
        assert any(expected in failure for failure in report["failures"]), report
        cancel_results[mode] = {"status": report["status"], "failures": report["failures"]}
    for phases in [["wait"], ["stream"], ["wait", "wait"], []]:
        cancel_policy.write_text(json.dumps({**policy, "cancel_phases": phases}))
        try:
            command(sys.executable, str(terminal / "benchmark.py"), "--describe-policy", "--policy", str(cancel_policy))
        except RuntimeError:
            continue
        raise AssertionError(f"Cancellation phase omission accepted: {phases}")
    results["cancellation_phases"] = cancel_results
    # The public evaluator launches the real compiled driver for every pair.
    # These constant fixture reports test enforcement, not terminal performance.
    repeated_policy = {**policy, "profiles": {**policy["profiles"], "stress": ["repeated"]}}
    repeated_path = output / "repeated-policy.json"
    repeated_path.write_text(json.dumps(repeated_policy))
    repeated_source = fixture / "repeated-base.json"
    original_repeated = repeated_source.read_text()
    sampling_results = {}
    for mode in ["pass", "missing-input", "missing-resize", "missing-turn", "input-only", "legacy"]:
        value = json.loads(original_repeated)
        selected_policy = dict(repeated_policy)
        if mode == "legacy":
            selected_policy.pop("case_sampling", None)
            value["input_samples_ms"] = {phase: values * 3 for phase, values in value["input_samples_ms"].items()}
            value["action_samples_ms"]["resize"] *= 20
        elif mode == "input-only":
            selected_policy["case_sampling"] = {"repeated": {"input": 20}}
            value["action_samples_ms"]["resize"] *= 20
        elif mode == "missing-input":
            value["input_samples_ms"]["history"].pop()
        elif mode == "missing-resize":
            value["action_samples_ms"]["resize"].pop()
        elif mode == "missing-turn":
            value["turns"].pop()
        repeated_source.write_text(json.dumps(value))
        repeated_path.write_text(json.dumps(selected_policy))
        destination = output / ("sampling-" + mode)
        failed = False
        try:
            command(*arguments, "--profile", "stress", "--policy", str(repeated_path), "--output", str(destination),
                    extra={"SCODE_ACCEPTANCE_RENDER_FIXTURE": str(fixture), "SCODE_ACCEPTANCE_RENDER_MODE": "pass"})
        except RuntimeError:
            failed = True
        report = json.loads((destination / "report.json").read_text())
        passing = mode in {"pass", "input-only", "legacy"}
        assert failed != passing and report["status"] == ("passed" if passing else "invalid"), report
        if passing:
            assert len(report["samples"]) == 24
            assert report["sampling"]["repeated"] == {"input": 60 if mode == "legacy" else 20,
                "resize": 40 if mode in {"input-only", "legacy"} else 2, "cancel": 20}
            assert report["observations"]["repeated"] == shared.case_observations(selected_policy, "repeated")
            for sample in report["samples"]:
                assert shared.observation_counts(sample["data"]) == report["observations"]["repeated"]
                workload = destination / sample["path"]
                workload = workload.parent / "workload-policy.json"
                assert shared.digest(workload) == sample["workload_policy_sha256"]
                applied = json.loads(workload.read_text())
                assert applied["sampling"] == report["sampling"]["repeated"]
                assert applied["cases"] == policy["cases"] and applied["metrics"] == policy["metrics"]
        sampling_results[mode] = {"status": report["status"], "samples": len(report["samples"])}
    repeated_source.write_text(original_repeated)
    # Invalid reductions refuse before any driver executes, including when the
    # requested profile is core and the invalid override names a stress case.
    invalid_sampling = [{"short": {"input": 20}}, {"repeated": {"input": 19}},
                        {"repeated": {"input": True}}, {"repeated": {"resize": 20}},
                        {"repeated": {"input": 20, "cancel": 1}},
                        *[{"repeated": {"input": 20, "resize": value}} for value in [1, 3, 20, True]]]
    for index, override in enumerate(invalid_sampling):
        repeated_path.write_text(json.dumps({**policy, "case_sampling": override}))
        try:
            command(sys.executable, str(terminal / "benchmark.py"), "--describe-policy", "--policy", str(repeated_path))
        except RuntimeError:
            continue
        raise AssertionError(f"Unsupported sampling policy {index} was accepted")
    results["repeated_sampling"] = sampling_results
    # Keep every judged pair from the old full-round six-scenario control:
    # 144 native calls, excluding its former 12 unjudged warmups. Constant
    # fixture observations must reach
    # the same relative RSS refusal. This does not establish equivalent product
    # coverage for one heavy Markdown workload instead of three independent ones.
    events.unlink(missing_ok=True)
    failed = False
    legacy_policy = output / "legacy-policy.json"
    legacy_cases = ["short", "long", "cap", "markdown", "foreground", "background"]
    legacy_policy.write_text(json.dumps(dict(policy, rounds={"calibration": 5, "comparison": 7}, case_rounds={},
        cases={name: value for name, value in {**policy["cases"], **legacy_specs}.items() if name != "heavy"},
        profiles={"core": legacy_cases, "stress": [*legacy_cases, "repeated"]})))
    try:
        command(*arguments, "--output", str(output / "previous-schedule"),
                "--policy", str(legacy_policy), "--profile", "core",
                extra={"SCODE_ACCEPTANCE_RENDER_FIXTURE": str(fixture), "SCODE_ACCEPTANCE_RENDER_MODE": "regressed"})
    except RuntimeError:
        failed = True
    previous = json.loads((output / "previous-schedule/report.json").read_text())
    revised = json.loads((output / "regressed/report.json").read_text())
    assert failed and previous["status"] == "failed" and len(events.read_text().splitlines()) == 144
    before_rss = next(row for row in previous["metrics"] if row["case"] == "long" and row["metric"] == "rss_peak_mib")
    after_rss = next(row for row in revised["metrics"] if row["case"] == "heavy" and row["metric"] == "rss_peak_mib")
    assert {k:v for k,v in before_rss.items() if k != "case"} == {k:v for k,v in after_rss.items() if k != "case"}
    assert before_rss["result"] == after_rss["result"] == "regressed"
    results["full_scenario_control"] = {"status": previous["status"], "native_invocations": 144,
                                    "same_fixture_rss_decision": True}
    # The real CLI must reject weakening the known short-case sentinel before
    # admitting any process. A changed assertion alone cannot grant a pass.
    events.unlink(missing_ok=True)
    invalid_policy = output / "insufficient-short-rounds.json"
    invalid_policy.write_text(json.dumps(dict(policy, case_rounds={})))
    try:
        command(*arguments, "--output", str(output / "insufficient-short-rounds"),
                "--policy", str(invalid_policy), "--profile", "core",
                extra={"SCODE_ACCEPTANCE_RENDER_FIXTURE": str(fixture), "SCODE_ACCEPTANCE_RENDER_MODE": "pass"})
    except RuntimeError:
        pass
    else:
        raise AssertionError("The short sentinel accepted fewer than five A/A and seven A/B pairs")
    assert not events.exists(), "An undersampled policy admitted a native process"
    results["short_sentinel"] = {"required_judged_observations": 24, "invalid_policy_native_invocations": 0,
                                 "reduced_rounds_refused_before_execution": True}
    return results


def run(output, profiles):
    if sys.platform != "linux":
        raise RuntimeError("Browser benchmark executors require Linux. Run this acceptance in local Docker or Linux CI.")
    output.mkdir(parents=True, exist_ok=False)
    inputs = output / "inputs"
    # Load the actual executor from a private runner tree so its harness lookup
    # uses that runner's control files, independently of candidate source age.
    runner = output / "runner/.github/local-acceptance/checks.py"
    runner.parent.mkdir(parents=True)
    shutil.copyfile(profiles, runner)
    checks = load("benchmark_profiles", runner)
    viewport_cases = checks.browser_viewport_cases()
    assert viewport_cases == ("viewport_browser_interaction", "viewport_browser_resource_exit")
    executor = load("benchmark_executor", SOURCE / ".github/scripts/local_acceptance.py")
    commands = []

    def command(*args, cwd=inputs, extra=None):
        log = output / "commands" / f"{len(commands):03d}.log"
        environment = {"npm_config_audit": "false", "npm_config_fund": "false", **(extra or {})}
        try:
            row = executor.run_command(args, cwd, log, environment)
        except RuntimeError:
            # Keep expected refusals in the sequence before another stage runs.
            commands.append(json.loads(log.with_suffix(".command.json").read_text()))
            raise
        commands.append(row)
        return log

    compiling = False
    scoped_builds = []

    @contextmanager
    def compiler_scope():
        nonlocal compiling
        assert not compiling
        compiling = True
        try:
            yield
        finally:
            compiling = False

    def scoped_command(*args, **kwargs):
        assert compiling == (args[0] == "cargo"), args
        if compiling:
            scoped_builds.append(args[1])
        return command(*args, **kwargs)

    driver = '''#[test]
#[ignore]
fn {name}() {{
    let binary = std::env::var("SCODE_TEST_BIN").unwrap();
    let output = std::process::Command::new(binary).output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "candidate:normal");
    assert_eq!(shared_support::flavor(), "dev");
    assert_eq!("{origin}", "{expected}", "driver must use its actual candidate/policy source");
}}
'''
    measurement = '''import argparse,hashlib,json,os
from pathlib import Path
import subprocess
p=argparse.ArgumentParser()
for name in ["driver","base","candidate","output"]: p.add_argument("--"+name)
p.add_argument("--describe-policy",action="store_true")
p.add_argument("--policy");p.add_argument("--profile");a=p.parse_args()
pairs=[{"stage":stage,"round":number,"side":side} for stage,count in [("aa",5),("ab",7)]
       for number in range(count) for side in (["base","candidate"] if number%2==0 else ["candidate","base"])]
if a.describe_policy:
    assert a.profile=="core" and json.loads(Path(a.policy).read_text())["fixture"] is True
    print(json.dumps({"cases":["short"],"samples":{"short":24},"total_samples":24,"pairs":{"short":pairs},"unjudged_warmups":0,
        "policy_sha256":hashlib.sha256(Path(a.policy).read_bytes()).hexdigest()}))
    raise SystemExit(0)
assert subprocess.check_output([a.base]).decode().strip()=="baseline:normal"
assert subprocess.check_output([a.candidate]).decode().strip()=="candidate:normal"
case="rendering_driver_runs_release"
assert a.profile=="core" and json.loads(Path(a.policy).read_text())=={"fixture":True,"rounds":{"calibration":5,"comparison":7},"profiles":{"core":["short"]}}
out=Path(a.output);out.mkdir()
samples=[]
for index in range(24):
    subprocess.run([a.driver,"--ignored","--exact",case],env={**os.environ,"SCODE_TEST_BIN":a.candidate},check=True)
    name=f"fixture-{index:02d}.json"
    data={"metadata":{"observer":"native-builder-fixture"}}
    (out/name).write_text(json.dumps(data))
    samples.append({"path":name,"data":data,**pairs[index]})
(out/"fixture.json").write_text(json.dumps({"candidate_sha256":hashlib.sha256(Path(a.candidate).read_bytes()).hexdigest()}))
(out/"report.json").write_text(json.dumps({"policy":json.loads(Path(a.policy).read_text()),
    "policy_sha256":hashlib.sha256(Path(a.policy).read_bytes()).hexdigest(),"status":"passed","samples":samples,"unjudged_warmups":0,
    **{name+"_sha256":hashlib.sha256(Path(getattr(a,name)).read_bytes()).hexdigest() for name in ["base","candidate","driver"]},
    "harness_sha256":{"fixture":"rendering-builder"}}))
'''
    smoke = '''import argparse,hashlib,json,os
from pathlib import Path
import subprocess
p=argparse.ArgumentParser()
for name in ["driver","candidate","output"]: p.add_argument("--"+name,required=True)
a=p.parse_args()
assert subprocess.check_output([a.candidate]).decode().strip()=="candidate:normal"
assert os.environ["SCODE_EXPECTED_CANDIDATE_SHA256"]==hashlib.sha256(Path(a.candidate).read_bytes()).hexdigest()
assert os.environ["SCODE_EXPECTED_DRIVER_SHA256"]==hashlib.sha256(Path(a.driver).read_bytes()).hexdigest()
subprocess.run([a.driver,"--ignored","--exact","browser_terminal_links_and_interaction"],
    env={**os.environ,"SCODE_TEST_BIN":a.candidate},check=True)
out=Path(a.output);out.mkdir()
(out/"fixture.json").write_text(json.dumps({"candidate_sha256":hashlib.sha256(Path(a.candidate).read_bytes()).hexdigest()}))
'''
    control = output / "runner/e2e/terminal-resize/gui-smoke.py"
    control.parent.mkdir(parents=True)
    control.write_text(smoke, encoding="utf-8")
    for label in ["baseline", "candidate", "trusted"]:
        checkout = inputs / label
        files = {
            "rust/Cargo.toml": '[package]\nname="rusty-sudocode-cli"\nversion="0.0.1"\nedition="2021"\n'
                '[workspace]\nmembers=["support", "crates/scode-benchmark-drivers"]\nresolver="2"\n'
                '[[bin]]\nname="scode"\npath="src/main.rs"\n'
                '[dependencies]\nshared-support={path="support",features=["normal"]}\n'
                '[dev-dependencies]\nshared-support={path="support",features=["dev"]}\n',
            "rust/src/main.rs": f'fn main() {{ if std::env::args().nth(1).as_deref()==Some("--build-profile") {{ '
                'println!("{}", if cfg!(debug_assertions) { "dev" } else { "release" }); } else { '
                f'println!("{label}:{{}}", shared_support::flavor()); }} }}\n',
            "rust/support/Cargo.toml": '[package]\nname="shared-support"\nversion="0.0.1"\nedition="2021"\n'
                '[features]\nnormal=[]\ndev=[]\n',
            "rust/support/src/lib.rs": 'pub fn flavor() -> &\'static str { if cfg!(feature="dev") { "dev" } else { "normal" } }\n',
            "rust/crates/scode-benchmark-drivers/Cargo.toml":
                '[package]\nname="scode-benchmark-drivers"\nversion="0.0.1"\nedition="2021"\nautotests=false\n'
                '[dev-dependencies]\nshared-support={path="../../support",features=["normal","dev"]}\n'
                + ''.join(f'[[test]]\nname="benchmark_{name}"\npath="../../tests/pty_{name}.rs"\ntest=false\n'
                          for name in ["hyperlinks", "prompt_viewport", "render_performance"]),
            "rust/tests/pty_hyperlinks.rs": driver.format(name="browser_terminal_links_and_interaction", origin=label, expected="candidate"),
            "rust/tests/pty_prompt_viewport.rs": ''.join(
                driver.format(name=case, origin=label, expected="candidate") for case in viewport_cases),
            "rust/tests/pty_render_performance.rs": driver.format(name="rendering_driver_runs_release", origin=label, expected="trusted"),
            "e2e/terminal-resize/package.json": '{"name":"browser-builder-acceptance","version":"1.0.0"}\n',
            "e2e/terminal-resize/package-lock.json": '{"name":"browser-builder-acceptance","version":"1.0.0",'
                '"lockfileVersion":3,"packages":{"":{"name":"browser-builder-acceptance","version":"1.0.0"}}}\n',
            "e2e/terminal-resize/gui-smoke.py": (
                'raise SystemExit("Required GUI harness must come from the runner")\n'
                if label == "candidate" else smoke),
            "e2e/terminal-resize/benchmark.py": measurement,
            "e2e/terminal-resize/performance-policy.json": '{"fixture":true,"rounds":{"calibration":5,"comparison":7},"profiles":{"core":["short"]}}\n',
        }
        for relative, content in files.items():
            path = checkout / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")
        if label == "trusted":
            (checkout / "rust/src/main.rs").write_text('compile_error!("Browser must build the candidate, not trusted source");\n')
        command("cargo", "generate-lockfile", "--manifest-path", str(checkout / "rust/Cargo.toml"))

    # Replace only the storage location with private state. Every production
    # command and target/checkout decision executes unmodified; no global cache
    # or another workline's lease is mounted or written.
    checks.benchmark_storage = lambda name: (output / "state" / name, output / "state/target" / name)
    evidence = output / "browser"
    evidence.mkdir()
    locks = output / "locks"
    locks.mkdir()
    before = len(commands)
    with checks.exclusive_benchmark_state(locks):
        checks.benchmark_locked("browser", inputs / "candidate", evidence, "fixture-base", command,
                                output / "unused-target", source_mount=inputs, compiler_scope=None)
    smoke_commands = commands[before:]
    assert len(smoke_commands) == 4 + len(viewport_cases), "A browser smoke build/driver/run stage was omitted"
    assert [row["command"][1] for row in smoke_commands[-len(viewport_cases):]] == list(viewport_cases)
    assert not any("--release" in row["command"] for row in smoke_commands), "The smoke needs no optimized build"
    drivers = [row["command"] for row in smoke_commands if "--no-run" in row["command"]]
    assert len(drivers) == 1 and {"benchmark_hyperlinks", "benchmark_prompt_viewport"} <= set(drivers[0]), drivers
    assert drivers[0][drivers[0].index("-p") + 1] == "scode-benchmark-drivers", drivers
    driver_log = output / "commands" / f"{before + 2:03d}.log"
    records = [json.loads(line) for line in driver_log.read_text().splitlines() if line.startswith("{")]
    assert not any(row.get("target", {}).get("name") == "scode" for row in records), "The smoke drivers rebuilt the CLI"
    digest = hashlib.sha256((evidence / "scode-candidate").read_bytes()).hexdigest()
    assert subprocess.check_output([str(evidence / "scode-candidate")]).decode().strip() == "candidate:normal"
    data = json.loads((evidence / "smoke/fixture.json").read_text())
    assert data["candidate_sha256"] == digest, "A driver replaced the copied normal binary"
    builds = [row["command"] for row in smoke_commands if "build" in row["command"]]
    assert len(builds) == 1 and builds[0][builds[0].index("--manifest-path") + 1].endswith("/browser/candidate/rust/Cargo.toml")

    trusted_policy = inputs / "trusted/e2e/terminal-resize/performance-policy.json"
    original_policy = trusted_policy.read_bytes()
    trusted_policy.write_text('{"fixture":false}\n')
    invalid_plan_output = output / "invalid-plan"
    invalid_plan_output.mkdir()
    before = len(commands)
    try:
        with checks.exclusive_benchmark_state(locks):
            checks.benchmark_locked("rendering", inputs / "candidate", invalid_plan_output,
                                    "fixture-base", command, output / "unused-target", source_mount=inputs, compiler_scope=None)
    except RuntimeError:
        pass
    else:
        raise AssertionError("An invalid rendering plan reached its builders")
    finally:
        trusted_policy.write_bytes(original_policy)
    refused = commands[before:]
    assert len(refused) == 1 and "--describe-policy" in refused[0]["command"] and refused[0]["exit_code"] != 0
    assert not any("cargo" in row["command"] or "npm" in row["command"] for row in refused)
    assert not (invalid_plan_output / "scode-candidate").exists()

    # The rendering matrix builds the fixed baseline and candidate in release.
    # The trusted CLI stays a compile_error tripwire: compiling the driver must
    # never build that unused binary.
    stage = output / "rendering"
    stage.mkdir()
    before = len(commands)
    with checks.exclusive_benchmark_state(locks):
        checks.benchmark_locked("rendering", inputs / "candidate", stage, "fixture-base", scoped_command,
                                output / "unused-target", source_mount=inputs, compiler_scope=compiler_scope)
    assert scoped_builds == ["build", "build", "test"] and not compiling
    rendering = json.loads((stage / "measurements/short/fixture.json").read_text())
    assert rendering["candidate_sha256"] == hashlib.sha256((stage / "scode-candidate").read_bytes()).hexdigest()
    assert subprocess.check_output([str(stage / "scode-candidate"), "--build-profile"]).decode().strip() == "release"
    for index, row in enumerate(commands[before:], before):
        if "--message-format=json-render-diagnostics" in row["command"]:
            log = output / "commands" / f"{index:03d}.log"
            render_driver_log = log
            records = [json.loads(line) for line in log.read_text().splitlines() if line.startswith("{")]
            assert not any(item.get("target", {}).get("name") == "scode" for item in records), log
    target_trees = sorted({row["command"][row["command"].index("--target-dir") + 1]
                           for row in commands if "--target-dir" in row["command"]})
    assert len(target_trees) == 4, target_trees
    # Simulate the exact read-only promotion made by the real Docker launcher.
    # Actual Cargo/browser dispatch and compiled native drivers remain unmodified.
    identity = {"candidate": "fixture-head", "policy": "fixture-policy", "image_id": "sha256:" + "a" * 64,
                "context_sha256": "b" * 64}
    (inputs / "identity.json").write_text(json.dumps(identity))
    promoted = inputs / "candidate-release"
    promoted.mkdir()
    shutil.copy2(stage / "scode-candidate", promoted / "scode")
    (promoted / "identity.json").write_text(json.dumps({**identity, "version": 1,
        "sha256": rendering["candidate_sha256"]}))
    paired = output / "paired-browser"
    paired.mkdir()
    # The archive is unpacked separately from the original binary mount.
    unpacked_candidate = output / "unpacked/candidate"
    checks.replace_checkout(inputs / "candidate", unpacked_candidate)
    before = len(commands)
    with checks.exclusive_benchmark_state(locks):
        checks.benchmark_locked("browser", unpacked_candidate, paired, "fixture-base", scoped_command,
                                output / "unused-target", source_mount=inputs, compiler_scope=compiler_scope)
    assert scoped_builds == ["build", "build", "test", "test"] and not compiling
    reused_commands = commands[before:]
    assert len(reused_commands) == 3 + len(viewport_cases)
    assert [row["command"][1] for row in reused_commands[-len(viewport_cases):]] == list(viewport_cases)
    assert not any("build" in row["command"] for row in reused_commands), "Browser rebuilt the promoted CLI"
    assert subprocess.check_output([str(paired / "scode-candidate"), "--build-profile"]).decode().strip() == "release"
    assert (paired / "scode-candidate").read_bytes() == (stage / "scode-candidate").read_bytes()
    assert json.loads((paired / "smoke/fixture.json").read_text())["candidate_sha256"] == rendering["candidate_sha256"]
    driver_build = reused_commands[1]["command"]
    assert "--release" in driver_build
    assert driver_build[driver_build.index("--target-dir") + 1] == str(output / "state/target/rendering/driver")
    paired_driver_log = output / "commands" / f"{before + 1:03d}.log"
    artifacts = [json.loads(line) for line in paired_driver_log.read_text().splitlines() if line.startswith("{")]
    assert not any(row.get("target", {}).get("name") == "scode" for row in artifacts)
    # A paired browser used to overwrite the rendering checkout and invalidate
    # its native driver for the next invocation, even with identical sources.
    for profile, source, names in [("rendering", inputs / "candidate", ["benchmark_render_performance"]),
                                   ("browser", unpacked_candidate, ["benchmark_hyperlinks", "benchmark_prompt_viewport"])]:
        repeated = output / f"warm-{profile}"
        repeated.mkdir()
        before = len(commands)
        with checks.exclusive_benchmark_state(locks):
            checks.benchmark_locked(profile, source, repeated, "fixture-base", command,
                                    output / "unused-target", source_mount=inputs, compiler_scope=None)
        [index] = [index for index, row in enumerate(commands[before:], before) if "--no-run" in row["command"]]
        log = output / "commands" / f"{index:03d}.log"
        records = [json.loads(line) for line in log.read_text().splitlines() if line.startswith("{")]
        artifacts = [row for row in records if row.get("reason") == "compiler-artifact"]
        checks.compiled_drivers(log, names)
        support = [row for row in artifacts if row["target"]["name"] == "shared_support"]
        assert len(support) == 1 and support[0]["fresh"]
        rebuilt = [row["target"]["name"] for row in artifacts if not row["fresh"]]
        assert not rebuilt, f"{profile} rebuilt unchanged driver inputs after the other profile: {rebuilt}"
    # Omitting a required case must execute a real zero-test native process
    # and fail, rather than accepting a successful exit from a missing test.
    viewport_source = inputs / "candidate/rust/tests/pty_prompt_viewport.rs"
    original_viewport = viewport_source.read_bytes()
    viewport_source.write_text(driver.format(name=viewport_cases[0], origin="candidate", expected="candidate"))
    missing_viewport_output = output / "missing-viewport-lifecycle"
    missing_viewport_output.mkdir()
    before = len(commands)
    try:
        with checks.exclusive_benchmark_state(locks):
            checks.benchmark_locked("browser", inputs / "candidate", missing_viewport_output,
                                    "fixture-base", command, output / "unused-target", source_mount=inputs, compiler_scope=None)
    except RuntimeError as error:
        assert str(error) == f"No actual passing viewport lifecycle test: {viewport_cases[1]}"
        missing = [(index, row) for index, row in enumerate(commands[before:], before)
                   if row["command"][1:2] == [viewport_cases[1]]]
        assert len(missing) == 1 and missing[0][1]["exit_code"] == 0
        log = output / "commands" / f"{missing[0][0]:03d}.log"
        assert "test result: ok. 0 passed; 0 failed;" in log.read_text()
    else:
        raise AssertionError("A missing viewport lifecycle test was accepted")
    finally:
        viewport_source.write_bytes(original_viewport)
    # A changed candidate driver must reach Cargo instead of executing an older binary.
    source_driver = inputs / "candidate/rust/tests/pty_hyperlinks.rs"
    driver_source = source_driver.read_bytes()
    source_driver.write_bytes(driver_source + b'\ncompile_error!("changed candidate driver reached Cargo");\n')
    changed_driver_output = output / "changed-candidate-driver"
    changed_driver_output.mkdir()
    try:
        with checks.exclusive_benchmark_state(locks):
            checks.benchmark_locked("browser", inputs / "candidate", changed_driver_output, "fixture-base", command,
                                    output / "unused-target", source_mount=inputs, compiler_scope=None)
    except RuntimeError:
        assert "changed candidate driver reached Cargo" in (output / "commands" / f"{len(commands)-1:03d}.log").read_text()
        assert not (changed_driver_output / "smoke").exists()
    else:
        raise AssertionError("Browser ran a cached driver after its candidate source broke")
    finally:
        source_driver.write_bytes(driver_source)
    support_source = inputs / "candidate/rust/support/src/lib.rs"
    original_support = support_source.read_bytes()
    support_source.write_bytes(original_support.replace(b'{ "dev" }', b'{ "changed" }'))
    changed_dependency_output = output / "changed-candidate-dependency"
    changed_dependency_output.mkdir()
    try:
        with checks.exclusive_benchmark_state(locks):
            checks.benchmark_locked("browser", inputs / "candidate", changed_dependency_output, "fixture-base", command,
                                    output / "unused-target", source_mount=inputs, compiler_scope=None)
    except RuntimeError:
        assert 'left: "changed"' in (output / "commands" / f"{len(commands)-1:03d}.log").read_text()
        assert not (changed_dependency_output / "smoke/fixture.json").exists()
    else:
        raise AssertionError("Browser driver retained an outdated candidate dependency")
    finally:
        support_source.write_bytes(original_support)
    original_identity = (promoted / "identity.json").read_text()
    refusals = []
    for field in ["candidate", "policy", "image_id", "context_sha256", "sha256"]:
        changed = json.loads(original_identity)
        changed[field] = "wrong"
        (promoted / "identity.json").write_text(json.dumps(changed))
        refused_output = output / ("wrong-promotion-" + field)
        refused_output.mkdir()
        before = len(commands)
        try:
            checks.benchmark_locked("browser", unpacked_candidate, refused_output, "fixture-base", command,
                                    output / "unused-target", source_mount=inputs, compiler_scope=None)
        except RuntimeError:
            refusals.append(field)
        else:
            raise AssertionError("Mismatched promoted rendering identity accepted: " + field)
        assert len(commands) == before, "An invalid promotion started npm, Cargo or a browser"
    (promoted / "identity.json").write_text(original_identity)
    # Real GUI smoke must reject a substituted expected hash before any driver.
    negative = output / "wrong-expected-smoke"
    try:
        command(sys.executable, str(SOURCE / "e2e/terminal-resize/gui-smoke.py"),
                "--driver", checks.compiled_drivers(driver_log, ["benchmark_hyperlinks"])["benchmark_hyperlinks"],
                "--candidate", str(paired / "scode-candidate"),
                "--output", str(negative), "--expected-candidate-sha256", "0" * 64)
    except RuntimeError:
        assert json.loads((negative / "report.json").read_text())["status"] == "failed"
        assert not (negative / "driver.log").exists(), "Wrong binary reached the GUI driver"
    else:
        raise AssertionError("GUI smoke accepted a different expected candidate")
    # Both real harnesses must refuse a substituted driver before native execution.
    for harness in ["gui-smoke", "benchmark"]:
        refused_output = output / ("wrong-driver-" + harness)
        native_driver = checks.compiled_drivers(paired_driver_log, ["benchmark_hyperlinks"])["benchmark_hyperlinks"]
        args = [sys.executable, str(SOURCE / f"e2e/terminal-resize/{harness}.py"),
                "--driver", native_driver, "--candidate", str(paired / "scode-candidate"), "--output", str(refused_output)]
        if harness == "benchmark":
            args += ["--base", str(stage / "scode-baseline")]
        try:
            command(*args, extra={"SCODE_EXPECTED_DRIVER_SHA256": "0" * 64})
        except RuntimeError:
            refused = json.loads((refused_output / "report.json").read_text())
            assert "driver differs from the validated build" in refused["failures"]
            assert not list(refused_output.rglob("driver.log"))
        else:
            raise AssertionError("A substituted native driver reached " + harness)
    # The source tree and every archive/input digest must reject linked files.
    linked_policy = output / "linked-policy.json"
    linked_policy.symlink_to(SOURCE / "e2e/terminal-resize/performance-policy.json")
    try:
        command(sys.executable, str(SOURCE / "e2e/terminal-resize/benchmark.py"),
                "--describe-policy", "--profile", "core", "--policy", str(linked_policy))
    except RuntimeError:
        assert "regular file, not a link" in (output / "commands" / f"{len(commands)-1:03d}.log").read_text()
    else:
        raise AssertionError("A linked measurement policy was accepted")
    shutil.rmtree(promoted)
    layout = standalone_layout(command)

    # An older author snapshot still uses its original target. A present but
    # broken new package must fail; it cannot silently fall back to CLI targets.
    legacy = output / "legacy-inputs"
    shutil.copytree(inputs, legacy)
    (legacy / "candidate/e2e/terminal-resize/gui-smoke.py").unlink()
    source = legacy / "candidate/rust"
    shutil.rmtree(source / "crates/scode-benchmark-drivers")
    manifest = source / "Cargo.toml"
    manifest.write_text(manifest.read_text().replace(', "crates/scode-benchmark-drivers"', ''))
    command("cargo", "generate-lockfile", "--manifest-path", str(manifest))
    legacy_output = output / "legacy-browser"
    legacy_output.mkdir()
    before = len(commands)
    with checks.exclusive_benchmark_state(locks):
        checks.benchmark_locked("browser", legacy / "candidate", legacy_output, "fixture-base", command,
                                output / "unused-target", source_mount=legacy, compiler_scope=None)
    assert all(row["command"][row["command"].index("-p") + 1] == "rusty-sudocode-cli"
               for row in commands[before:] if "--test" in row["command"])
    assert json.loads((legacy_output / "smoke/fixture.json").read_text())["candidate_sha256"] == digest
    legacy_smoke = next(row["command"] for row in commands[before:]
                        if str(control) in row["command"])
    assert legacy_smoke[1] == str(control), "An old candidate did not use the runner's GUI harness"

    broken = source / "crates/scode-benchmark-drivers"
    broken.mkdir(parents=True)
    (broken / "Cargo.toml").write_text('[package]\nname="unexpected-driver-package"\nversion="0.0.1"\nedition="2021"\n')
    (broken / "src").mkdir()
    (broken / "src/lib.rs").write_text('pub fn unused() {}\n')
    manifest.write_text(manifest.read_text().replace('members=["support"]', 'members=["support", "crates/scode-benchmark-drivers"]'))
    command("cargo", "generate-lockfile", "--manifest-path", str(manifest))
    broken_output = output / "broken-browser"
    broken_output.mkdir()
    before = len(commands)
    try:
        with checks.exclusive_benchmark_state(locks):
            checks.benchmark_locked("browser", legacy / "candidate", broken_output, "fixture-base", command,
                                    output / "unused-target", source_mount=legacy, compiler_scope=None)
    except RuntimeError:
        pass
    else:
        raise AssertionError("A broken standalone driver package fell back instead of failing")
    refusal_path = output / "commands" / f"{len(commands) - 1:03d}.command.json"
    refusal = json.loads(refusal_path.read_text())
    assert refusal["exit_code"] != 0 and refusal["command"][-2:] == ["--no-run", "--message-format=json-render-diagnostics"]
    assert refusal["command"][refusal["command"].index("-p") + 1] == "scode-benchmark-drivers"
    assert not (broken_output / "smoke").exists(), "An invalid driver admitted the browser smoke"
    assert not any(row["command"][row["command"].index("-p") + 1] == "rusty-sudocode-cli"
                   for row in commands[before:] if "--test" in row["command"])
    migration = cache_migration(output / "cache-migration", checks, command)
    matrix = rendering_matrix(output / "matrix", checks, command)
    result = {"status": "PASS", "commands": commands, "candidate_sha256": digest,
              "cross_profile_normal_release_reused": True, "promotion_identity_refusals": refusals,
              "paired_driver_dependencies_cargo_fresh": True, "both_driver_caches_fresh_after_profile_switch": True,
              "candidate_driver_and_dependency_changes_exercised": True,
              "missing_viewport_lifecycle_refused_after_real_zero_test_execution": True,
              "wrong_driver_digest_refused_before_native_measurement_and_gui": True,
              "wrong_expected_gui_binary_refused_before_driver": True, "linked_measurement_policy_refused": True,
              "target_trees": target_trees, "standalone_drivers_emit_no_cli_binary": True,
              "actual_source_driver_layout": layout,
              "legacy_candidate_supported": True, "broken_standalone_package_refused": True,
              "legacy_candidate_without_gui_harness_supported": True,
              "expected_broken_package_failure": {"record": str(refusal_path), **refusal},
              "invalid_render_plan_refused_before_build": True,
              "rendering_matrix": matrix, "cache_migration": migration,
              "profiles_sha256": hashlib.sha256(profiles.read_bytes()).hexdigest(),
              "scope": "Real production rendering and browser smoke executors, Cargo and npm; distinct baseline/candidate and native integration drivers, immutable production binary. Tiny infrastructure fixtures, no product browser coverage credit."}
    for index, row in enumerate(commands):
        log = output / "commands" / f"{index:03d}.log"
        assert hashlib.sha256(log.read_bytes()).hexdigest() == row["log_sha256"], "A later stage replaced earlier evidence"
        assert json.loads(log.with_suffix(".command.json").read_text()) == row, "A command record was replaced"
    (output / "result.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
    print(json.dumps({"status": "PASS", "evidence": str(output), "candidate_sha256": digest}), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--profiles", type=Path, default=SOURCE / ".github/local-acceptance/checks.py")
    arguments = parser.parse_args()
    run(arguments.output.resolve(), arguments.profiles.resolve())
