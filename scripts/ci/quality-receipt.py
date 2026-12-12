#!/usr/bin/env python3
"""Reuse only successful same-revision, same-platform CI quality evidence."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

REPO = "lgg/homerun"
PLATFORMS = {"windows-2022", "ubuntu-24.04", "macos-26", "macos-15-intel"}
RECEIPT = "homerun-quality-receipt.json"


def command(*args):
    return subprocess.check_output(args, text=True, timeout=60).strip()


def local_evidence():
    platform = os.environ["QUALITY_PLATFORM"]
    if platform not in PLATFORMS:
        raise ValueError("Unknown quality platform")
    # Moving hosted images and toolchain channels must not silently reuse
    # a receipt from an environment that can no longer be identified.
    image = os.environ.get("ImageVersion", "")
    if not image:
        raise ValueError("Hosted runner image version unavailable")
    return {
        "schema": 1,
        "revision": command("git", "rev-parse", "HEAD"),
        "tree": command("git", "rev-parse", "HEAD^{tree}"),
        "platform": platform,
        "os": os.environ["RUNNER_OS"],
        "arch": os.environ["RUNNER_ARCH"],
        "image": image,
        "rustc": command("rustc", "-vV"),
        "cargo": command("cargo", "-V"),
        "node": command("node", "--version"),
        "npm": command("npm.cmd" if os.name == "nt" else "npm", "--version"),
    }


def trusted_run(run, evidence):
    return (
        run.get("head_sha") == evidence["revision"]
        and run.get("status") == "completed"
        and run.get("conclusion") == "success"
        and run.get("event") in ("workflow_dispatch", "pull_request")
        and run.get("path") == ".github/workflows/ci.yml"
        and (run.get("head_repository") or {}).get("full_name") == REPO
        and (run.get("repository") or {}).get("full_name") == REPO
        and type(run.get("id")) is int
        and type(run.get("run_attempt")) is int
    )


def matches(receipt, run, evidence):
    return (
        isinstance(receipt, dict)
        and receipt == {
            **evidence,
            "run_id": run["id"],
            "run_attempt": run["run_attempt"],
        }
    )


def record():
    # Missing image metadata is not a quality-gate failure: emit an explicitly
    # non-reusable receipt. The release will execute its full quality gates.
    try:
        evidence = local_evidence()
    except (ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        print(f"::warning::Quality receipt not reusable: {error}")
        evidence = {"schema": 1, "unavailable": True}
    receipt = {
        **evidence,
        "run_id": int(os.environ["GITHUB_RUN_ID"]),
        "run_attempt": int(os.environ["GITHUB_RUN_ATTEMPT"]),
    }
    Path(os.environ["RUNNER_TEMP"], RECEIPT).write_text(
        json.dumps(receipt, indent=2) + "\n", encoding="utf-8"
    )


def find_receipt(evidence):
    endpoint = (
        f"repos/{REPO}/actions/workflows/ci.yml/runs"
        f"?head_sha={evidence['revision']}&status=success&per_page=100"
    )
    pages = json.loads(command("gh", "api", "--paginate", "--slurp", endpoint))
    for page in pages:
        for run in page["workflow_runs"]:
            if not trusted_run(run, evidence):
                continue
            with tempfile.TemporaryDirectory(prefix="homerun-quality-") as directory:
                try:
                    command(
                        "gh", "run", "download", str(run["id"]), "--repo", REPO,
                        "--name", f"quality-receipt-{evidence['platform']}",
                        "--dir", directory,
                    )
                    path = Path(directory, RECEIPT)
                    if path.is_symlink() or not path.is_file() or path.stat().st_size > 16384:
                        continue
                    receipt = json.loads(path.read_text(encoding="utf-8"))
                    if matches(receipt, run, evidence):
                        return run["id"]
                except (ValueError, OSError, subprocess.SubprocessError) as error:
                    print(f"::notice::Cannot reuse quality run {run['id']}: {error}")
    return None


def reuse():
    run_id = None
    if os.environ.get("GITHUB_REPOSITORY") == REPO:
        try:
            run_id = find_receipt(local_evidence())
        except (ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError) as error:
            print(f"::notice::Quality reuse unavailable: {error}")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        output.write(f"reused={'true' if run_id is not None else 'false'}\n")
    if run_id is not None:
        print(f"Verified quality gates reused from CI run {run_id}; packaging and smoke tests still required.")
    else:
        print("No matching verified quality receipt; run all quality gates.")


if __name__ == "__main__":
    if sys.argv[1:] == ["record"]:
        record()
    elif sys.argv[1:] == ["reuse"]:
        reuse()
    else:
        raise SystemExit("Usage: quality-receipt.py record|reuse")
