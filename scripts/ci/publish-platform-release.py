#!/usr/bin/env python3
"""Publish a trusted tag only after independent native platform runs pass."""

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

REPO = "lgg/homerun"
TAG_PATTERN = re.compile(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\Z")
PLATFORMS = {
    "release-windows.yml": {
        "cli-windows-x64": ["homerun-{tag}-x86_64-pc-windows-msvc.zip"],
        "HomeRun-windows-x64-portable": ["HomeRun_{version}_x64-portable.zip"],
        "HomeRun-windows-x64-msi": ["HomeRun_{version}_x64_en-US.msi"],
        "HomeRun-windows-x64-nsis": ["HomeRun_{version}_x64-setup.exe"],
    },
    "release-linux.yml": {
        "HomeRun-linux-x64": [
            "homerun-{tag}-x86_64-unknown-linux-gnu.tar.gz",
            "HomeRun_{version}_amd64.AppImage",
            "HomeRun_{version}_amd64.deb",
        ],
    },
    "release-macos-arm64.yml": {
        "cli-aarch64": ["homerun-{tag}-aarch64-apple-darwin.tar.gz"],
        "HomeRun-aarch64": ["HomeRun_{version}_aarch64.dmg"],
    },
    "release-macos-intel.yml": {
        "cli-x86_64": ["homerun-{tag}-x86_64-apple-darwin.tar.gz"],
        "HomeRun-x86_64": ["HomeRun_{version}_x64.dmg"],
    },
}


# Candidate and release runs share exactly the same package identity policy.
SPEC = importlib.util.spec_from_file_location("quality_receipt", Path(__file__).with_name("quality-receipt.py"))
evidence = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(evidence)


def content_pipeline(sha):
    return subprocess.run(
        ["git", "cat-file", "-e", f"{sha}:.github/actions/package-linux/action.yml"],
        capture_output=True,
    ).returncode == 0


def candidate_run(workflow, tag, sha, required, with_receipt=False):
    if not content_pipeline(sha):
        return None
    platform = next(key for key, (_, file) in evidence.PLATFORMS.items() if file == workflow)
    key = evidence.fingerprint(sha, "package")
    return evidence.find_receipt("package", platform, key, tag[1:],
                                 required_artifacts=required, with_receipt=with_receipt)


def run(*args):
    return subprocess.check_output(args, text=True).strip()


def pages(endpoint, key=None):
    data = json.loads(run("gh", "api", "--paginate", "--slurp", endpoint))
    return [item for page in data for item in (page[key] if key else page)]


def trusted_candidate(candidate, tag, sha):
    return (
        candidate.get("head_sha") == sha
        and candidate.get("head_branch") in (tag, None)
        and (candidate.get("head_repository") or {}).get("full_name") == REPO
        and candidate.get("event") in ("push", "workflow_dispatch")
    )


def trusted_success(candidate, tag, sha):
    return (
        trusted_candidate(candidate, tag, sha)
        and candidate.get("status") == "completed"
        and candidate.get("conclusion") == "success"
    )


def select_run(runs, tag, sha, required, artifacts_for):
    for candidate in runs:
        if not trusted_success(candidate, tag, sha):
            continue
        if not required:
            return candidate["id"]
        artifacts = artifacts_for(candidate["id"])
        names = {
            item["name"]
            for item in artifacts
            if not item["expired"] and item["size_in_bytes"] > 0
        }
        if set(required) <= names:
            return candidate["id"]
    return None


def recovery_action(runs, tag, sha, required, artifacts_for):
    """Reuse an eligible success; never interrupt an active matching run."""
    candidates = [run for run in runs if trusted_candidate(run, tag, sha)]
    if select_run(candidates, tag, sha, required, artifacts_for) is not None:
        return ("ready", None)
    if any(run.get("status") != "completed" for run in candidates):
        return ("active", None)
    # A completed success without its required artifacts needs a fresh run.
    # Rerunning failed jobs in that successful run cannot recreate artifacts.
    if any(trusted_success(run, tag, sha) for run in candidates):
        return ("dispatch", None)
    for run in candidates:
        if run.get("conclusion") in ("failure", "cancelled", "timed_out", "startup_failure"):
            return ("retry", run["id"])
    return ("dispatch", None)


def recover(tag, sha):
    if os.environ["GITHUB_REPOSITORY"] != REPO or not TAG_PATTERN.fullmatch(tag):
        raise RuntimeError("Recovery requires a trusted release tag in the fork.")
    resolved = run("git", "rev-parse", f"refs/tags/{tag}^{{commit}}")
    if resolved != sha:
        raise RuntimeError("Recovery revision does not match the tag.")
    subprocess.run(["git", "merge-base", "--is-ancestor", sha, "HEAD"], check=True)

    def workflow_action(workflow, required):
        if workflow in PLATFORMS and candidate_run(workflow, tag, sha, required) is not None:
            print(f"{workflow}: verified candidate package reused")
            return True
        candidates = pages(
            f"repos/{REPO}/actions/workflows/{workflow}/runs?head_sha={sha}&per_page=100",
            "workflow_runs",
        )
        decision, run_id = recovery_action(
            candidates, tag, sha, required,
            lambda rid: pages(f"repos/{REPO}/actions/runs/{rid}/artifacts?per_page=100", "artifacts"),
        )
        # A content-era success without valid retained package evidence is
        # not reusable. Legacy exact-tag runs keep their original contract.
        if workflow in PLATFORMS and content_pipeline(sha) and decision == "ready":
            decision, run_id = "dispatch", None
        print(f"{workflow}: {decision}")
        if decision == "retry":
            subprocess.run(["gh", "run", "rerun", str(run_id), "--failed", "--repo", REPO], check=True)
        elif decision == "dispatch":
            subprocess.run(["gh", "workflow", "run", workflow, "--repo", REPO, "--ref", tag], check=True)
        return decision == "ready"

    releases = pages(f"repos/{REPO}/releases?per_page=100")
    published = any(release["tag_name"] == tag and not release["draft"] for release in releases)
    if not published:
        independent = subprocess.run(
            ["git", "cat-file", "-e", f"{sha}:.github/workflows/release-windows.yml"],
            capture_output=True,
        ).returncode == 0
        if independent:
            ready = [workflow_action(workflow, required) for workflow, required in PLATFORMS.items()]
            if all(ready):
                subprocess.run(
                    ["gh", "workflow", "run", "release-build.yml", "--repo", REPO,
                     "--ref", "master", "-f", f"tag={tag}"],
                    check=True,
                )
        else:
            workflow_action("release-build.yml", [])
    # Docker has a separate security/publication lifecycle. Start its first
    # run for a new tag, but never retry a failed image audit while recovering
    # a desktop release.
    if not published:
        docker_runs = pages(
            f"repos/{REPO}/actions/workflows/docker-runner-image.yml/runs?head_sha={sha}&per_page=100",
            "workflow_runs",
        )
        if not any(trusted_candidate(candidate, tag, sha) for candidate in docker_runs):
            subprocess.run(
                ["gh", "workflow", "run", "docker-runner-image.yml", "--repo", REPO, "--ref", tag],
                check=True,
            )


def collect_files(directory, expected):
    actual = {file.name: file for file in directory.iterdir()}
    if set(actual) != set(expected):
        raise RuntimeError(f"Unexpected artifact contents in {directory.name}: {sorted(actual)}")
    for file in actual.values():
        if file.is_symlink() or not file.is_file() or file.stat().st_size == 0:
            raise RuntimeError(f"Invalid release asset: {file}")
    return actual


def version_tuple(tag):
    return tuple(map(int, tag[1:].split(".")))


def has_newer_release(releases, tag):
    return any(
        not release["draft"]
        and not release["prerelease"]
        and TAG_PATTERN.fullmatch(release["tag_name"])
        and version_tuple(release["tag_name"]) > version_tuple(tag)
        for release in releases
    )


def repository_policy_verified(run_id):
    metadata = json.loads(run("gh", "api", f"repos/{REPO}/actions/runs/{run_id}"))
    if metadata.get("path") != ".github/workflows/ci.yml":
        return False
    jobs = pages(f"repos/{REPO}/actions/runs/{run_id}/jobs?filter=all&per_page=100", "jobs")
    required = {"Verify release versions", "Resolve native input identity",
                "Release orchestration regression tests", "Repository checks"}
    return any(job.get("name") == "Repository and release policy"
               and job.get("status") == "completed" and job.get("conclusion") == "success"
               and required <= {step["name"] for step in job.get("steps", []) if step.get("conclusion") == "success"}
               for job in jobs)


def ensure_repository_policy(sha, selected):
    if not content_pipeline(sha) or any(repository_policy_verified(run_id) for run_id in set(selected.values())):
        return
    # A direct tag may have no PR candidate. Run the independent lightweight
    # policy once, not the native application quality matrix again.
    with tempfile.TemporaryDirectory(prefix="homerun-policy-") as directory:
        root = Path(directory) / "source"
        subprocess.run(["git", "worktree", "add", "--detach", str(root), sha], check=True)
        try:
            safe_env = {key: value for key, value in os.environ.items() if key not in ("GH_TOKEN", "GITHUB_TOKEN")}
            subprocess.run(["python3", "scripts/ci/check-release-version.py"], cwd=root, check=True, env=safe_env)
            subprocess.run(["python3", "-m", "unittest", "discover", "-s", "scripts/ci", "-p", "test_*.py"], cwd=root, check=True, env=safe_env)
            subprocess.run(["pipx", "install", "pre-commit"], check=True, env=safe_env)
            subprocess.run(
                ["pre-commit", "run", "--all-files", "--show-diff-on-failure"],
                cwd=root, check=True,
                env={**safe_env, "SKIP": "no-commit-to-branch,cargo-test,cargo-clippy,cargo-fmt,typescript-check"},
            )
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", str(root)], check=True)


def main():
    if os.environ["GITHUB_REPOSITORY"] != REPO:
        raise RuntimeError("Release publication is restricted to the maintained fork.")
    tag = os.environ.get("RELEASE_TAG", "")
    event_sha = os.environ.get("RELEASE_SHA", "")
    automatic = os.environ["GITHUB_EVENT_NAME"] == "workflow_run"
    if not tag and automatic and re.fullmatch(r"[0-9a-f]{40}", event_sha):
        tags = run("git", "tag", "--points-at", event_sha).splitlines()
        matching = [candidate for candidate in tags if TAG_PATTERN.fullmatch(candidate)]
        if len(matching) == 1:
            tag = matching[0]
    if not TAG_PATTERN.fullmatch(tag):
        raise RuntimeError("Expected a concrete vX.Y.Z release tag.")
    sha = run("git", "rev-parse", f"refs/tags/{tag}^{{commit}}")
    if automatic and sha != event_sha:
        raise RuntimeError("Completed run does not match the immutable release tag.")
    subprocess.run(["git", "merge-base", "--is-ancestor", sha, "HEAD"], check=True)

    releases = pages(f"repos/{REPO}/releases?per_page=100")
    existing = next((release for release in releases if release["tag_name"] == tag), None)
    if existing is not None and not existing["draft"]:
        print(f"{tag} is already published; no assets will be overwritten.")
        return

    selected = {}
    digests = {}
    for workflow, required in PLATFORMS.items():
        candidate = candidate_run(workflow, tag, sha, required, with_receipt=True)
        if candidate is not None:
            selected[workflow], receipt = candidate
            digests.update(receipt["files"])
            continue
        if content_pipeline(sha):
            selected[workflow] = None
            continue
        candidates = pages(
            f"repos/{REPO}/actions/workflows/{workflow}/runs?head_sha={sha}&per_page=100",
            "workflow_runs",
        )
        selected[workflow] = select_run(
            candidates,
            tag,
            sha,
            required,
            lambda run_id: pages(
                f"repos/{REPO}/actions/runs/{run_id}/artifacts?per_page=100", "artifacts"
            ),
        )
    missing = [workflow for workflow, run_id in selected.items() if run_id is None]
    if missing:
        message = f"{tag} is not ready; missing successful runs with retained artifacts: {', '.join(missing)}"
        if not automatic:
            raise RuntimeError(message)
        print(f"::notice::{message}")
        return

    ensure_repository_policy(sha, selected)
    with tempfile.TemporaryDirectory(prefix="homerun-release-") as temp:
        root = Path(temp)
        output = root / "release"
        output.mkdir()
        for workflow, required in PLATFORMS.items():
            run_id = selected[workflow]
            for artifact, templates in required.items():
                target = root / artifact
                target.mkdir()
                subprocess.run(
                    ["gh", "run", "download", str(run_id), "--repo", REPO,
                     "--name", artifact, "--dir", str(target)],
                    check=True,
                )
                expected = [name.format(tag=tag, version=tag[1:]) for name in templates]
                for name, file in collect_files(target, expected).items():
                    if name in digests:
                        with file.open("rb") as stream:
                            if hashlib.file_digest(stream, "sha256").hexdigest() != digests[name]:
                                raise RuntimeError(f"Package differs from verified build: {name}")
                    destination = output / name
                    if destination.exists():
                        raise RuntimeError(f"Duplicate release asset: {name}")
                    shutil.move(file, destination)

        assets = sorted(output.iterdir())
        if len(assets) != 11:
            raise RuntimeError(f"Expected 11 platform assets, found {len(assets)}.")
        checksum = output / "SHA256SUMS.txt"
        with checksum.open("w", encoding="utf-8", newline="\n") as manifest:
            for file in assets:
                with file.open("rb") as stream:
                    digest = hashlib.file_digest(stream, "sha256").hexdigest()
                manifest.write(f"{digest}  {file.name}\n")

        if existing is None:
            subprocess.run(
                ["gh", "release", "create", tag, "--repo", REPO, "--verify-tag",
                 "--draft", "--title", tag, "--generate-notes"],
                check=True,
            )
        subprocess.run(
            ["gh", "release", "upload", tag, *map(str, assets), str(checksum),
             "--repo", REPO, "--clobber"],
            check=True,
        )
        # Re-read while holding the repository-wide publish workflow concurrency gate.
        newer = has_newer_release(pages(f"repos/{REPO}/releases?per_page=100"), tag)
        subprocess.run(
            ["gh", "release", "edit", tag, "--repo", REPO, "--draft=false", "--prerelease=false",
             "--latest=false" if newer else "--latest"],
            check=True,
        )
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        output.write(f"published=true\ntag={tag}\n")


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "--recover":
        recover(sys.argv[2], sys.argv[3])
    elif len(sys.argv) == 1:
        main()
    else:
        raise SystemExit("Usage: publish-platform-release.py [--recover TAG SHA]")
