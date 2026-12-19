"""List fork PRs awaiting Actions approval. Only --apply reconciles the dedicated label."""

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import subprocess
from urllib.parse import quote

REPO = "sudoprivacy/sudocode"
LABEL = "ci: awaiting approval"


def api(path, *args):
    return subprocess.check_output(
        ["gh", "api", f"repos/{REPO}/{path}", *args], text=True, encoding="utf-8"
    )


def pages(path, key=None):
    separator = "&" if "?" in path else "?"
    for page in json.loads(api(f"{path}{separator}per_page=100", "--paginate", "--slurp")):
        yield from page[key] if key else page


def waiting_runs(pr):
    head = pr["head"]
    if not head["repo"] or head["repo"]["id"] == pr["base"]["repo"]["id"]:
        return []
    # Fork runs often have an empty pull_requests array. Bind them to the
    # exact repository, branch and head. Workflow names can change across runs.
    latest = {}
    for run in pages(f"actions/runs?event=pull_request&head_sha={head['sha']}", "workflow_runs"):
        if (run["head_sha"] != head["sha"] or run["head_branch"] != head["ref"]
                or (run["head_repository"] or {}).get("id") != head["repo"]["id"]
                or (run["pull_requests"] and not any(
                    item["number"] == pr["number"] for item in run["pull_requests"]))):
            continue
        workflow = run["workflow_id"]
        if workflow not in latest or run["run_number"] > latest[workflow]["run_number"]:
            latest[workflow] = run
    return [run for run in latest.values() if run["conclusion"] == "action_required"]


def has_label(pr):
    return any(label["name"] == LABEL for label in pr["labels"])


def reconcile(pr, waiting):
    if has_label(pr) == waiting:
        return
    number = pr["number"]
    current = json.loads(api(f"pulls/{number}"))
    if (current["state"] != "open" or current["head"]["sha"] != pr["head"]["sha"]
            or has_label(current) == waiting or bool(waiting_runs(current)) != waiting):
        return
    path = f"issues/{number}/labels"
    if waiting:
        if not any(label["name"] == LABEL for label in pages("labels")):
            api("labels", "-f", f"name={LABEL}", "-f", "color=FBCA04",
                "-f", "description=Review this fork's changes before approving GitHub Actions")
        api(path, "--method", "POST", "-f", f"labels[]={LABEL}")
    else:
        api(f"{path}/{quote(LABEL, safe='')}", "--method", "DELETE")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    now = datetime.now(timezone.utc)
    base = f"https://github.com/{REPO}"
    rows = []
    for pr in pages("pulls?state=open&sort=created&direction=asc"):
        runs = waiting_runs(pr)
        if args.apply:
            reconcile(pr, bool(runs))
        if runs:
            since = min(datetime.fromisoformat(run["created_at"].replace("Z", "+00:00")) for run in runs)
            number = pr["number"]
            links = ", ".join(f"[{run['id']}]({base}/actions/runs/{run['id']})" for run in runs)
            rows.append(f"- [#{number}]({base}/pull/{number}) · "
                        f"[{pr['head']['sha'][:10]}]({base}/pull/{number}/files) · "
                        f"{(now - since).days}d waiting · {links}")
    summary = "\n".join([
        f"### Fork PRs awaiting Actions approval ({len(rows)})",
        "Review the current diff and everything CI executes before approving runs on the PR.",
        "", *rows,
    ])
    print(summary)
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with Path(path).open("a", encoding="utf-8") as output:
            print(summary, file=output)


if __name__ == "__main__":
    main()
